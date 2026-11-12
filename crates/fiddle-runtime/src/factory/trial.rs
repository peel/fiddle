use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use fiddle_core::{
    AttemptId, BudgetError, CapabilityId, DeploymentRule, Digest, EffectName, GenerationId, Limit,
    ProjectedFinding, Severities, Severity, Spent, WorkKey,
};
use tokio_util::sync::CancellationToken;

use super::agent_profile::{DevelopmentFeedback, Selected, TerminalKind};
use super::artifact::{ArtifactRef, ObjectId, ObjectWriter};
use super::budget::{EstimatedCost, Pricing, ProviderContract, Reservation};
use super::comparison::{
    AdmissionRefusal, Arm, CaseSpec, LaunchRefusal, OperatorBudget, Pilot, Produced,
    SensorReadings, TrialKey, TrialReport,
};
use super::docker_worker::HarvestBounds;
use super::evaluation::{
    develop, Abandoned, Developed, Developer, Development, GateFailure, Judgment, NoCandidate,
    Oracle, ReviewRequest, ReviewUnavailable, SemanticReviewer, TrustedHost, Turn, Validator,
};
use super::lease::{acquire, AdmissionLease, Admitted, Clock};
use super::pilot::{pin, CorpusFile, PinError, Pinned, ORACLE_ROOT, PROJECT};
use super::record::{Purpose, RecordHead};
use super::record_authority::{Proceeded, RecordAuthority, RecordScope};
use super::reservation::{envelope_id, open_account, reserve, settle, EnvelopeRequest, Settled};
use crate::agent::account::{Charge, Metering, RequestAccount, Statement};
use crate::agent::AgentBudget;
use crate::capability::cve::{GroupMigration, MigrationConfig};
use crate::cve::factory::{qualify, CveRequest};
use crate::effect::DeploymentPolicy;
use crate::evaluate::Baseline;
use crate::gateway::Protocol;
use crate::gateway::Redaction;
use crate::git::GitCli;
use crate::workspace::declared::{DeclaredCommand, Extend};
use crate::workspace::{Workspace, WorkspaceCommand, WorkspacePath};

pub const LEASE_TERM_MS: u64 = 86_400_000;
const NAMESPACE: &str = "fiddle/pilot";
const HOLDER: &str = "profile-pilot";
const ATTEMPT: &str = "pilot-attempt";
const CAPABILITY: &str = "factory.profile_pilot";
const INVOCATION: &str = "scheduled:profile-pilot";
const CANDIDATE: &str = "fiddle pilot candidate";
const FILE_BYTES: u64 = 1 << 20;
const TOTAL_BYTES: u64 = 8 << 20;
const SENSOR_TOOL: &str = "run_check";
const SENSOR_SOURCE: &str = "command receipt";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(300);
const GO: &str =
    "scratch=$(mktemp -d) && trap 'chmod -R u+w \"$scratch\"; rm -rf \"$scratch\"' EXIT && \
HOME=\"$scratch\" GOPROXY=\"file://$PWD/fiddle/acceptance/proxy\" GOSUMDB=off GOTOOLCHAIN=local \
GOENV=off GOWORK=off CGO_ENABLED=0 GOFLAGS=-modcacherw GOMODCACHE=\"$scratch/mod\" \
GOCACHE=\"$scratch/build\" GOPATH=\"$scratch/path\" GOTMPDIR=\"$scratch\" go \"$@\"";

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            })
    }
}

struct Allowed;

impl DeploymentPolicy for Allowed {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        DeploymentRule::Allow
    }
}

static ALLOWED: Allowed = Allowed;

#[derive(Debug, thiserror::Error)]
pub enum TrialError {
    #[error("the pilot cannot launch: {0}")]
    Launch(#[from] LaunchRefusal),

    #[error(
        "the pilot declares the {declared} protocol for `{capability}`, and the transport speaks \
         {transport}"
    )]
    Protocol {
        capability: String,
        declared: &'static str,
        transport: &'static str,
    },

    #[error("the provider contract cannot bound a paid request: {0}")]
    Contract(String),

    #[error("the corpus of case `{case}` cannot be rebuilt: {reason}")]
    Corpus { case: String, reason: String },

    #[error(
        "the rebuilt corpus of case `{0}` differs from the manifest pin, so its trials would \
         not run on the pinned case"
    )]
    CorpusMoved(String),

    #[error("the advisory of case `{case}` does not qualify: {reason}")]
    Advisory { case: String, reason: String },

    #[error("the guide `{guide}` cannot be read: {reason}")]
    Guide { guide: String, reason: String },

    #[error("the pilot ledger refused: {0}")]
    Ledger(String),

    #[error("the arm {arm} selects no profile for `{capability}`")]
    Unprofiled { arm: Arm, capability: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Stopped {
    Admission {
        trial: TrialKey,
        refusal: AdmissionRefusal,
    },
    Overrun {
        trial: TrialKey,
        excess: Spent,
    },
    Cancelled {
        trial: TrialKey,
    },
    Unreached {
        trial: TrialKey,
        reason: String,
    },
}

pub struct PilotRun {
    pub planned: u64,
    pub reports: Vec<TrialReport>,
    pub stopped: Option<Stopped>,
    pub spent: Spent,
}

pub struct Arena<'a, F, R: ?Sized> {
    pub pilot: &'a Pilot,
    pub root: &'a Path,
    pub corpus: &'a CorpusFile,
    pub guides: &'a Path,
    pub validator: &'a Validator,
    pub models: F,
    pub migration:
        &'a (dyn Fn(CancellationToken, Option<WorkspaceCommand>) -> MigrationConfig + Sync),
    pub reviewer: &'a R,
    pub transport: Protocol,
    pub contract: ProviderContract,
    pub dir: &'a Path,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub cancel: CancellationToken,
    pub acceptance_timeout: Duration,
}

pub fn preflight(
    pilot: &Pilot,
    transport: Protocol,
    contract: &ProviderContract,
) -> Result<(), TrialError> {
    for model in &pilot.manifest().models {
        if model.protocol != transport {
            return Err(TrialError::Protocol {
                capability: model.capability.clone(),
                declared: model.protocol.name(),
                transport: transport.name(),
            });
        }
    }
    if !contract.reports_usage {
        return Err(TrialError::Contract(
            "the provider does not report usage for each request".to_string(),
        ));
    }
    contract
        .bounds_requests()
        .map_err(|refused| TrialError::Contract(refused.to_string()))
}

struct Case<'a> {
    spec: &'a CaseSpec,
    repository: PathBuf,
    pinned: Pinned,
    finding: ProjectedFinding,
}

pub async fn run<M, F, R>(
    arena: Arena<'_, F, R>,
    approved: &OperatorBudget,
) -> Result<PilotRun, TrialError>
where
    M: rig_core::completion::CompletionModel + Clone + 'static,
    F: Fn(&TrialKey) -> M,
    R: SemanticReviewer + ?Sized,
{
    let pilot = arena.pilot;
    let manifest = pilot.manifest();
    preflight(pilot, arena.transport, &arena.contract)?;
    let launch = pilot.launch(approved, arena.clock.now_ms())?;
    let pricing = Pricing::conservative(launch.prices().clone(), arena.contract)
        .map_err(|refused| TrialError::Contract(refused.to_string()))?;
    let rates = *launch.prices().rates();
    let mut account = launch.into_account();
    let cases = rebuilt(&arena)?;
    let guides = guides(&arena)?;
    let mut ledger = Ledger::open(
        arena.dir,
        &format!("{}:{}", pilot.digest(), arena.dir.display()),
        manifest.budget,
        &pricing,
        arena.clock.clone(),
        &arena.cancel,
    )
    .await?;
    let worker = TrustedHost::new(
        &arena.dir.join("acceptance"),
        arena.acceptance_timeout,
        arena.cancel.clone(),
    );
    std::fs::create_dir_all(arena.dir.join("acceptance"))
        .map_err(|error| TrialError::Ledger(format!("the acceptance scratch: {}", error.kind())))?;
    let mut reports = Vec::new();
    let mut stopped = None;
    'trials: for arm in Arm::ALL {
        for case in &cases {
            let selected = pilot
                .profile(arm, &case.spec.capability)
                .ok_or_else(|| TrialError::Unprofiled {
                    arm,
                    capability: case.spec.capability.clone(),
                })?
                .clone();
            let guided: Vec<String> = selected
                .profile()
                .guides
                .iter()
                .map(|name| {
                    guides
                        .iter()
                        .find(|(held, _)| held == name)
                        .map(|(_, text)| text.clone())
                        .ok_or_else(|| TrialError::Guide {
                            guide: name.clone(),
                            reason: "the profile names a guide the pilot does not hold".to_string(),
                        })
                })
                .collect::<Result<_, _>>()?;
            let sensor = sensing(&selected, arena.acceptance_timeout);
            for trial in 0..manifest.trials_per_case {
                let key = TrialKey::new(arm, &case.spec.name, trial);
                if arena.cancel.is_cancelled() {
                    stopped = Some(Stopped::Cancelled { trial: key });
                    break 'trials;
                }
                let allowance = admissible(&account, manifest.trial_budget.max_cost_micros);
                if let Some(refusal) = emptied(&account, &allowance) {
                    stopped = Some(Stopped::Admission {
                        trial: key,
                        refusal,
                    });
                    break 'trials;
                }
                let hold = match account.reserve(&key, allowance, arena.clock.now_ms()) {
                    Ok(hold) => hold,
                    Err(refusal) => {
                        stopped = Some(Stopped::Admission {
                            trial: key,
                            refusal,
                        });
                        break 'trials;
                    }
                };
                let label = format!("{}-{}-{trial}", arm.as_str(), case.spec.name);
                let envelope = ledger
                    .reserve(
                        &label,
                        Reservation {
                            calls: allowance.calls,
                            processed_tokens: allowance.processed_tokens,
                            cost: Some(EstimatedCost {
                                micros: allowance.cost_micros,
                                revision: manifest.price_revision.clone(),
                                rates,
                            }),
                        },
                    )
                    .await?;
                let request_account = RequestAccount::open(
                    &ledger.head,
                    &ledger.lease,
                    envelope,
                    Metering::Priced(pricing.clone()),
                    arena.clock.clone(),
                    &arena.cancel,
                )
                .map_err(|refused| TrialError::Ledger(refused.to_string()))?;
                let developer = MigrationDeveloper {
                    model: (arena.models)(&key),
                    migration: arena.migration,
                    sensor: sensor.clone(),
                    sensed: Mutex::new((0, 0)),
                    repository: &case.repository,
                    base: &case.pinned.base,
                    scratch: arena.dir.join("attempts"),
                    finding: &case.finding,
                    guides: guided.clone(),
                    cancel: arena.cancel.clone(),
                    concluded: Mutex::new(None),
                };
                let reviewer = Metered {
                    inner: arena.reviewer,
                    used: Mutex::new(Spent::default()),
                };
                let oracle = Oracle {
                    base: case.pinned.base.clone(),
                    root: WorkspacePath::parse(ORACLE_ROOT)
                        .map_err(|error| TrialError::Ledger(error.to_string()))?,
                };
                let started = Instant::now();
                let developed = develop(
                    &Development {
                        repository: &case.repository,
                        requirements: &case.pinned.request,
                        oracle: &oracle,
                        validator: arena.validator,
                        profile: &selected,
                        account: Some(&request_account),
                    },
                    &developer,
                    &worker,
                    &reviewer,
                )
                .await;
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let used = request_account.close();
                let statement = request_account.statement();
                let produced = developer.produced(developed, &statement);
                let unreached = match &produced {
                    Produced::Unreached { reason } => Some(reason.clone()),
                    _ => None,
                };
                drop(request_account);
                let entry = ledger.settle(envelope, used).await?;
                let charged = entry
                    .settlement
                    .as_ref()
                    .map_or(allowance, |settlement| settlement.charged);
                let overrun = account
                    .settle(hold, Some(charged))
                    .map_err(|refused| TrialError::Ledger(refused.to_string()))?;
                reports.push(TrialReport {
                    arm,
                    case: case.spec.name.clone(),
                    trial,
                    profile: selected.revision(),
                    corpus: case.pinned.corpus,
                    produced,
                    envelope: entry,
                    statement,
                    reported_charge_micros: None,
                    elapsed_ms: Some(elapsed),
                    sensor_ms: Some(developer.sensed().ms),
                    interventions: Some(0),
                    review: Some(reviewer.used()),
                    sensors: Some(developer.sensed()),
                });
                if let Some(reason) = unreached {
                    stopped = Some(Stopped::Unreached { trial: key, reason });
                    break 'trials;
                }
                if let Some(excess) = overrun {
                    stopped = Some(Stopped::Overrun { trial: key, excess });
                    break 'trials;
                }
            }
        }
    }
    Ok(PilotRun {
        planned: pilot.planned_trials(),
        reports,
        stopped,
        spent: account.spent(),
    })
}

fn sensing(selected: &Selected, timeout: Duration) -> Option<WorkspaceCommand> {
    match selected.feedback() {
        DevelopmentFeedback::OnDemand => {
            selected.sensors().first().map(|sensor| WorkspaceCommand {
                program: sensor.check.program.clone(),
                args: sensor.check.args.clone(),
                timeout,
            })
        }
        DevelopmentFeedback::FinalGate | DevelopmentFeedback::OnFailure => None,
    }
}

pub fn pilot_migration(
    cancel: CancellationToken,
    sensor: Option<WorkspaceCommand>,
) -> MigrationConfig {
    let go = |args: &[&str]| {
        let mut all = vec!["-c".to_string(), GO.to_string(), "go".to_string()];
        all.extend(args.iter().map(|arg| arg.to_string()));
        all
    };
    MigrationConfig {
        check: sensor.unwrap_or(WorkspaceCommand {
            program: "sh".to_string(),
            args: go(&["test", "./..."]),
            timeout: COMMAND_TIMEOUT,
        }),
        commands: Arc::new(vec![DeclaredCommand {
            program: "sh".to_string(),
            args: go(&[]),
            extend: Extend::Arguments,
        }]),
        command_timeout: COMMAND_TIMEOUT,
        budget: AgentBudget {
            max_turns: 40,
            max_tokens: 8_192,
            max_tokens_total: None,
            deadline: Duration::from_secs(1_200),
            max_changed_files: 8,
            tool_timeout: COMMAND_TIMEOUT,
        },
        redaction: Redaction::unknown(),
        transcripts: None,
        cancel,
    }
}

fn admissible(account: &super::comparison::PilotAccount, trial_budget: u64) -> Spent {
    let limits = account.limits();
    let committed = account.committed();
    Spent {
        calls: limits.max_calls.saturating_sub(committed.calls),
        processed_tokens: limits
            .max_processed_tokens
            .saturating_sub(committed.processed_tokens),
        cost_micros: limits
            .max_cost_micros
            .unwrap_or_default()
            .saturating_sub(committed.cost_micros)
            .min(trial_budget),
    }
}

fn emptied(
    account: &super::comparison::PilotAccount,
    allowance: &Spent,
) -> Option<AdmissionRefusal> {
    let limits = account.limits();
    let committed = account.committed();
    [
        (
            Limit::Calls,
            allowance.calls,
            committed.calls,
            limits.max_calls,
        ),
        (
            Limit::ProcessedTokens,
            allowance.processed_tokens,
            committed.processed_tokens,
            limits.max_processed_tokens,
        ),
        (
            Limit::CostMicros,
            allowance.cost_micros,
            committed.cost_micros,
            limits.max_cost_micros.unwrap_or_default(),
        ),
    ]
    .into_iter()
    .find(|(_, left, _, _)| *left == 0)
    .map(|(limit, _, committed, max)| {
        AdmissionRefusal::Total(BudgetError::Exhausted {
            limit,
            wanted: committed.saturating_add(1),
            max,
        })
    })
}

fn rebuilt<'a, F, R: ?Sized>(arena: &'a Arena<'_, F, R>) -> Result<Vec<Case<'a>>, TrialError> {
    let severities = Severities::of(&[Severity::Critical, Severity::High]).map_err(|error| {
        TrialError::Advisory {
            case: String::new(),
            reason: error.to_string(),
        }
    })?;
    arena
        .pilot
        .manifest()
        .cases
        .iter()
        .map(|spec| {
            let refused = |reason: String| TrialError::Corpus {
                case: spec.name.clone(),
                reason,
            };
            let fixture = arena
                .corpus
                .case(&spec.name)
                .and_then(|entry| entry.fixture(arena.root))
                .map_err(|error: PinError| refused(error.to_string()))?;
            let repository = arena.dir.join("cases").join(&spec.name);
            let pinned = pin(&fixture, &repository, &spec.name, arena.validator)
                .map_err(|error| refused(error.to_string()))?;
            if Some(pinned.corpus) != spec.corpus {
                return Err(TrialError::CorpusMoved(spec.name.clone()));
            }
            let request: CveRequest =
                serde_json::from_str(&pinned.input).map_err(|error| TrialError::Advisory {
                    case: spec.name.clone(),
                    reason: error.to_string(),
                })?;
            let finding = qualify(&request, &severities).map_err(|error| TrialError::Advisory {
                case: spec.name.clone(),
                reason: error.to_string(),
            })?;
            Ok(Case {
                spec,
                repository,
                pinned,
                finding,
            })
        })
        .collect()
}

fn guides<F, R: ?Sized>(arena: &Arena<'_, F, R>) -> Result<Vec<(String, String)>, TrialError> {
    let mut named: Vec<String> = Vec::new();
    for arm in Arm::ALL {
        for case in &arena.pilot.manifest().cases {
            if let Some(selected) = arena.pilot.profile(arm, &case.capability) {
                for guide in &selected.profile().guides {
                    if !named.contains(guide) {
                        named.push(guide.clone());
                    }
                }
            }
        }
    }
    named
        .into_iter()
        .map(|name| {
            let refused = |reason: String| TrialError::Guide {
                guide: name.clone(),
                reason,
            };
            let plain = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
            if !plain {
                return Err(refused("it is not a plain guide name".to_string()));
            }
            let text = std::fs::read_to_string(arena.guides.join(format!("{name}.md")))
                .map_err(|error| refused(error.kind().to_string()))?;
            Ok((name, text))
        })
        .collect()
}

struct Ledger {
    authority: RecordAuthority,
    clock: Arc<dyn Clock + Send + Sync>,
    cancel: CancellationToken,
    lease: AdmissionLease,
    head: RecordHead,
    generation: GenerationId,
}

fn scope(cancel: &CancellationToken) -> RecordScope<'_> {
    RecordScope {
        capability: CapabilityId(CAPABILITY),
        project: PROJECT,
        invocation_ref: INVOCATION,
        deployment: &ALLOWED,
        cancel,
    }
}

fn ledger_refused(step: &str, error: impl std::fmt::Display) -> TrialError {
    TrialError::Ledger(format!("{step}: {error}"))
}

impl Ledger {
    async fn open(
        dir: &Path,
        run: &str,
        limits: fiddle_core::BudgetLimits,
        pricing: &Pricing,
        clock: Arc<dyn Clock + Send + Sync>,
        cancel: &CancellationToken,
    ) -> Result<Ledger, TrialError> {
        let remote = dir.join("record.git");
        let clone = dir.join("record");
        local_git(
            dir,
            &["init", "-q", "--bare", "-b", "main", &path_of(&remote)?],
        )?;
        local_git(dir, &["clone", "-q", &path_of(&remote)?, &path_of(&clone)?])?;
        let invocation = INVOCATION
            .parse()
            .map_err(|error| ledger_refused("invocation", error))?;
        let work =
            WorkKey::derive(PROJECT, &invocation).map_err(|error| ledger_refused("work", error))?;
        let authority = RecordAuthority::open(
            &clone,
            &path_of(&remote)?,
            NAMESPACE,
            work.clone(),
            GitCli::new(
                PathBuf::from("git"),
                String::new(),
                "FIDDLE_GITHUB_TOKEN",
                Duration::from_secs(60),
            ),
            cancel,
        )
        .await
        .map_err(|error| ledger_refused("open", error))?;
        let generation = GenerationId::of(
            &fiddle_core::RequestKey::derive(&work, run, &[], &[])
                .map_err(|error| ledger_refused("generation", error))?,
        );
        let (lease, head) = match acquire(
            &authority,
            &scope(cancel),
            clock.as_ref(),
            None,
            generation,
            HOLDER,
            LEASE_TERM_MS,
        )
        .await
        .map_err(|error| ledger_refused("lease", error))?
        {
            Proceeded::Ran(Admitted { lease, head }) => (lease, head),
            other => return Err(ledger_refused("lease", format!("{other:?}"))),
        };
        let head = match open_account(
            &authority,
            &scope(cancel),
            clock.as_ref(),
            Some(&head),
            generation,
            limits,
            Spent::default(),
            Some(pricing),
        )
        .await
        .map_err(|error| ledger_refused("account", error))?
        {
            Proceeded::Ran(head) => head,
            other => return Err(ledger_refused("account", format!("{other:?}"))),
        };
        Ok(Ledger {
            authority,
            clock,
            cancel: cancel.clone(),
            lease,
            head,
            generation,
        })
    }

    async fn reserve(&mut self, label: &str, allowance: Reservation) -> Result<Digest, TrialError> {
        let head = reserve(
            &self.authority,
            &scope(&self.cancel),
            self.clock.as_ref(),
            &self.lease,
            &self.head,
            EnvelopeRequest {
                label: label.to_string(),
                purpose: Purpose::Implementation,
                allowance,
            },
        )
        .await
        .map_err(|error| ledger_refused("reserve", error))?;
        self.head = match head {
            Proceeded::Ran(head) => head,
            other => return Err(ledger_refused("reserve", format!("{other:?}"))),
        };
        Ok(envelope_id(self.generation, self.lease.epoch(), label))
    }

    async fn settle(
        &mut self,
        envelope: Digest,
        used: super::reservation::EnvelopeUse,
    ) -> Result<super::record::ReservationEntry, TrialError> {
        let settled = settle(
            &self.authority,
            &scope(&self.cancel),
            self.clock.as_ref(),
            &self.lease,
            &self.head,
            envelope,
            used,
        )
        .await
        .map_err(|error| ledger_refused("settle", error))?;
        match settled {
            Proceeded::Ran(Settled::Stored(head)) => self.head = *head,
            other => return Err(ledger_refused("settle", format!("{other:?}"))),
        }
        self.head
            .record()
            .reservations
            .iter()
            .find(|entry| entry.id == envelope)
            .cloned()
            .ok_or_else(|| ledger_refused("settle", "the settled envelope is not in the record"))
    }
}

fn path_of(path: &Path) -> Result<String, TrialError> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| ledger_refused("path", "a scratch path is not UTF-8"))
}

fn local_git(dir: &Path, args: &[&str]) -> Result<(), TrialError> {
    let ran = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .map_err(|error| ledger_refused("git", error.kind()))?;
    match ran.status.success() {
        true => Ok(()),
        false => Err(ledger_refused(
            "git",
            String::from_utf8_lossy(&ran.stderr).trim(),
        )),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Concluded {
    Terminal(TerminalKind),
    Candidate,
    Failed(String),
}

struct MigrationDeveloper<'a, M> {
    model: M,
    migration: &'a (dyn Fn(CancellationToken, Option<WorkspaceCommand>) -> MigrationConfig + Sync),
    sensor: Option<WorkspaceCommand>,
    sensed: Mutex<(u64, u64)>,
    repository: &'a Path,
    base: &'a ObjectId,
    scratch: PathBuf,
    finding: &'a ProjectedFinding,
    guides: Vec<String>,
    cancel: CancellationToken,
    concluded: Mutex<Option<Concluded>>,
}

impl<M> MigrationDeveloper<'_, M> {
    fn sensed(&self) -> SensorReadings {
        let (reads, ms) = *self
            .sensed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        SensorReadings {
            source: SENSOR_SOURCE.to_string(),
            reads,
            ms,
        }
    }

    fn conclude(&self, concluded: Concluded) {
        *self
            .concluded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(concluded);
    }

    fn produced(&self, developed: Result<Developed, Abandoned>, statement: &Statement) -> Produced {
        let concluded = self
            .concluded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let unreached = statement
            .requests
            .iter()
            .all(|request| request.charge == Charge::Released);
        match (&developed, concluded) {
            (Err(_), Some(Concluded::Failed(reason))) if unreached => {
                Produced::Unreached { reason }
            }
            (Err(abandoned), Some(Concluded::Terminal(kind))) if abandoned.attempts.is_empty() => {
                Produced::Terminal(kind)
            }
            _ => Produced::from(developed),
        }
    }
}

fn failure_text(failure: &GateFailure) -> String {
    let failed: Vec<String> = failure
        .failed
        .iter()
        .map(|check| match check.exit_code {
            Some(code) => format!("{} {} with exit {code}", check.name, check.outcome),
            None => format!("{} {}", check.name, check.outcome),
        })
        .collect();
    let mut lines = vec![format!(
        "verdict: {}",
        serde_json::to_string(&failure.verdict).unwrap_or_default()
    )];
    if !failed.is_empty() {
        lines.push(format!("failed checks: {}", failed.join("; ")));
    }
    if !failure.unproved.is_empty() {
        lines.push(format!("unproved: {}", failure.unproved.join("; ")));
    }
    lines.join("\n")
}

#[async_trait]
impl<M> Developer for MigrationDeveloper<'_, M>
where
    M: rig_core::completion::CompletionModel + Clone + 'static,
{
    fn debits_account(&self) -> bool {
        true
    }

    async fn attempt(&self, turn: &Turn<'_>) -> Result<ArtifactRef, NoCandidate> {
        let failed = |reason: String| {
            self.conclude(Concluded::Failed(reason));
            NoCandidate
        };
        let account = turn
            .account
            .ok_or_else(|| failed("the attempt runs under no envelope".to_string()))?;
        std::fs::create_dir_all(&self.scratch).map_err(|error| failed(error.kind().to_string()))?;
        let scratch = tempfile::Builder::new()
            .prefix("attempt-")
            .tempdir_in(&self.scratch)
            .map_err(|error| failed(error.kind().to_string()))?;
        let workspace = Arc::new(
            Workspace::create_at(
                self.repository,
                scratch.path(),
                &AttemptId(ATTEMPT.to_string()),
                self.base.as_str(),
                self.cancel.clone(),
            )
            .map_err(|error| failed(error.to_string()))?,
        );
        let migration = GroupMigration::new(
            account.model(self.model.clone()),
            (self.migration)(self.cancel.clone(), self.sensor.clone()),
        )
        .guided(self.guides.clone())
        .after_gate_failure(turn.failure.map(failure_text));
        let attempt = migration
            .migrate(
                &workspace,
                std::slice::from_ref(self.finding),
                None,
                &Baseline::default(),
                &[],
                &[],
            )
            .await;
        if self.sensor.is_some() {
            let read: Vec<u64> = migration
                .receipts()
                .calls
                .iter()
                .filter(|receipt| receipt.tool == SENSOR_TOOL)
                .map(|receipt| receipt.duration_ms)
                .collect();
            let mut sensed = self
                .sensed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            sensed.0 += read.len() as u64;
            sensed.1 += read.iter().sum::<u64>();
        }
        let attempt = attempt.map_err(|error| failed(error.to_string()))?;
        let terminal = if attempt.undeclared.is_some() {
            Some(TerminalKind::Rejected)
        } else if attempt.report.question().is_some() {
            Some(TerminalKind::NeedsInput)
        } else if attempt.changed.is_empty()
            && !attempt
                .report
                .findings
                .iter()
                .any(|disposed| disposed.attempted)
        {
            Some(TerminalKind::NoChange)
        } else {
            None
        };
        if let Some(kind) = terminal {
            self.conclude(Concluded::Terminal(kind));
            return Err(NoCandidate);
        }
        let writer =
            ObjectWriter::new(self.repository).map_err(|error| failed(error.to_string()))?;
        let candidate = writer
            .harvest(
                self.base,
                &workspace,
                HarvestBounds {
                    file_bytes: std::num::NonZeroU64::new(FILE_BYTES).ok_or(NoCandidate)?,
                    total_bytes: std::num::NonZeroU64::new(TOTAL_BYTES).ok_or(NoCandidate)?,
                },
                CANDIDATE,
            )
            .map_err(|error| failed(error.to_string()))?;
        self.conclude(Concluded::Candidate);
        Ok(candidate)
    }
}

struct Metered<'a, R: ?Sized> {
    inner: &'a R,
    used: Mutex<Spent>,
}

impl<R: ?Sized> Metered<'_, R> {
    fn used(&self) -> Spent {
        *self
            .used
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl<R: SemanticReviewer + ?Sized> SemanticReviewer for Metered<'_, R> {
    fn debits_account(&self) -> bool {
        self.inner.debits_account()
    }

    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        let before = request.account.map(|account| account.statement().used());
        let judged = self.inner.review(request).await;
        if let (Some(account), Some(before)) = (request.account, before) {
            let after = account.statement().used();
            let mut used = self
                .used
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *used = Spent {
                calls: used.calls + after.calls.saturating_sub(before.calls),
                processed_tokens: used.processed_tokens
                    + after
                        .processed_tokens
                        .saturating_sub(before.processed_tokens),
                cost_micros: used.cost_micros
                    + after.cost_micros.saturating_sub(before.cost_micros),
            };
        }
        judged
    }
}
