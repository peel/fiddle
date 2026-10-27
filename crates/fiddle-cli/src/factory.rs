use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use fiddle_core::{
    BudgetLimits, DefinitionDigest, DeploymentRule, Digest, EffectName, FactBinding, GenerationId,
    HumanDecisionRequirement, IdentityError, InvocationRef, InvocationRefError, NodeId, Published,
    RequestKey, RunOutcome, Spent, TokenRates, WorkKey,
};
use fiddle_runtime::agent::account::Metering;
use fiddle_runtime::effect::{
    install, registered, DeploymentPolicy, EffectContext, EffectDescriptor, EffectTrace,
    ExecutionStep, Recurrence, RegistryError,
};
use fiddle_runtime::factory::agent_profile::{
    preflight, AgentProfile, AgentProfileId, Approval, DevelopmentFeedback, OutputProtocol,
    ProfileRefusal, Profiles, Selected, TerminalAttempt, TerminalKind, ToolChoiceMode,
    TransportProfile,
};
use fiddle_runtime::factory::artifact::ObjectId;
use fiddle_runtime::factory::budget::{
    EstimatedCost, PriceProfile, Pricing, ProviderContract, Reservation,
};
use fiddle_runtime::factory::claim::ClaimError;
use fiddle_runtime::factory::context::{
    ContextBound, ContextMeasure, ContextSettings, TokenEstimator,
};
use fiddle_runtime::factory::effect_delivery::DeliveryError;
use fiddle_runtime::factory::evaluation::Drafter;
use fiddle_runtime::factory::evaluation::{Oracle, SemanticReviewer, TrustedHost, Validator};
use fiddle_runtime::factory::fan_out::FanOutError;
use fiddle_runtime::factory::git_record::{allowed_remote, StoreError};
use fiddle_runtime::factory::lease::{Clock, LeaseError};
use fiddle_runtime::factory::plan::{NodeDescriptor, Plan};
use fiddle_runtime::factory::record::SlotEntry;
use fiddle_runtime::factory::record::{Amendment, Basis, OutputBinding, WorkRecord};
use fiddle_runtime::factory::record_authority::{
    Proceeded, RecordAuthority, RecordScope, RecordUpdateError, RECORD_UPDATED,
};
use fiddle_runtime::factory::registry::{
    AssemblyError, CapabilityDescriptor, CapabilityRegistry, ContractRequirements, DispatchError,
    Registered, Registration,
};
use fiddle_runtime::factory::reservation::{amend, implementation_room, ReservationError};
use fiddle_runtime::factory::retain::RetainError;
use fiddle_runtime::factory::runner::{
    self, Admission, Blocking, FanOutView, RunError, Stage, Suspension, Tail, TailStep, Work,
};
use fiddle_runtime::factory::scheduler::{Pools, SchedulerError};
use fiddle_runtime::factory::tool_cache::{NoProgressAllowance, Reuse};
use fiddle_runtime::factory::validate::{self, PreflightError, Validated};
pub use fiddle_runtime::factory::worker::IsolationProfile;
use fiddle_runtime::factory::worker::{
    self as worker, mountable_cache_name, Bounds, Cache, ConfinedDeclaration, Declaration,
    DockerCli, ImageCommand, WorkerPort,
};
use fiddle_runtime::gateway::{completion_model, Gateway, Protocol, Thinking};
use fiddle_runtime::git::GitCli;
use fiddle_runtime::github::GhCli;
use fiddle_runtime::jira::JiraHttp;
use fiddle_runtime::workspace::WorkspacePath;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::cli;
use crate::config::{self, Config, ConfigError, HumanDuration, Rule};
use crate::exit::Exit;
use crate::render;

const CAPABILITY: &str = "capability";

const FACTORY_TABLE: &str = "factory";

const STUB_REVISION: &str = "stub_fact_revision";

pub const EXECUTION: &str = "observed execution runs the capabilities this application links, \
     deterministic steps directly and agent steps only through a gate it links, after record, \
     policy and budget preflight, with the [agent], [jira] and [github] clients this document \
     configures; a confined run stops after its worker preflight";

pub const RECORD_REMOTE: &str = "factory.record.remote";

pub const RECORD_UNCONFIGURED: &str = "observed execution is unavailable without a record store: \
     the document names no [factory.record], and a run retains what it accepts there before it \
     reports it";

const RECORD_TIMEOUT: Duration = Duration::from_secs(120);

const WORKER_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(60);

pub const CONFINED_UNFINISHED: &str = "factory.isolation_profile = \"confined\" is unavailable in \
     this build: the agent's file tools and the acceptance gate do not run inside the worker yet, \
     so a confined run stops after the worker preflight";

const ACCEPTANCE_TIMEOUT: Duration = Duration::from_secs(300);

const ACCEPTANCE_SCRATCH: &str = "acceptance";

const UNROOTED: &str = "its acceptance root is not a relative path inside a workspace";

pub const NO_CREDENTIAL_PATH: &str = "the record store offers this remote no credential: it \
     passes no token and no SSH agent yet, so a remote that needs one cannot answer (docs/BACKLOG.md, \
     2026-10-18)";

#[derive(Debug, Deserialize)]
#[serde(try_from = "FactoryDocument")]
pub struct Factory {
    pub record: Option<RecordSettings>,
    pub record_prefix: String,
    pub lease: HumanDuration,
    pub isolation_profile: IsolationProfile,
    pub confined: Option<ConfinedDeclaration>,
    pub agent_profile: AgentSelection,
    pub budget: Budget,
    pub resources: Resources,
    pub context: Context,
    pub acceptance: Option<AcceptanceSettings>,
    pub provider: Option<Provider>,
    pub prices: Option<PriceProfile>,
    pub pricing: Option<Pricing>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FactoryDocument {
    mode: Mode,
    record_prefix: String,
    lease: HumanDuration,
    isolation_profile: IsolationProfile,
    agent_profile: AgentSelection,
    budget: BudgetDocument,
    resources: Resources,
    context: Context,
    #[serde(default)]
    record: Option<RecordSettings>,
    #[serde(default)]
    acceptance: Option<AcceptanceSettings>,
    #[serde(default)]
    provider: Option<ProviderDocument>,
    #[serde(default)]
    prices: Option<PricesDocument>,
    #[serde(default)]
    confined: Option<ConfinedTable>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfinedTable {
    pub image: config::EnvRef,
    pub cpus: u64,
    pub memory_bytes: u64,
    pub pids: u64,
    pub tmp_bytes: u64,
    #[serde(default)]
    pub caches: BTreeMap<String, PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderDocument {
    protocol: Protocol,
    reports_usage: bool,
    caps_output: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Provider {
    pub protocol: Protocol,
    pub contract: ProviderContract,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PricesDocument {
    revision: String,
    currency: String,
    fresh_input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "AcceptanceDocument")]
pub struct AcceptanceSettings {
    pub base: ObjectId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptanceDocument {
    base: String,
}

impl TryFrom<AcceptanceDocument> for AcceptanceSettings {
    type Error = Rule;

    fn try_from(document: AcceptanceDocument) -> Result<AcceptanceSettings, Rule> {
        ObjectId::parse(&document.base)
            .map(|base| AcceptanceSettings { base })
            .map_err(|_| {
                Rule::from(
                    "factory.acceptance.base is not a commit name: write the full 40-character \
                     lowercase hexadecimal name of the commit that holds the approved acceptance \
                     files",
                )
            })
    }
}

#[derive(Deserialize)]
#[serde(try_from = "RecordDocument")]
pub struct RecordSettings {
    pub repository: PathBuf,
    pub remote: String,
    pub policy: DeploymentRule,
}

impl std::fmt::Debug for RecordSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordSettings")
            .field("repository", &self.repository)
            .field("remote", &RECORD_REMOTE)
            .field("policy", &self.policy)
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordDocument {
    repository: PathBuf,
    remote: String,
    #[serde(default = "allowed")]
    policy: DeploymentRule,
}

fn allowed() -> DeploymentRule {
    DeploymentRule::Allow
}

impl TryFrom<RecordDocument> for RecordSettings {
    type Error = Rule;

    fn try_from(document: RecordDocument) -> Result<RecordSettings, Rule> {
        allowed_remote(&document.remote).map_err(|rule| {
            Rule::from(format!("{RECORD_REMOTE} is not an accepted remote: {rule}"))
        })?;
        Ok(RecordSettings {
            repository: document.repository,
            remote: document.remote,
            policy: document.policy,
        })
    }
}

impl RecordSettings {
    fn redacted(&self, text: &str) -> String {
        let canonical = Path::new(&self.remote)
            .canonicalize()
            .ok()
            .map(|path| path.display().to_string());
        [Some(self.remote.clone()), canonical]
            .into_iter()
            .flatten()
            .filter(|spelled| !spelled.is_empty())
            .fold(text.to_string(), |text, spelled| {
                text.replace(&spelled, RECORD_REMOTE)
            })
    }

    async fn authority(
        &self,
        namespace: &str,
        work: WorkKey,
        cancel: &CancellationToken,
    ) -> Result<RecordAuthority, StoreError> {
        RecordAuthority::open(
            &self.repository,
            &self.remote,
            namespace,
            work,
            record_git(),
            cancel,
        )
        .await
    }

    pub async fn reach(&self, namespace: &str) -> Result<usize, FactoryError> {
        let cancel = CancellationToken::new();
        RecordAuthority::reach(
            &self.repository,
            &self.remote,
            namespace,
            record_git(),
            &cancel,
        )
        .await
        .map_err(|error| self.store_refusal(error))
    }

    fn local(&self) -> bool {
        self.remote.starts_with('/') || self.remote.starts_with("file://")
    }

    fn unreachable(&self, error: &StoreError) -> String {
        let reason = self.redacted(&error.to_string());
        let networked = matches!(
            error,
            StoreError::Unavailable {
                operation: "ls-remote" | "fetch" | "push",
                ..
            }
        );
        match networked && !self.local() {
            true => format!("{reason}; {NO_CREDENTIAL_PATH}"),
            false => reason,
        }
    }

    fn store_refusal(&self, error: StoreError) -> FactoryError {
        let reason = self.redacted(&error.to_string());
        match fault(&error) {
            Fault::Unavailable => FactoryError::RecordUnavailable {
                reason: self.unreachable(&error),
            },
            Fault::Refused => FactoryError::RecordRefused { reason },
            Fault::Rejected => FactoryError::RecordDenied { reason },
            Fault::Corrupt => FactoryError::RecordCorrupt { reason },
        }
    }

    fn run_refusal(&self, error: RunError) -> FactoryError {
        let reason = self.redacted(&error.to_string());
        match error {
            RunError::Unsupported(path) => FactoryError::UnsupportedForm { path },
            RunError::Store(store) => self.store_refusal(store),
            RunError::Update(update) => self.update_refusal(update),
            RunError::Retain(retain) => self.retain_refusal(retain),
            RunError::Moved { held, current } => FactoryError::RecordMoved { held, current },
            RunError::Repository(_) | RunError::SettlementFailed { .. } => {
                FactoryError::RecordUnavailable { reason }
            }
            RunError::Blocked {
                cause: Blocking::Facts,
                ..
            } => FactoryError::FactsUnavailable {
                reasons: vec![reason],
            },
            RunError::Blocked {
                cause: Blocking::Unreadable,
                ..
            } => FactoryError::RecordUnavailable { reason },
            RunError::Blocked {
                cause: Blocking::Lost,
                ..
            } => FactoryError::RecordCorrupt { reason },
            RunError::Rejected(_) => FactoryError::Rejected { reason },
            RunError::Effect { source, .. } => match source.recurrence() {
                Recurrence::Correctable => FactoryError::TailIncomplete { reason },
                Recurrence::Awaiting => FactoryError::TailAwaiting { reason },
                Recurrence::Permanent => FactoryError::Failed { reason },
            },
            RunError::Lease(lease) | RunError::FanOut(FanOutError::Lease(lease)) => {
                self.lease_refusal(lease)
            }
            RunError::FanOutSuspended { .. } => FactoryError::JoinWaiting { reason },
            RunError::FanOutUnreachable { .. } => FactoryError::Rejected { reason },
            RunError::FanOut(FanOutError::Moved { held, current, .. }) => {
                FactoryError::RecordMoved { held, current }
            }
            RunError::FanOut(
                FanOutError::Record { .. }
                | FanOutError::Repository
                | FanOutError::NoRecord
                | FanOutError::NotRetained { .. },
            ) => FactoryError::RecordUnavailable { reason },
            RunError::FanOut(
                FanOutError::Share { .. }
                | FanOutError::Scheduler(SchedulerError::Exhausted { .. }),
            ) => FactoryError::BudgetExhausted { reason },
            RunError::FanOut(FanOutError::Scheduler(SchedulerError::Stale(_))) => {
                FactoryError::AdmissionHeld { reason }
            }
            RunError::FanOut(
                FanOutError::Hydrate { .. }
                | FanOutError::ConflictingOutput { .. }
                | FanOutError::Settled { .. },
            ) => FactoryError::RecordCorrupt { reason },
            RunError::FanOut(
                FanOutError::NoSuccessRequired
                | FanOutError::BoundExceeded { .. }
                | FanOutError::AuthorityBeyondParent { .. }
                | FanOutError::ProducedLane(_)
                | FanOutError::BeyondGrant(_)
                | FanOutError::UnpooledResource { .. }
                | FanOutError::BudgetBeyondEnvelope { .. }
                | FanOutError::EnvelopeNotOpen { .. }
                | FanOutError::ForeignAccount { .. }
                | FanOutError::Scheduler(
                    SchedulerError::NonCanonical { .. }
                    | SchedulerError::ClaimBeyondGrant { .. }
                    | SchedulerError::PoolBeyondGrant { .. }
                    | SchedulerError::BudgetBeyondGrant { .. }
                    | SchedulerError::ReservedEnvelope(_)
                    | SchedulerError::Unbudgeted(_)
                    | SchedulerError::DuplicateEnvelope(_)
                    | SchedulerError::ShareClosed { .. }
                    | SchedulerError::DuplicateNode(_)
                    | SchedulerError::UnknownDependency { .. }
                    | SchedulerError::Cycle(_)
                    | SchedulerError::NoAccount { .. }
                    | SchedulerError::Budget(_),
                )
                | FanOutError::Plan(_)
                | FanOutError::Identity(_)
                | FanOutError::Unwritable { .. }
                | FanOutError::Lost { .. },
            ) => FactoryError::Failed { reason },
            RunError::Claim { source, .. } => self.claim_refusal(*source, reason),
            RunError::NotSent { .. } => FactoryError::TailIncomplete { reason },
            RunError::Displaced { .. } => FactoryError::CandidateDisplaced { reason },
            RunError::Exhausted { .. } => FactoryError::BudgetExhausted { reason },
            RunError::Cadence(_) => FactoryError::ProfileRefused { reason },
            RunError::AgentAfterConstruct(_)
            | RunError::Delivery { .. }
            | RunError::Segment(_)
            | RunError::Admission { .. }
            | RunError::OpenEnvelope { .. }
            | RunError::Reservation(_)
            | RunError::Account(_)
            | RunError::Undeclared { .. }
            | RunError::Unregistered { .. }
            | RunError::Unsettled { .. }
            | RunError::Link(_)
            | RunError::Diverged { .. }
            | RunError::Reuse(_)
            | RunError::Step(_)
            | RunError::Empty
            | RunError::Untraced(_)
            | RunError::Unbounded(_)
            | RunError::Hydrate { .. }
            | RunError::Unserializable(..)
            | RunError::Acceptance(_)
            | RunError::Profile(_)
            | RunError::Development(_)
            | RunError::Unfinished(_)
            | RunError::Write(_)
            | RunError::Identity(_)
            | RunError::Renewal(_) => FactoryError::Failed { reason },
        }
    }

    fn lease_refusal(&self, error: LeaseError) -> FactoryError {
        let reason = self.redacted(&error.to_string());
        match error {
            LeaseError::Held { .. }
            | LeaseError::Superseded { .. }
            | LeaseError::Expired { .. } => FactoryError::AdmissionHeld { reason },
            LeaseError::Update(update) => self.update_refusal(update),
            LeaseError::EpochExhausted { .. }
            | LeaseError::TermOverflow { .. }
            | LeaseError::ClaimTaken { .. } => FactoryError::Failed { reason },
        }
    }

    fn claim_refusal(&self, error: DeliveryError, reason: String) -> FactoryError {
        match error {
            DeliveryError::AwaitingDecision { .. } => FactoryError::TailAwaiting { reason },
            DeliveryError::Destination { .. } => FactoryError::TailIncomplete { reason },
            DeliveryError::Lease(lease) | DeliveryError::Claim(ClaimError::Lease(lease)) => {
                self.lease_refusal(lease)
            }
            DeliveryError::Claim(ClaimError::Update(update)) => self.update_refusal(update),
            DeliveryError::Store(store) => self.store_refusal(store),
            DeliveryError::Unlinked { .. }
            | DeliveryError::ClassMismatch { .. }
            | DeliveryError::Outside { .. }
            | DeliveryError::Denied { .. }
            | DeliveryError::PayloadDiverged { .. }
            | DeliveryError::EpochDiverged { .. }
            | DeliveryError::Precondition { .. }
            | DeliveryError::Stale { .. }
            | DeliveryError::Unconverged { .. }
            | DeliveryError::Claim(
                ClaimError::IdentityConflict { .. }
                | ClaimError::Contested { .. }
                | ClaimError::Reclaimed { .. }
                | ClaimError::Vanished { .. }
                | ClaimError::Unbound { .. }
                | ClaimError::Renewal(_),
            ) => FactoryError::Failed { reason },
        }
    }

    fn update_refusal(&self, error: RecordUpdateError) -> FactoryError {
        let reason = self.redacted(&error.to_string());
        match error {
            RecordUpdateError::Denied { .. } => FactoryError::RecordDenied { reason },
            RecordUpdateError::AwaitingDecision { .. } => FactoryError::RecordAwaiting { reason },
            RecordUpdateError::GrantDiverged { .. } | RecordUpdateError::Unauthorized { .. } => {
                FactoryError::Failed { reason }
            }
            RecordUpdateError::Record(_) => FactoryError::RecordCorrupt { reason },
            RecordUpdateError::Store(store) => self.store_refusal(store),
        }
    }

    fn retain_refusal(&self, error: RetainError) -> FactoryError {
        match error {
            RetainError::Update(update) => self.update_refusal(update),
            RetainError::Store(store) => self.store_refusal(store),
            RetainError::Lease(LeaseError::Update(update)) => self.update_refusal(update),
            RetainError::NothingOffered
            | RetainError::Incomplete { .. }
            | RetainError::ConflictingOutput { .. }
            | RetainError::NotRetained { .. }
            | RetainError::NotSuperseded { .. }
            | RetainError::Leased { .. }
            | RetainError::OutsideLease { .. }
            | RetainError::Settlement(_)
            | RetainError::Lease(
                LeaseError::Held { .. }
                | LeaseError::Superseded { .. }
                | LeaseError::Expired { .. }
                | LeaseError::EpochExhausted { .. }
                | LeaseError::TermOverflow { .. }
                | LeaseError::ClaimTaken { .. },
            ) => FactoryError::Failed {
                reason: self.redacted(&error.to_string()),
            },
        }
    }
}

fn record_git() -> GitCli {
    GitCli::new(PathBuf::from("git"), String::new(), "", RECORD_TIMEOUT)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Fault {
    Unavailable,
    Refused,
    Rejected,
    Corrupt,
}

fn fault(error: &StoreError) -> Fault {
    match error {
        StoreError::RepositoryUnavailable { .. } | StoreError::Unavailable { .. } => {
            Fault::Unavailable
        }
        StoreError::Redirected { .. }
        | StoreError::InvalidNamespace { .. }
        | StoreError::InvalidRemote { .. } => Fault::Refused,
        StoreError::Rejected { .. } => Fault::Rejected,
        StoreError::ForeignRecord { .. }
        | StoreError::Predecessor { .. }
        | StoreError::Record(_)
        | StoreError::Artifact(_)
        | StoreError::EntryConflict { .. } => Fault::Corrupt,
    }
}

struct RunPolicy {
    record: DeploymentRule,
    tail: Vec<(EffectName, DeploymentRule)>,
}

impl DeploymentPolicy for RunPolicy {
    fn rule_for(&self, kind: &EffectName) -> DeploymentRule {
        if kind.as_str() == RECORD_UPDATED {
            return self.record;
        }
        self.tail
            .iter()
            .find(|(name, _)| name == kind)
            .map_or(DeploymentRule::Deny, |(_, rule)| *rule)
    }
}

fn run_policy(config: &Config, store: &RecordSettings, steps: &[TailStep<'_>]) -> RunPolicy {
    RunPolicy {
        record: strictest(
            config,
            Some(store.policy),
            &EffectName::shipped(RECORD_UPDATED),
        ),
        tail: steps
            .iter()
            .map(|step| (step.kind.clone(), strictest(config, None, &step.kind)))
            .collect(),
    }
}

fn strictest(config: &Config, own: Option<DeploymentRule>, kind: &EffectName) -> DeploymentRule {
    let strictness = |rule: &DeploymentRule| match rule {
        DeploymentRule::Allow => 0,
        DeploymentRule::RequireHuman => 1,
        DeploymentRule::Deny => 2,
    };
    [
        own,
        config
            .github
            .as_ref()
            .map(|github| github.policy.rule_for(kind)),
    ]
    .into_iter()
    .flatten()
    .max_by_key(strictness)
    .unwrap_or(DeploymentRule::Allow)
}

struct Untraced;

impl EffectTrace for Untraced {
    fn step(&self, _kind: &EffectName, _step: ExecutionStep) {}
}

struct WallClock;

impl Clock for WallClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            })
    }
}

struct Opened {
    limits: BudgetLimits,
    verification: Spent,
    room: Spent,
}

struct Gated {
    oracle: Oracle,
    validator: Validator,
    profile: Selected,
    host: TrustedHost,
    reviewer: Box<dyn SemanticReviewer + Send>,
    steps: Vec<TailStep<'static>>,
    context: EffectContext,
    owner: String,
    term_ms: u64,
    metering: Option<Metering>,
    developer: Option<Box<dyn Drafter + Send>>,
}

impl Gated {
    fn acceptance(&self) -> runner::Acceptance<'_> {
        runner::Acceptance {
            oracle: &self.oracle,
            validator: &self.validator,
            worker: &self.host,
            reviewer: &*self.reviewer,
            profile: &self.profile,
            developer: self
                .developer
                .as_deref()
                .map(|developer| developer as &dyn Drafter),
        }
    }

    fn budget(&self, factory: &Factory, opened: Option<Opened>) -> Option<runner::Budget<'_>> {
        let metering = self.metering.clone()?;
        let budget = &factory.budget;
        let room = opened.as_ref().map(|opened| opened.room);
        let (limits, verification) = opened.map_or_else(
            || {
                let deadline =
                    u64::try_from(budget.deadline.as_duration().as_millis()).unwrap_or(u64::MAX);
                (
                    BudgetLimits {
                        max_calls: budget.max_calls,
                        max_processed_tokens: budget.max_processed_tokens,
                        max_cost_micros: budget.max_cost_micros,
                        expires_at_unix_ms: WallClock.now_ms().saturating_add(deadline),
                    },
                    Spent {
                        calls: budget.verification_calls,
                        processed_tokens: budget.verification_tokens.unwrap_or(0),
                        cost_micros: budget.verification_cost_micros.unwrap_or(0),
                    },
                )
            },
            |opened| (opened.limits, opened.verification),
        );
        let room = room.unwrap_or(Spent {
            calls: limits.max_calls.saturating_sub(verification.calls),
            processed_tokens: limits
                .max_processed_tokens
                .saturating_sub(verification.processed_tokens),
            cost_micros: limits
                .max_cost_micros
                .map_or(u64::MAX, |max| max.saturating_sub(verification.cost_micros)),
        });
        let cost = |micros: u64| {
            limits.max_cost_micros?;
            let profile = metering.pricing()?.profile();
            Some(EstimatedCost {
                micros,
                revision: profile.revision().clone(),
                rates: *profile.rates(),
            })
        };
        Some(runner::Budget {
            owner: &self.owner,
            term_ms: self.term_ms,
            clock: Arc::new(WallClock),
            limits,
            verification,
            allowance: Reservation {
                calls: room.calls,
                processed_tokens: room.processed_tokens,
                cost: cost(room.cost_micros),
            },
            review: Reservation {
                calls: verification.calls,
                processed_tokens: verification.processed_tokens,
                cost: cost(verification.cost_micros),
            },
            metering,
        })
    }

    fn tail(&self) -> Option<Tail<'_>> {
        (!self.steps.is_empty()).then(|| Tail {
            context: &self.context,
            trace: &Untraced,
            steps: &self.steps,
            admission: Admission {
                clock: Arc::new(WallClock),
                owner: &self.owner,
                term_ms: self.term_ms,
            },
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    Observed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(try_from = "String")]
pub struct AgentSelection(String);

impl AgentSelection {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AgentSelection {
    type Error = Rule;

    fn try_from(id: String) -> Result<AgentSelection, Rule> {
        let legal =
            |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-');
        match !id.is_empty() && id.chars().all(legal) {
            true => Ok(AgentSelection(id)),
            false => Err(Rule::from(
                "factory.agent_profile is not a profile id: write lowercase ASCII letters, \
                 digits, `_` and `-`, such as \"current\"",
            )),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetDocument {
    max_calls: u64,
    max_processed_tokens: u64,
    deadline: HumanDuration,
    verification_calls: u64,
    max_cost_micros: Option<u64>,
    verification_tokens: Option<u64>,
    verification_cost_micros: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Budget {
    pub max_calls: u64,
    pub max_processed_tokens: u64,
    pub deadline: HumanDuration,
    pub verification_calls: u64,
    pub max_cost_micros: Option<u64>,
    pub verification_tokens: Option<u64>,
    pub verification_cost_micros: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub model_requests: u64,
    pub commands: u64,
    pub provider_requests: u64,
}

impl Resources {
    pub fn pools(&self) -> Pools {
        let slots = |limit: u64| u32::try_from(limit).unwrap_or(u32::MAX);
        Pools {
            model: slots(self.model_requests),
            command: slots(self.commands),
            provider: slots(self.provider_requests),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Context {
    pub max_prompt_tokens: u64,
    pub max_result_bytes: u64,
    pub max_repeated_queries: u64,
    #[serde(default = "referenced")]
    pub reuse: Reuse,
}

fn referenced() -> Reuse {
    Reuse::Reference
}

pub const CONTEXT_ESTIMATOR: TokenEstimator = TokenEstimator::ConservativeBytes;

impl Context {
    pub fn settings(&self) -> ContextSettings {
        let queries = u32::try_from(self.max_repeated_queries).unwrap_or(u32::MAX);
        ContextSettings {
            bound: ContextBound {
                max_prompt_tokens: self.max_prompt_tokens,
                max_result_bytes: self.max_result_bytes,
            },
            estimator: CONTEXT_ESTIMATOR,
            allowance: NoProgressAllowance {
                max_repeated_queries: NonZeroU32::new(queries).unwrap_or(NonZeroU32::MAX),
            },
            reuse: self.reuse,
        }
    }
}

impl TryFrom<FactoryDocument> for Factory {
    type Error = Rule;

    fn try_from(document: FactoryDocument) -> Result<Factory, Rule> {
        let FactoryDocument {
            mode: Mode::Observed,
            record_prefix,
            lease,
            isolation_profile,
            agent_profile,
            budget,
            resources,
            context,
            record,
            acceptance,
            provider,
            prices,
            confined,
        } = document;
        ref_prefix(&record_prefix)?;
        let confined =
            match (isolation_profile, confined) {
                (IsolationProfile::TrustedHost, None) => None,
                (IsolationProfile::TrustedHost, Some(_)) => {
                    return Err(Rule::from(
                        "[factory.confined] declares a worker container, and \
                     factory.isolation_profile = \"trusted-host\" runs commands on the host: \
                     remove the table, or name \"confined\"",
                    ))
                }
                (IsolationProfile::Confined, None) => return Err(Rule::from(
                    "factory.isolation_profile = \"confined\" needs a [factory.confined] table \
                     naming image, cpus, memory_bytes, pids and tmp_bytes",
                )),
                (IsolationProfile::Confined, Some(confined)) => Some(contained(confined)?),
            };
        let provider = provider.map(provided).transpose()?;
        let prices = prices.map(priced).transpose()?;
        let pricing = match (&prices, &provider) {
            (Some(prices), Some(provider)) => Some(
                Pricing::conservative(prices.clone(), provider.contract).map_err(|refused| {
                    Rule::from(format!(
                        "factory.prices needs a conservative provider contract, and \
                         [factory.provider] gives none: {refused}"
                    ))
                })?,
            ),
            _ => None,
        };
        money(&budget, prices.as_ref(), provider.as_ref())?;
        for (key, limit) in [
            ("factory.budget.max_calls", budget.max_calls),
            (
                "factory.budget.max_processed_tokens",
                budget.max_processed_tokens,
            ),
            (
                "factory.budget.verification_calls",
                budget.verification_calls,
            ),
            ("factory.resources.model_requests", resources.model_requests),
            ("factory.resources.commands", resources.commands),
            (
                "factory.resources.provider_requests",
                resources.provider_requests,
            ),
            (
                "factory.context.max_prompt_tokens",
                context.max_prompt_tokens,
            ),
            ("factory.context.max_result_bytes", context.max_result_bytes),
            (
                "factory.context.max_repeated_queries",
                context.max_repeated_queries,
            ),
        ] {
            if limit == 0 {
                return Err(Rule::from(format!(
                    "{key} is 0, a bound no work can satisfy: name a positive limit"
                )));
            }
        }
        for (key, limit) in [
            ("factory.resources.model_requests", resources.model_requests),
            ("factory.resources.commands", resources.commands),
            (
                "factory.resources.provider_requests",
                resources.provider_requests,
            ),
            (
                "factory.context.max_repeated_queries",
                context.max_repeated_queries,
            ),
        ] {
            if limit > u64::from(u32::MAX) {
                return Err(Rule::from(format!(
                    "{key} is {limit}, and the scheduler counts at most {} of it: name a \
                     smaller limit",
                    u32::MAX
                )));
            }
        }
        for (key, limit) in [
            (
                "factory.budget.verification_tokens",
                budget.verification_tokens,
            ),
            ("factory.budget.max_cost_micros", budget.max_cost_micros),
            (
                "factory.budget.verification_cost_micros",
                budget.verification_cost_micros,
            ),
        ] {
            if limit == Some(0) {
                return Err(Rule::from(format!(
                    "{key} is 0, a bound no work can satisfy: name a positive limit"
                )));
            }
        }
        if budget.verification_calls > budget.max_calls {
            return Err(Rule::from(format!(
                "factory.budget.verification_calls is {} and factory.budget.max_calls is {}: the \
                 verification allowance is withheld from the calls, so it cannot exceed them",
                budget.verification_calls, budget.max_calls
            )));
        }
        for (reserve, key, limit, limited) in [
            (
                budget.verification_tokens,
                "factory.budget.verification_tokens",
                Some(budget.max_processed_tokens),
                "factory.budget.max_processed_tokens",
            ),
            (
                budget.verification_cost_micros,
                "factory.budget.verification_cost_micros",
                budget.max_cost_micros,
                "factory.budget.max_cost_micros",
            ),
        ] {
            if let (Some(reserve), Some(limit)) = (reserve, limit) {
                if reserve > limit {
                    return Err(Rule::from(format!(
                        "{key} is {reserve} and {limited} is {limit}: the verification \
                         allowance is withheld from the limit, so it cannot exceed it"
                    )));
                }
            }
        }
        Ok(Factory {
            record,
            record_prefix,
            lease,
            isolation_profile,
            confined,
            agent_profile,
            budget: Budget {
                max_calls: budget.max_calls,
                max_processed_tokens: budget.max_processed_tokens,
                deadline: budget.deadline,
                verification_calls: budget.verification_calls,
                max_cost_micros: budget.max_cost_micros,
                verification_tokens: budget.verification_tokens,
                verification_cost_micros: budget.verification_cost_micros,
            },
            resources,
            context,
            acceptance,
            provider,
            prices,
            pricing,
        })
    }
}

impl std::fmt::Debug for ConfinedTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfinedTable")
            .field("image", &self.image)
            .field("cpus", &self.cpus)
            .field("memory_bytes", &self.memory_bytes)
            .field("pids", &self.pids)
            .field("tmp_bytes", &self.tmp_bytes)
            .field("caches", &self.caches.keys().collect::<Vec<_>>())
            .finish()
    }
}

fn contained(confined: ConfinedTable) -> Result<ConfinedDeclaration, Rule> {
    let bound = |key: &str, limit: u64| {
        std::num::NonZeroU64::new(limit).ok_or_else(|| {
            Rule::from(format!(
                "{key} is 0, a bound no work can satisfy: name a positive limit"
            ))
        })
    };
    let bounds = Bounds {
        cpus: bound("factory.confined.cpus", confined.cpus)?,
        memory_bytes: bound("factory.confined.memory_bytes", confined.memory_bytes)?,
        pids: bound("factory.confined.pids", confined.pids)?,
        tmp_bytes: bound("factory.confined.tmp_bytes", confined.tmp_bytes)?,
    };
    if !confined
        .caches
        .keys()
        .all(|name| mountable_cache_name(name))
    {
        return Err(Rule::from(
            "factory.confined.caches names a cache fiddle cannot mount: name each cache with \
             lowercase ASCII letters, digits, `_` and `-`",
        ));
    }
    if !confined.caches.values().all(|source| source.is_absolute()) {
        return Err(Rule::from(
            "factory.confined.caches names a relative path: name each dependency cache by an \
             absolute path on this host",
        ));
    }
    Ok(ConfinedDeclaration {
        image: confined.image.env,
        bounds,
        commands: vec![],
        caches: confined
            .caches
            .into_iter()
            .map(|(name, source)| Cache { name, source })
            .collect(),
    })
}

fn provided(document: ProviderDocument) -> Result<Provider, Rule> {
    let contract = ProviderContract {
        shape: TransportProfile::supported(document.protocol).usage.shape,
        reports_usage: document.reports_usage,
        caps_output: document.caps_output,
    };
    contract.bounds_requests().map_err(|refused| {
        Rule::from(format!(
            "factory.provider cannot meter a paid request: {refused}; an attempt envelope \
             reserves each request at its maximum output before it sends it"
        ))
    })?;
    Ok(Provider {
        protocol: document.protocol,
        contract,
    })
}

fn priced(document: PricesDocument) -> Result<PriceProfile, Rule> {
    PriceProfile::new(
        &document.revision,
        &document.currency,
        TokenRates {
            fresh_input: document.fresh_input,
            cache_read: document.cache_read,
            cache_write: document.cache_write,
            output: document.output,
        },
    )
    .map_err(|refused| {
        Rule::from(format!(
            "factory.prices is not a price profile: {refused}; a recorded charge names the \
             revision and the currency of the rates it used"
        ))
    })
}

fn money(
    budget: &BudgetDocument,
    prices: Option<&PriceProfile>,
    provider: Option<&Provider>,
) -> Result<(), Rule> {
    let Some(_) = budget.max_cost_micros else {
        return match budget.verification_cost_micros {
            Some(_) => Err(Rule::from(
                "factory.budget.verification_cost_micros withholds money for verification, and \
                 factory.budget.max_cost_micros names no money limit to withhold it from",
            )),
            None => Ok(()),
        };
    };
    if prices.is_none() {
        return Err(Rule::from(
            "factory.budget.max_cost_micros needs a price profile: add [factory.prices] with a \
             revision, a currency and the four token rates in micros",
        ));
    }
    if provider.is_none() {
        return Err(Rule::from(
            "factory.budget.max_cost_micros needs a conservative provider contract: add \
             [factory.provider] with the protocol and the usage the provider reports",
        ));
    }
    if budget.verification_cost_micros.is_none() {
        return Err(Rule::from(
            "factory.budget.max_cost_micros needs factory.budget.verification_cost_micros: the \
             money for verification is withheld before implementation starts",
        ));
    }
    Ok(())
}

fn ref_prefix(prefix: &str) -> Result<(), Rule> {
    let legal = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-');
    let segment = |s: &str| !s.is_empty() && s.chars().all(legal);
    match prefix.split('/').all(segment) {
        true => Ok(()),
        false => Err(Rule::from(
            "factory.record_prefix is not a ref namespace: write segments of lowercase ASCII \
             letters, digits, `_` and `-`, separated by `/`",
        )),
    }
}

pub struct FactSource {
    pub fact: &'static str,
    pub path: &'static str,
}

pub type Reviewing = fn(&Arc<Clients>) -> Box<dyn SemanticReviewer + Send>;

pub type Developing = fn(&Arc<Clients>) -> Box<dyn Drafter + Send>;

pub struct Gate {
    pub capability: &'static str,
    pub root: &'static str,
    pub validator: fn() -> Validator,
    pub reviewer: Reviewing,
    pub tail: fn() -> Vec<TailStep<'static>>,
    pub transport: fn(&Clients) -> Option<Protocol>,
    pub profiles: Option<fn(DefinitionDigest) -> Approved>,
    pub developer: Option<Developing>,
}

pub struct Application {
    pub effects: &'static [EffectDescriptor],
    pub registrations: fn(&Arc<Clients>) -> Vec<Registration>,
    pub facts: &'static [FactSource],
    pub gates: &'static [Gate],
}

pub const BUILT_IN: Application = Application {
    effects: &[],
    registrations: built_in::registrations,
    facts: &[],
    gates: &[Gate {
        capability: built_in::BRIEF,
        root: built_in::ORACLE_ROOT,
        validator: built_in::validator,
        reviewer: built_in::reviewer,
        tail: Vec::new,
        transport: Clients::protocol,
        profiles: None,
        developer: None,
    }],
};

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ClientRefusal {
    #[error("the document names no {table} table")]
    Unconfigured { table: &'static str },

    #[error("{table} names its {part} in {variable}, and that variable is unset or empty")]
    Unresolved {
        table: &'static str,
        part: &'static str,
        variable: String,
    },

    #[error("the {table} client could not be built from the document")]
    Unbuilt { table: &'static str },
}

const AGENT_TABLE: &str = "[agent]";

const JIRA_TABLE: &str = "[jira]";

const GITHUB_TABLE: &str = "[github]";

struct ModelSettings {
    protocol: Protocol,
    thinking: Thinking,
    base_url: String,
    key: String,
    variable: String,
    model: String,
}

struct JiraSettings {
    base_url: String,
    user: String,
    token: String,
    timeout: Duration,
}

struct GitHubSettings {
    repository: String,
    program: PathBuf,
    args: Vec<String>,
    git: PathBuf,
    token: String,
    variable: String,
    config_dir: PathBuf,
    timeout: Duration,
}

type Resolved<T> = Option<Result<T, ClientRefusal>>;

#[derive(Default)]
pub struct Clients {
    model: Resolved<ModelSettings>,
    jira: Resolved<JiraSettings>,
    github: Resolved<GitHubSettings>,
}

impl std::fmt::Debug for Clients {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = |resolved: Option<Result<(), &ClientRefusal>>| match resolved {
            None => "unconfigured".to_string(),
            Some(Ok(())) => "resolved".to_string(),
            Some(Err(refusal)) => refusal.to_string(),
        };
        f.debug_struct("Clients")
            .field(
                "model",
                &state(self.model.as_ref().map(|r| r.as_ref().map(|_| ()))),
            )
            .field(
                "jira",
                &state(self.jira.as_ref().map(|r| r.as_ref().map(|_| ()))),
            )
            .field(
                "github",
                &state(self.github.as_ref().map(|r| r.as_ref().map(|_| ()))),
            )
            .finish()
    }
}

fn environment(
    table: &'static str,
    part: &'static str,
    variable: &str,
) -> Result<String, ClientRefusal> {
    std::env::var(variable)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ClientRefusal::Unresolved {
            table,
            part,
            variable: variable.to_string(),
        })
}

fn resolved<'a, T>(resolved: &'a Resolved<T>, table: &'static str) -> Result<&'a T, ClientRefusal> {
    match resolved {
        None => Err(ClientRefusal::Unconfigured { table }),
        Some(Err(refusal)) => Err(refusal.clone()),
        Some(Ok(settings)) => Ok(settings),
    }
}

impl Clients {
    pub fn configured(config: &Config) -> Clients {
        Clients {
            model: config.agent.as_ref().map(|agent| {
                let base_url = match &agent.base_url {
                    config::WrittenOrNamed::Written(written) => written.clone(),
                    config::WrittenOrNamed::Named(variable) => {
                        environment(AGENT_TABLE, "base_url", variable)?
                    }
                };
                Ok(ModelSettings {
                    protocol: agent.protocol,
                    thinking: agent.thinking,
                    base_url,
                    key: environment(AGENT_TABLE, "api_key", &agent.api_key.env)?,
                    variable: agent.api_key.env.clone(),
                    model: agent.model.clone(),
                })
            }),
            jira: config.jira.as_ref().map(|jira| {
                Ok(JiraSettings {
                    base_url: jira.base_url.clone().unwrap_or_else(|| jira.site.clone()),
                    user: environment(JIRA_TABLE, "user", &jira.user.env)?,
                    token: environment(JIRA_TABLE, "token", &jira.token.env)?,
                    timeout: jira.timeout.as_duration(),
                })
            }),
            github: config.github.as_ref().map(|github| {
                Ok(GitHubSettings {
                    repository: github.repo.to_string(),
                    program: PathBuf::from(&github.cli.program),
                    args: github.cli.args.clone(),
                    git: github.git.clone(),
                    token: environment(GITHUB_TABLE, "token", &github.token.env)?,
                    variable: github.token.env.clone(),
                    config_dir: github.config_dir.clone(),
                    timeout: github.timeout.as_duration(),
                })
            }),
        }
    }

    pub fn protocol(&self) -> Option<Protocol> {
        Some(
            self.model
                .as_ref()
                .and_then(|model| model.as_ref().ok())
                .map_or_else(Protocol::default, |model| model.protocol),
        )
    }

    pub fn model_name(&self) -> Result<&str, ClientRefusal> {
        resolved(&self.model, AGENT_TABLE).map(|model| model.model.as_str())
    }

    pub fn model(&self) -> Result<Gateway, ClientRefusal> {
        let model = resolved(&self.model, AGENT_TABLE)?;
        completion_model(
            model.protocol,
            model.thinking,
            &model.base_url,
            model.key.clone(),
            &model.variable,
            &model.model,
        )
        .map_err(|_| ClientRefusal::Unbuilt { table: AGENT_TABLE })
    }

    pub fn jira(&self) -> Result<JiraHttp, ClientRefusal> {
        let jira = resolved(&self.jira, JIRA_TABLE)?;
        JiraHttp::new(&jira.base_url, &jira.user, &jira.token, jira.timeout)
            .map_err(|_| ClientRefusal::Unbuilt { table: JIRA_TABLE })
    }

    pub fn repository(&self) -> Result<&str, ClientRefusal> {
        resolved(&self.github, GITHUB_TABLE).map(|github| github.repository.as_str())
    }

    pub fn github(&self) -> Result<GhCli, ClientRefusal> {
        let github = resolved(&self.github, GITHUB_TABLE)?;
        std::fs::create_dir_all(&github.config_dir).map_err(|_| ClientRefusal::Unbuilt {
            table: GITHUB_TABLE,
        })?;
        Ok(GhCli::new(
            github.program.clone(),
            github.args.clone(),
            github.token.clone(),
            &github.variable,
            github.config_dir.clone(),
            github.timeout,
        ))
    }

    pub fn git(&self) -> Result<GitCli, ClientRefusal> {
        let github = resolved(&self.github, GITHUB_TABLE)?;
        Ok(GitCli::new(
            github.git.clone(),
            github.token.clone(),
            &github.variable,
            github.timeout,
        ))
    }

    pub fn unresolved(&self) -> Option<ClientRefusal> {
        [
            self.model.as_ref().and_then(|model| model.as_ref().err()),
            self.jira.as_ref().and_then(|jira| jira.as_ref().err()),
            self.github
                .as_ref()
                .and_then(|github| github.as_ref().err()),
        ]
        .into_iter()
        .flatten()
        .next()
        .cloned()
    }

    fn effects(
        &self,
        work: PathBuf,
        cancel: &CancellationToken,
    ) -> Result<EffectContext, ClientRefusal> {
        Ok(EffectContext {
            gh: self.github.is_some().then(|| self.github()).transpose()?,
            git: self.github.is_some().then(|| self.git()).transpose()?,
            jira: self.jira.is_some().then(|| self.jira()).transpose()?,
            work,
            cancel: cancel.clone(),
        })
    }
}

mod built_in {
    use std::sync::Arc;

    use fiddle_core::{CapabilityId, ProducerProfile};
    use fiddle_runtime::agent::account::{Refused, RequestAccount};
    use fiddle_runtime::evaluate::{Check, Success};
    use fiddle_runtime::factory::evaluation::{
        Conclusion, Judgment, ReviewRequest, ReviewUnavailable, SemanticReview, SemanticReviewer,
        Validator,
    };
    use fiddle_runtime::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
    use fiddle_runtime::factory::registry::{
        CapabilityDefinition, CapabilityDescriptor, ContractRequirements, Registration,
    };
    use rig_core::completion::message::AssistantContent;
    use rig_core::completion::CompletionModel;
    use tokio_util::sync::CancellationToken;

    use super::{ClientRefusal, Clients};

    pub const BRIEF: &str = "fiddle.brief";

    pub const ORACLE_ROOT: &str = "fiddle/acceptance";

    const ORACLE_CHECK: &str = "fiddle/acceptance/brief.sh";

    const ACCEPTANCE: &str =
        "the brief states what the issue and its pull request conversation ask";

    const PROMPT: &str = "Write a brief of one paragraph that states what the issue and the pull \
         request conversation below ask for.";

    const MAX_OUTPUT_TOKENS: u64 = 512;

    const VERDICT: &str = "Answer with the one word satisfied or unsatisfied.";

    const SATISFIED: &str = "satisfied";

    #[derive(
        Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
    )]
    pub struct BriefInput {
        pub issue: String,
        pub pull_request: u64,
    }

    #[derive(
        Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
    )]
    pub struct Brief {
        pub text: String,
    }

    pub fn registrations(clients: &Arc<Clients>) -> Vec<Registration> {
        let clients = Arc::clone(clients);
        vec![Registration::new(move || Briefing::connected(&clients))]
    }

    pub fn validator() -> Validator {
        Validator {
            checks: vec![Check {
                program: "sh".to_string(),
                args: vec![ORACLE_CHECK.to_string()],
                success: Success::ExitZero,
            }],
            review: SemanticReview::Required {
                clauses: vec![ACCEPTANCE.to_string()],
            },
        }
    }

    pub fn reviewer(clients: &Arc<Clients>) -> Box<dyn SemanticReviewer + Send> {
        Box::new(ModelReviewer {
            clients: Arc::clone(clients),
        })
    }

    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: ACCEPTANCE.to_string(),
        }
    }

    struct Briefing {
        clients: Arc<Clients>,
    }

    impl Briefing {
        fn connected(clients: &Arc<Clients>) -> Result<Briefing, String> {
            let refused = |refusal: ClientRefusal| refusal.to_string();
            clients.model_name().map_err(refused)?;
            clients.repository().map_err(refused)?;
            clients.jira().map_err(refused)?;
            Ok(Briefing {
                clients: Arc::clone(clients),
            })
        }
    }

    impl CapabilityDefinition for Briefing {
        type Input = BriefInput;
        type Output = Brief;

        fn compose(&self, input: BriefInput) -> Result<Plan<Brief>, PlanError> {
            issue_key(&input.issue)?;
            Ok(Plan::new(
                input,
                step(
                    "brief",
                    BriefStep {
                        clients: Arc::clone(&self.clients),
                    },
                )?,
            ))
        }

        fn descriptor() -> CapabilityDescriptor {
            CapabilityDescriptor::of::<Briefing>(CapabilityId(BRIEF), 1, requirements())
        }
    }

    struct BriefStep {
        clients: Arc<Clients>,
    }

    fn issue_key(key: &str) -> Result<(), PlanError> {
        let (project, number) = key.split_once('-').unwrap_or_default();
        let named = project.starts_with(|c: char| c.is_ascii_uppercase())
            && project
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit());
        match named {
            true => Ok(()),
            false => Err(PlanError::BoundaryInput(
                "the input names no Jira issue key such as PROJ-123".to_string(),
            )),
        }
    }

    async fn completed(
        clients: &Clients,
        account: &RequestAccount,
        prompt: String,
    ) -> Result<String, String> {
        let gateway = clients.model().map_err(|refusal| refusal.to_string())?;
        let request = gateway
            .model
            .completion_request(prompt)
            .max_tokens(MAX_OUTPUT_TOKENS)
            .build();
        let answered = account
            .model(gateway.model)
            .completion(request)
            .await
            .map_err(|error| match Refused::of(&error) {
                Some(refused) => refused.to_string(),
                None => "the model request through [agent] failed".to_string(),
            })?;
        Ok(answered
            .choice
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect())
    }

    impl BriefStep {
        async fn brief(
            &self,
            input: &BriefInput,
            account: &RequestAccount,
        ) -> Result<Brief, StepFailure> {
            let failed = |reason: &str| StepFailure(reason.to_string());
            let refused = |refusal: ClientRefusal| StepFailure(refusal.to_string());
            let key = &input.issue;
            let cancel = CancellationToken::new();
            let issue = self
                .clients
                .jira()
                .map_err(refused)?
                .api(
                    "GET",
                    &format!("/rest/api/3/issue/{key}?fields=summary,description"),
                    None,
                    &cancel,
                )
                .await
                .map_err(|_| failed("the Jira site did not answer the issue read"))?;
            if !(200..300).contains(&issue.status) {
                return Err(StepFailure(format!(
                    "the Jira site answered HTTP {} to the issue read",
                    issue.status
                )));
            }
            let repository = self.clients.repository().map_err(refused)?;
            let conversation = self
                .clients
                .github()
                .map_err(refused)?
                .api(
                    "GET",
                    &format!("/repos/{repository}/issues/{}/comments", input.pull_request),
                    None,
                    &cancel,
                )
                .await
                .map_err(|_| failed("GitHub did not answer the conversation read"))?;
            if !(200..300).contains(&conversation.status) {
                return Err(StepFailure(format!(
                    "GitHub answered HTTP {} to the conversation read",
                    conversation.status
                )));
            }
            let comments: Vec<&str> = conversation
                .body
                .as_array()
                .map(|comments| {
                    comments
                        .iter()
                        .filter_map(|comment| comment["body"].as_str())
                        .collect()
                })
                .unwrap_or_default();
            let prompt = format!(
                "{PROMPT}\n\nIssue {key}: {}\n\nPull request #{} conversation:\n{}",
                issue.body["fields"],
                input.pull_request,
                comments.join("\n---\n")
            );
            let text = completed(&self.clients, account, prompt)
                .await
                .map_err(StepFailure)?;
            Ok(Brief { text })
        }
    }

    impl PureStep for BriefStep {
        type Input = BriefInput;
        type Output = Brief;

        fn requirements(&self) -> ContractRequirements {
            requirements()
        }

        fn producer(&self) -> Option<ProducerProfile> {
            Some(ProducerProfile {
                model: self.clients.model_name().unwrap_or_default().to_string(),
                reasoning: "none".to_string(),
                prompt: PROMPT.to_string(),
                tools: vec![],
                guides: vec![],
                context_policy: "bounded".to_string(),
                feedback: "final_gate".to_string(),
            })
        }

        fn run(&self, _input: BriefInput) -> Result<Brief, StepFailure> {
            Err(StepFailure(
                "the brief step runs only under an attempt envelope, so it sent no request"
                    .to_string(),
            ))
        }

        fn run_accounted(
            &self,
            input: BriefInput,
            account: &RequestAccount,
        ) -> Result<Brief, StepFailure> {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| {
                                StepFailure("the brief step could not start a runtime".to_string())
                            })?
                            .block_on(self.brief(&input, account))
                    })
                    .join()
                    .unwrap_or_else(|_| {
                        Err(StepFailure("the brief step did not finish".to_string()))
                    })
            })
        }
    }

    struct ModelReviewer {
        clients: Arc<Clients>,
    }

    #[async_trait::async_trait]
    impl SemanticReviewer for ModelReviewer {
        fn debits_account(&self) -> bool {
            true
        }

        async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
            let account = request.account.ok_or_else(|| {
                ReviewUnavailable(
                    "the review runs only under an attempt envelope, so it sent no request"
                        .to_string(),
                )
            })?;
            let checks: Vec<String> = request
                .facts
                .checks
                .iter()
                .map(|check| serde_json::to_string(check).unwrap_or_default())
                .collect();
            let prompt = format!(
                "Review the candidate {} against each clause.\nClauses:\n{}\nChecks:\n{}\n{VERDICT}",
                request.binding.candidate.object,
                request.clauses.join("\n"),
                checks.join("\n")
            );
            let answer = completed(&self.clients, account, prompt)
                .await
                .map_err(ReviewUnavailable)?;
            Ok(Judgment {
                conclusion: match answer.trim().eq_ignore_ascii_case(SATISFIED) {
                    true => Conclusion::Satisfied,
                    false => Conclusion::Unsatisfied,
                },
                rationale: answer,
                uncertainty: "low".to_string(),
                dispositions: vec![],
            })
        }
    }
}

struct LinkedGate {
    gate: &'static Gate,
    root: WorkspacePath,
}

struct Assembled {
    registry: CapabilityRegistry,
    gates: Vec<LinkedGate>,
}

impl Assembled {
    fn gate(&self, capability: &str) -> Option<&LinkedGate> {
        self.gates
            .iter()
            .find(|linked| linked.gate.capability == capability)
    }
}

impl Application {
    fn assemble(&self, clients: &Arc<Clients>) -> Result<Assembled, FactoryError> {
        if !self.effects.is_empty() {
            install(self.effects).map_err(FactoryError::Effects)?;
        }
        let registry = CapabilityRegistry::assemble((self.registrations)(clients), &registered())
            .map_err(FactoryError::Assembly)?;
        let mut gated = BTreeSet::new();
        let mut gates = Vec::with_capacity(self.gates.len());
        for gate in self.gates {
            let refused = |reason: &str| FactoryError::Gate {
                capability: gate.capability.to_string(),
                reason: reason.to_string(),
            };
            let root = WorkspacePath::parse(gate.root).map_err(|_| refused(UNROOTED))?;
            if !gated.insert(gate.capability) {
                return Err(refused("the application links a second gate for it"));
            }
            gates.push(LinkedGate { gate, root });
        }
        if let Some(unlinked) = gated
            .into_iter()
            .find(|capability| registry.describe(capability).is_none())
        {
            return Err(FactoryError::Gate {
                capability: unlinked.to_string(),
                reason: "the application links no capability of that id".to_string(),
            });
        }
        Ok(Assembled { registry, gates })
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum FactoryError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Config(#[from] ConfigError),

    #[error("`{reference}` is not an invocation reference: {source}")]
    #[diagnostic(code(fiddle::invocation_ref::malformed))]
    InvocationRef {
        reference: String,
        source: InvocationRefError,
    },

    #[error(
        "this application serves only factory capabilities, and {path} has no [factory] table"
    )]
    #[diagnostic(
        code(fiddle::factory::unselected),
        help("add a [factory] table with mode = \"observed\", or use the `fiddle` binary for its legacy routes")
    )]
    Unselected { path: String },

    #[error(
        "--input is the boundary input of a factory capability, and {path} has no [factory] table"
    )]
    #[diagnostic(
        code(fiddle::factory::input_without_factory),
        help("remove --input, or select factory capabilities with [factory] mode = \"observed\"")
    )]
    InputWithoutFactory { path: String },

    #[error("an observed route names its capability with --capability and its input with --input")]
    #[diagnostic(code(fiddle::factory::unnamed), help("this application {linked}"))]
    Unnamed { linked: String },

    #[error("--input is not one JSON value: {reason}")]
    #[diagnostic(code(fiddle::factory::input_unreadable))]
    InputUnreadable { reason: String },

    #[error("the linked effect descriptors do not install: {0}")]
    #[diagnostic(code(fiddle::factory::effects))]
    Effects(RegistryError),

    #[error("the linked capabilities do not assemble: {0}")]
    #[diagnostic(code(fiddle::factory::assembly))]
    Assembly(AssemblyError),

    #[error("the gate linked for `{capability}` does not assemble: {reason}")]
    #[diagnostic(code(fiddle::factory::gate))]
    Gate { capability: String, reason: String },

    #[error(
        "the capability `{capability}` finishes through a gate, and the document names no \
         [factory.acceptance] base for its acceptance files"
    )]
    #[diagnostic(
        code(fiddle::factory::acceptance_unconfigured),
        help("add [factory.acceptance] with the base commit that holds the approved acceptance files")
    )]
    AcceptanceUnconfigured { capability: String },

    #[error("{0}, and this application {1}")]
    #[diagnostic(code(fiddle::factory::dispatch))]
    Dispatch(DispatchError, String),

    #[error("an identity of the inspected work does not derive: {0}")]
    #[diagnostic(code(fiddle::factory::identity))]
    Identity(#[from] IdentityError),

    #[error("a client the document configures cannot be resolved: {0}")]
    #[diagnostic(
        code(fiddle::factory::client_unresolved),
        help("set the variable the table names, or remove the table; no request was sent and no record was opened")
    )]
    ClientUnresolved(ClientRefusal),

    #[error("this application serves `inspect` and `run`; `config check` belongs to the `fiddle` binary")]
    #[diagnostic(code(fiddle::factory::unserved))]
    Unserved,

    #[error("the confined worker is unavailable: {reason}")]
    #[diagnostic(
        code(fiddle::factory::worker_unavailable),
        help("a confined run checks Docker, the pinned image and each dependency cache before it opens the record; no request was sent")
    )]
    WorkerUnavailable { reason: String },

    #[error("{CONFINED_UNFINISHED}")]
    #[diagnostic(
        code(fiddle::factory::confined_unfinished),
        help("name factory.isolation_profile = \"trusted-host\" to run on this host; no request was sent and no record was opened")
    )]
    ConfinedUnfinished,

    #[error("{RECORD_UNCONFIGURED}")]
    #[diagnostic(
        code(fiddle::factory::record_unconfigured),
        help("add [factory.record] with a repository and a remote, or use `inspect` to report the plan")
    )]
    RecordUnconfigured,

    #[error(
        "the step at `{path}` is produced by an agent, and this application links no gate that \
         accepts the capability's output independently"
    )]
    #[diagnostic(code(fiddle::factory::unsupported_form))]
    UnsupportedForm { path: String },

    #[error("the plan is not ready to run: {}", .reasons.join("; "))]
    #[diagnostic(
        code(fiddle::factory::unready),
        help("`inspect` reports each fact the plan requires and whether an observation binds it")
    )]
    Unready { reasons: Vec<String> },

    #[error("the record store is unavailable: {reason}")]
    #[diagnostic(
        code(fiddle::factory::record_unavailable),
        help("run again when the record repository and its remote answer")
    )]
    RecordUnavailable { reason: String },

    #[error("the record store was refused: {reason}")]
    #[diagnostic(code(fiddle::factory::record_refused))]
    RecordRefused { reason: String },

    #[error("the record store refused this run: {reason}")]
    #[diagnostic(code(fiddle::factory::record_denied))]
    RecordDenied { reason: String },

    #[error("the plan waits for facts its sources cannot read now: {}", .reasons.join("; "))]
    #[diagnostic(
        code(fiddle::factory::facts_unavailable),
        help("run again when each fact source answers; `inspect` reports each source")
    )]
    FactsUnavailable { reasons: Vec<String> },

    #[error("the record update waits for a human decision: {reason}")]
    #[diagnostic(code(fiddle::factory::record_awaiting))]
    RecordAwaiting { reason: String },

    #[error("the stored record cannot be read as this work's record: {reason}")]
    #[diagnostic(code(fiddle::factory::record_corrupt))]
    RecordCorrupt { reason: String },

    #[error(
        "the record moved to {} while this run held {}; run again to observe it",
        .current.as_deref().unwrap_or("(absent)"),
        .held.as_deref().unwrap_or("(absent)")
    )]
    #[diagnostic(code(fiddle::factory::record_moved))]
    RecordMoved {
        held: Option<String>,
        current: Option<String>,
    },

    #[error("independent acceptance rejected the candidate: {reason}")]
    #[diagnostic(code(fiddle::factory::rejected))]
    Rejected { reason: String },

    #[error("the acceptance scratch directory under [report] dir cannot be created: {reason}")]
    #[diagnostic(
        code(fiddle::factory::scratch_unavailable),
        help("make [report] dir writable and run again")
    )]
    ScratchUnavailable { reason: String },

    #[error("the candidate moved before delivery: {reason}")]
    #[diagnostic(
        code(fiddle::factory::candidate_displaced),
        help("run again to observe the record; nothing was claimed or sent")
    )]
    CandidateDisplaced { reason: String },

    #[error("another worker holds this generation: {reason}")]
    #[diagnostic(
        code(fiddle::factory::admission_held),
        help("run again after the admission lease expires; the record keeps each accepted output")
    )]
    AdmissionHeld { reason: String },

    #[error("the effect tail did not complete: {reason}")]
    #[diagnostic(
        code(fiddle::factory::tail_incomplete),
        help("run again when the destination answers; the record keeps each accepted output")
    )]
    TailIncomplete { reason: String },

    #[error("the effect tail waits for a human decision: {reason}")]
    #[diagnostic(code(fiddle::factory::tail_awaiting))]
    TailAwaiting { reason: String },

    #[error("the join waits for lanes that are still open: {reason}")]
    #[diagnostic(
        code(fiddle::factory::join_waiting),
        help("run again; the record keeps every settled lane, and only open lanes run")
    )]
    JoinWaiting { reason: String },

    #[error("the observed run failed: {reason}")]
    #[diagnostic(code(fiddle::factory::failed))]
    Failed { reason: String },

    #[error("the gate linked for `{capability}` cannot meter its paid requests: {reason}")]
    #[diagnostic(
        code(fiddle::factory::metering_refused),
        help("name [factory.provider] for the protocol the gate speaks and a verification reserve in [factory.budget]; no request was sent")
    )]
    MeteringRefused { capability: String, reason: String },

    #[error("the selected agent profile cannot run here: {reason}")]
    #[diagnostic(
        code(fiddle::factory::profile_refused),
        help("name a profile the linked gate approves in [factory] agent_profile; no request was sent")
    )]
    ProfileRefused { reason: String },

    #[error("the budget amendment was refused: {reason}")]
    #[diagnostic(code(fiddle::factory::amendment_refused))]
    AmendmentRefused { reason: String },

    #[error("the generation budget is exhausted: {reason}")]
    #[diagnostic(
        code(fiddle::factory::budget_exhausted),
        help("an operator raises the limits with `budget raise`; no further request was sent")
    )]
    BudgetExhausted { reason: String },

    #[error(
        "`budget` amends the account of an observed factory generation, and {path} has no \
         [factory] table"
    )]
    #[diagnostic(
        code(fiddle::factory::budget_unserved),
        help("add a [factory] table with mode = \"observed\" to select factory capabilities")
    )]
    BudgetUnserved { path: String },
}

impl FactoryError {
    pub fn exit(&self) -> Exit<'static> {
        match self {
            FactoryError::Config(_)
            | FactoryError::InvocationRef { .. }
            | FactoryError::Unselected { .. }
            | FactoryError::InputWithoutFactory { .. }
            | FactoryError::Unnamed { .. }
            | FactoryError::InputUnreadable { .. }
            | FactoryError::Effects(_)
            | FactoryError::Assembly(_)
            | FactoryError::Gate { .. }
            | FactoryError::AcceptanceUnconfigured { .. }
            | FactoryError::Dispatch(..)
            | FactoryError::Identity(_)
            | FactoryError::ClientUnresolved(_)
            | FactoryError::WorkerUnavailable { .. }
            | FactoryError::ConfinedUnfinished
            | FactoryError::Unserved
            | FactoryError::RecordUnconfigured
            | FactoryError::UnsupportedForm { .. }
            | FactoryError::Unready { .. }
            | FactoryError::MeteringRefused { .. }
            | FactoryError::ProfileRefused { .. }
            | FactoryError::AmendmentRefused { .. }
            | FactoryError::BudgetUnserved { .. }
            | FactoryError::RecordRefused { .. } => Exit::InvalidInput,
            FactoryError::RecordUnavailable { .. }
            | FactoryError::RecordMoved { .. }
            | FactoryError::FactsUnavailable { .. }
            | FactoryError::TailIncomplete { .. }
            | FactoryError::AdmissionHeld { .. }
            | FactoryError::CandidateDisplaced { .. }
            | FactoryError::ScratchUnavailable { .. } => Exit::Retryable,
            FactoryError::Rejected { .. } => Exit::Rejected,
            FactoryError::RecordAwaiting { .. }
            | FactoryError::TailAwaiting { .. }
            | FactoryError::JoinWaiting { .. }
            | FactoryError::BudgetExhausted { .. } => Exit::Waiting,
            FactoryError::RecordDenied { .. }
            | FactoryError::RecordCorrupt { .. }
            | FactoryError::Failed { .. } => Exit::Failed,
        }
    }
}

pub enum Observed {
    Bound(FactBinding),
    Unavailable(String),
    Unlinked(String),
}

pub struct Fact {
    pub fact: String,
    pub required_by: Vec<String>,
    pub observed: Observed,
}

pub struct Requirement<'a> {
    pub required_by: &'a str,
    pub requirements: &'a ContractRequirements,
}

pub struct OutputView {
    pub binding: OutputBinding,
    pub invalid: Option<String>,
}

pub enum RecordView {
    Unconfigured,
    Absent {
        record_ref: String,
    },
    Present {
        record_ref: String,
        revision: String,
        outputs: Vec<OutputView>,
        slots: Vec<SlotEntry>,
        budget: Option<Box<BudgetView>>,
    },
    Unavailable {
        reason: String,
    },
    Refused {
        reason: String,
    },
    Corrupt {
        reason: String,
    },
}

pub struct Inspection<'a> {
    pub reference: &'a InvocationRef,
    pub capability: &'a CapabilityDescriptor,
    pub capability_contract: &'a DefinitionDigest,
    pub work: WorkKey,
    pub request: RequestKey,
    pub generation: GenerationId,
    pub nodes: &'a [NodeDescriptor],
    pub structure: Result<Validated, PreflightError>,
    pub facts: Vec<Fact>,
    pub reasons: Vec<String>,
    pub factory: &'a Factory,
    pub record: RecordView,
    pub execution: Option<String>,
    pub producer: Option<ProducerView>,
}

impl Inspection<'_> {
    pub fn requirements(&self) -> Vec<Requirement<'_>> {
        requirements_of(self.capability, self.nodes)
    }
}

pub struct RunReport {
    pub reference: String,
    pub capability: &'static str,
    pub work: WorkKey,
    pub request: RequestKey,
    pub generation: GenerationId,
    pub record_ref: String,
    pub revision: String,
    pub executed: Vec<NodeId>,
    pub reused: Vec<NodeId>,
    pub outputs: Vec<OutputBinding>,
    pub evaluation: Option<Stage>,
    pub effects: Vec<Stage>,
    pub suspended: Option<Suspension>,
    pub terminal: Option<TerminalKind>,
    pub exhausted: Option<String>,
    pub budget: Option<BudgetView>,
    pub producer: Option<ProducerView>,
    pub isolation: IsolationProfile,
    pub context: ContextView,
    pub scheduling: SchedulingView,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextView {
    pub settings: ContextSettings,
    pub measured: Option<ContextMeasure>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchedulingView {
    pub pools: Pools,
    pub fan_outs: Vec<FanOutView>,
}

pub const BUDGET_EXHAUSTED: &str = "budget_exhausted";

pub const AGENT_REJECTED: &str = "the agent step rejected the request";

impl RunReport {
    pub fn outcome(&self) -> RunOutcome {
        if self.exhausted.is_some() {
            return RunOutcome::Suspended {
                reason: Published::of(BUDGET_EXHAUSTED),
            };
        }
        if self.terminal == Some(TerminalKind::Rejected) {
            return RunOutcome::Rejected {
                findings: vec![Published::of(AGENT_REJECTED)],
            };
        }
        match &self.suspended {
            None => RunOutcome::Completed,
            Some(suspension) => RunOutcome::Suspended {
                reason: Published::of(suspension.reason),
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProducerView {
    pub id: String,
    pub revision: String,
    pub feedback: &'static str,
}

impl ProducerView {
    fn of(selected: &Selected) -> ProducerView {
        ProducerView {
            id: selected.id().to_string(),
            revision: selected.revision().to_string(),
            feedback: selected.feedback().as_str(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BudgetView {
    pub opened: BudgetLimits,
    pub limits: BudgetLimits,
    pub verification: Spent,
    pub amendments: Vec<Amendment>,
    pub actual: Spent,
    pub reserved: Spent,
    pub unknown: Spent,
}

pub fn budget_view(record: &WorkRecord, generation: GenerationId) -> Option<BudgetView> {
    let account = record
        .accounts
        .iter()
        .find(|account| account.generation == generation)?;
    let mut actual = Spent::default();
    let mut reserved = Spent::default();
    let mut unknown = Spent::default();
    for entry in record
        .reservations
        .iter()
        .filter(|entry| entry.generation == generation)
    {
        let (total, spent) = match &entry.settlement {
            None => (&mut reserved, entry.allowance.spent()),
            Some(settled) if settled.basis == Basis::Measured => (&mut actual, settled.charged),
            Some(settled) => (&mut unknown, settled.charged),
        };
        *total = Spent {
            calls: total.calls.saturating_add(spent.calls),
            processed_tokens: total
                .processed_tokens
                .saturating_add(spent.processed_tokens),
            cost_micros: total.cost_micros.saturating_add(spent.cost_micros),
        };
    }
    Some(BudgetView {
        opened: account.limits,
        limits: *account.effective(),
        verification: account.verification,
        amendments: account.amendments.clone(),
        actual,
        reserved,
        unknown,
    })
}

pub struct RaiseReport {
    pub reference: String,
    pub capability: &'static str,
    pub work: WorkKey,
    pub request: RequestKey,
    pub generation: GenerationId,
    pub record_ref: String,
    pub revision: String,
    pub budget: Option<BudgetView>,
}

pub struct Raise<'a> {
    pub operator: &'a str,
    pub reason: &'a str,
    pub max_calls: Option<u64>,
    pub max_processed_tokens: Option<u64>,
    pub max_cost_micros: Option<u64>,
    pub deadline: Option<HumanDuration>,
}

fn requirements_of<'a>(
    capability: &'a CapabilityDescriptor,
    nodes: &'a [NodeDescriptor],
) -> Vec<Requirement<'a>> {
    std::iter::once(Requirement {
        required_by: CAPABILITY,
        requirements: &capability.requirements,
    })
    .chain(nodes.iter().map(|node| Requirement {
        required_by: node.path.as_str(),
        requirements: &node.requirements,
    }))
    .collect()
}

pub fn minimum(requirement: HumanDecisionRequirement) -> &'static str {
    match requirement {
        HumanDecisionRequirement::Automatic => "automatic",
        HumanDecisionRequirement::Human => "human",
    }
}

struct Composed<'r> {
    entry: &'r Registered,
    plan: Plan<serde_json::Value>,
    input: serde_json::Value,
    work: WorkKey,
    request: RequestKey,
    generation: GenerationId,
}

fn composed<'r>(
    registry: &'r CapabilityRegistry,
    config: &Config,
    reference: &InvocationRef,
    capability: Option<&str>,
    input: Option<&str>,
) -> Result<Composed<'r>, FactoryError> {
    let linked = linked(registry);
    let (Some(id), Some(input)) = (capability, input) else {
        return Err(FactoryError::Unnamed { linked });
    };
    let input: serde_json::Value =
        serde_json::from_str(input).map_err(|error| FactoryError::InputUnreadable {
            reason: error.to_string(),
        })?;
    let dispatched = |error: DispatchError| FactoryError::Dispatch(error, linked.clone());
    let entry = registry
        .describe(id)
        .ok_or_else(|| dispatched(DispatchError::Unknown { id: id.to_string() }))?;
    let plan = registry.compose(id, input.clone()).map_err(dispatched)?;
    let work = WorkKey::derive(&config.project.name, reference)?;
    let request = RequestKey::derive(&work, &input.to_string(), &[], &[])?;
    let generation = GenerationId::of(&request);
    Ok(Composed {
        entry,
        plan,
        input,
        work,
        request,
        generation,
    })
}

fn bound(facts: &[Fact]) -> BTreeSet<String> {
    facts
        .iter()
        .filter(|fact| matches!(fact.observed, Observed::Bound(_)))
        .map(|fact| fact.fact.clone())
        .collect()
}

fn unready(composed: &Composed<'_>, bound: &BTreeSet<String>) -> Vec<String> {
    let descriptor = composed.entry.descriptor();
    let id = descriptor.id.0;
    composed
        .plan
        .preflight(bound)
        .err()
        .map(|refusal| refusal.to_string())
        .into_iter()
        .chain(
            descriptor
                .requirements
                .facts
                .iter()
                .filter(|fact| !bound.contains(*fact))
                .map(|fact| {
                    format!(
                        "the capability `{id}` requires the fact `{fact}`, and no observation \
                         binds it"
                    )
                }),
        )
        .collect()
}

fn unexecutable(
    factory: &Factory,
    capability: &str,
    gate: Option<&LinkedGate>,
    nodes: &[NodeDescriptor],
) -> Option<String> {
    if factory.record.is_none() {
        return Some(RECORD_UNCONFIGURED.to_string());
    }
    if factory.confined.is_some() {
        return Some(CONFINED_UNFINISHED.to_string());
    }
    if let Err(refused) = approved_base(factory, capability, gate) {
        return Some(refused.to_string());
    }
    match gate {
        Some(_) => None,
        None => nodes
            .iter()
            .find(|node| node.producer.is_some())
            .map(|node| {
                FactoryError::UnsupportedForm {
                    path: node.path.as_str().to_string(),
                }
                .to_string()
            }),
    }
}

async fn confined_preflight(
    confined: &ConfinedDeclaration,
    gate: Option<&LinkedGate>,
) -> Result<(), FactoryError> {
    let commands = gate
        .map(|linked| (linked.gate.validator)().checks)
        .unwrap_or_default()
        .into_iter()
        .map(|check| ImageCommand {
            program: check.program,
            args: check.args,
        })
        .collect();
    let declaration = Declaration::Confined(ConfinedDeclaration {
        commands,
        ..confined.clone()
    });
    let docker = DockerCli::locate(
        &std::env::var_os("PATH").unwrap_or_default(),
        WORKER_PREFLIGHT_TIMEOUT,
        CancellationToken::new(),
    );
    worker::preflight(
        &declaration,
        docker.as_ref().map(|docker| docker as &dyn WorkerPort),
        &|name| std::env::var(name).ok(),
    )
    .await
    .map_err(|refused| FactoryError::WorkerUnavailable {
        reason: refused.to_string(),
    })?;
    Err(FactoryError::ConfinedUnfinished)
}

fn approved_base(
    factory: &Factory,
    capability: &str,
    gate: Option<&LinkedGate>,
) -> Result<Option<ObjectId>, FactoryError> {
    match (gate, &factory.acceptance) {
        (None, _) => Ok(None),
        (Some(_), Some(acceptance)) => Ok(Some(acceptance.base.clone())),
        (Some(_), None) => Err(FactoryError::AcceptanceUnconfigured {
            capability: capability.to_string(),
        }),
    }
}

fn gated(
    config: &Config,
    factory: &Factory,
    clients: &Arc<Clients>,
    linked: &LinkedGate,
    base: ObjectId,
    context: EffectContext,
    cancel: &CancellationToken,
) -> Result<Gated, FactoryError> {
    let gate = linked.gate;
    let scratch = config.report.dir.join(ACCEPTANCE_SCRATCH);
    std::fs::create_dir_all(&scratch).map_err(|error| FactoryError::ScratchUnavailable {
        reason: error.kind().to_string(),
    })?;
    let validator = (gate.validator)();
    let profile = selected_profile(&factory.agent_profile, &validator, Some(gate))?;
    let metering = metered(factory, gate, (gate.transport)(clients), &profile)?;
    Ok(Gated {
        oracle: Oracle {
            base,
            root: linked.root.clone(),
        },
        validator,
        profile,
        host: TrustedHost::new(&scratch, ACCEPTANCE_TIMEOUT, cancel.clone()),
        reviewer: (gate.reviewer)(clients),
        steps: (gate.tail)(),
        context,
        owner: format!("process-{}-{}", std::process::id(), WallClock.now_ms()),
        term_ms: u64::try_from(factory.lease.as_duration().as_millis()).unwrap_or(u64::MAX),
        metering,
        developer: gate.developer.map(|developer| developer(clients)),
    })
}

fn metered(
    factory: &Factory,
    gate: &Gate,
    transport: Option<Protocol>,
    profile: &Selected,
) -> Result<Option<Metering>, FactoryError> {
    let Some(transport) = transport else {
        return Ok(None);
    };
    let refused = |reason: String| FactoryError::MeteringRefused {
        capability: gate.capability.to_string(),
        reason,
    };
    let provider = factory.provider.ok_or_else(|| {
        refused(format!(
            "the gate sends paid requests over the {} protocol, and the document names no \
             [factory.provider]",
            transport.name()
        ))
    })?;
    if factory.budget.verification_tokens.is_none() {
        return Err(refused(
            "the document names no factory.budget.verification_tokens, so no verification \
             reserve of tokens is withheld before implementation"
                .to_string(),
        ));
    }
    let metering = match &factory.pricing {
        Some(pricing) => Metering::Priced(pricing.clone()),
        None => Metering::Tokens(provider.contract),
    };
    preflight(
        &TransportProfile::supported(provider.protocol),
        transport,
        TerminalAttempt {
            output: OutputProtocol::Prompted,
            tool_choice: ToolChoiceMode::Auto,
            tools: profile.profile().tools.clone(),
            cancellable: true,
        },
        Some(&metering),
    )
    .map_err(|refusal| refused(refusal.to_string()))?;
    Ok(Some(metering))
}

pub struct Approved {
    pub approval: Approval,
    pub profiles: Vec<AgentProfile>,
}

fn selected_profile(
    selection: &AgentSelection,
    validator: &Validator,
    gate: Option<&Gate>,
) -> Result<Selected, FactoryError> {
    let failed = |reason: String| FactoryError::Failed { reason };
    let acceptance = validator
        .digest()
        .map_err(|error| failed(error.to_string()))?;
    let Approved { approval, profiles } = gate.and_then(|gate| gate.profiles).map_or_else(
        || Approved {
            approval: Approval {
                tools: vec![],
                sensors: vec![],
                acceptance,
                repairs: 0,
            },
            profiles: vec![],
        },
        |approved| approved(acceptance),
    );
    let refused = |refusal: ProfileRefusal| FactoryError::ProfileRefused {
        reason: refusal.to_string(),
    };
    let registered = Profiles::register(&approval, AgentProfile::current(acceptance), profiles)
        .map_err(refused)?;
    let selected = registered
        .select(&AgentProfileId(selection.as_str().to_string()))
        .map_err(refused)?;
    let developed = gate.is_some_and(|gate| gate.developer.is_some());
    if selected.feedback() != DevelopmentFeedback::FinalGate && !developed {
        return Err(FactoryError::ProfileRefused {
            reason: format!(
                "it selects {} feedback, and the gate links no developer to run it",
                selected.feedback()
            ),
        });
    }
    Ok(selected)
}

pub async fn inspect(
    application: &Application,
    config: &Config,
    path: &Path,
    reference: &InvocationRef,
    capability: Option<&str>,
    input: Option<&str>,
    json: bool,
) -> Result<String, FactoryError> {
    let factory = selected(config, path)?;
    let clients = Arc::new(Clients::configured(config));
    let assembled = application.assemble(&clients)?;
    let registry = &assembled.registry;
    let composed = composed(registry, config, reference, capability, input)?;
    let nodes = composed.plan.nodes();
    let facts = observed(
        application.facts,
        &config.stub.root,
        &requirements_of(composed.entry.descriptor(), nodes),
    )?;
    let reasons = unready(&composed, &bound(&facts));
    let record = match &factory.record {
        None => RecordView::Unconfigured,
        Some(store) => {
            recorded(
                store,
                &factory.record_prefix,
                composed.work.clone(),
                composed.generation,
            )
            .await
        }
    };
    let gate = assembled.gate(composed.entry.descriptor().id.0);
    let selected = gate
        .map(|linked| {
            selected_profile(
                &factory.agent_profile,
                &(linked.gate.validator)(),
                Some(linked.gate),
            )
        })
        .transpose();
    let (producer, refused) = match selected {
        Ok(selected) => (
            selected.as_ref().map(ProducerView::of),
            selected
                .as_ref()
                .zip(gate)
                .and_then(|(selected, linked)| {
                    metered(
                        factory,
                        linked.gate,
                        (linked.gate.transport)(&clients),
                        selected,
                    )
                    .err()
                })
                .map(|refusal| refusal.to_string()),
        ),
        Err(refusal) => (None, Some(refusal.to_string())),
    };
    let inspection = Inspection {
        reference,
        capability: composed.entry.descriptor(),
        capability_contract: composed.entry.contract(),
        work: composed.work.clone(),
        request: composed.request,
        generation: composed.generation,
        nodes,
        structure: validate::structure(composed.plan.input_schema(), nodes),
        facts,
        reasons,
        factory,
        record,
        execution: unexecutable(factory, composed.entry.descriptor().id.0, gate, nodes).or(refused),
        producer,
    };
    Ok(match json {
        true => render::factory_inspect_json(&inspection),
        false => render::factory_inspect_human(&inspection),
    })
}

async fn recorded(
    store: &RecordSettings,
    namespace: &str,
    work: WorkKey,
    generation: GenerationId,
) -> RecordView {
    let cancel = CancellationToken::new();
    let failed = |error: StoreError| match fault(&error) {
        Fault::Unavailable => RecordView::Unavailable {
            reason: store.unreachable(&error),
        },
        Fault::Refused | Fault::Rejected => RecordView::Refused {
            reason: store.redacted(&error.to_string()),
        },
        Fault::Corrupt => RecordView::Corrupt {
            reason: store.redacted(&error.to_string()),
        },
    };
    let authority = match store.authority(namespace, work, &cancel).await {
        Ok(authority) => authority,
        Err(error) => return failed(error),
    };
    let record_ref = authority.record_ref();
    match authority.peek(&cancel).await {
        Ok(None) => RecordView::Absent { record_ref },
        Ok(Some(peeked)) => RecordView::Present {
            record_ref,
            budget: budget_view(peeked.head.record(), generation).map(Box::new),
            slots: peeked
                .head
                .record()
                .slots
                .iter()
                .filter(|entry| entry.key.generation == generation)
                .cloned()
                .collect(),
            revision: peeked.head.revision().to_string(),
            outputs: peeked
                .outputs
                .into_iter()
                .map(|checked| OutputView {
                    binding: checked.binding,
                    invalid: checked.invalid.map(|reason| store.redacted(&reason)),
                })
                .collect(),
        },
        Err(error) => failed(error),
    }
}

pub async fn run(
    application: &Application,
    config: &Config,
    path: &Path,
    reference: &InvocationRef,
    capability: Option<&str>,
    input: Option<&str>,
) -> Result<RunReport, FactoryError> {
    let factory = selected(config, path)?;
    let store = factory
        .record
        .as_ref()
        .ok_or(FactoryError::RecordUnconfigured)?;
    let clients = Arc::new(Clients::configured(config));
    let assembled = application.assemble(&clients)?;
    let registry = &assembled.registry;
    let composed = composed(registry, config, reference, capability, input)?;
    if let Some(refusal) = clients.unresolved() {
        return Err(FactoryError::ClientUnresolved(refusal));
    }
    let descriptor = composed.entry.descriptor();
    let facts = observed(
        application.facts,
        &config.stub.root,
        &requirements_of(descriptor, composed.plan.nodes()),
    )?;
    let reasons = unready(&composed, &bound(&facts));
    if !reasons.is_empty() {
        let structural = validate::structure(composed.plan.input_schema(), composed.plan.nodes());
        return Err(match structural.is_ok() && transient(&facts) {
            true => FactoryError::FactsUnavailable { reasons },
            false => FactoryError::Unready { reasons },
        });
    }
    let gate = assembled.gate(descriptor.id.0);
    let base = approved_base(factory, descriptor.id.0, gate)?;
    if let Some(confined) = &factory.confined {
        confined_preflight(confined, gate).await?;
    }
    let Composed {
        entry: _,
        plan,
        input,
        work,
        request,
        generation,
    } = composed;
    let bindings: Vec<FactBinding> = facts
        .iter()
        .filter_map(|fact| match &fact.observed {
            Observed::Bound(binding) => Some(binding.clone()),
            Observed::Unavailable(_) | Observed::Unlinked(_) => None,
        })
        .collect();

    let cancel = CancellationToken::new();
    let context = match gate {
        Some(_) => Some(
            clients
                .effects(config.stub.root.clone(), &cancel)
                .map_err(FactoryError::ClientUnresolved)?,
        ),
        None => None,
    };
    let authority = store
        .authority(&factory.record_prefix, work.clone(), &cancel)
        .await
        .map_err(|error| store.store_refusal(error))?;
    let gated = match (gate, base, context) {
        (Some(gate), Some(base), Some(context)) => Some(gated(
            config, factory, &clients, gate, base, context, &cancel,
        )?),
        _ => None,
    };
    let steps = gated
        .as_ref()
        .map_or(&[][..], |gated| gated.steps.as_slice());
    let policy = run_policy(config, store, steps);
    let invocation = reference.as_str();
    let scope = RecordScope {
        capability: descriptor.id,
        project: &config.project.name,
        invocation_ref: &invocation,
        deployment: &policy,
        cancel: &cancel,
    };
    let metered = gated.as_ref().is_some_and(|gated| gated.metering.is_some());
    let opened = match metered {
        true => authority
            .read(&cancel)
            .await
            .map_err(|error| store.store_refusal(error))?
            .and_then(|head| {
                let room = implementation_room(head.record(), generation).ok()??;
                head.record()
                    .accounts
                    .iter()
                    .find(|account| account.generation == generation)
                    .map(|account| Opened {
                        limits: account.limits,
                        verification: account.verification,
                        room,
                    })
            }),
        false => None,
    };
    let ran = runner::run(
        &authority,
        &scope,
        &store.repository,
        Work {
            descriptor,
            plan,
            input: &input,
            request,
            facts: &bindings,
            acceptance: gated.as_ref().map(Gated::acceptance),
            tail: gated.as_ref().and_then(Gated::tail),
            budget: gated
                .as_ref()
                .and_then(|gated| gated.budget(factory, opened)),
            context: Some(factory.context.settings()),
            resources: factory.resources.pools(),
        },
    )
    .await;
    let (ran, exhausted) = match ran {
        Ok(ran) => (Some(ran), None),
        Err(error) if error.exhausts_the_budget() => {
            (None, Some(store.redacted(&error.to_string())))
        }
        Err(error) => return Err(store.run_refusal(error)),
    };
    let (revision, budget) = match metered {
        true => {
            let head = authority
                .read(&cancel)
                .await
                .map_err(|error| store.store_refusal(error))?;
            (
                head.as_ref().map(|head| head.revision().to_string()),
                head.as_ref()
                    .and_then(|head| budget_view(head.record(), generation)),
            )
        }
        false => (None, None),
    };
    let producer = gated.as_ref().map(|gated| ProducerView::of(&gated.profile));
    let record_ref = authority.record_ref();
    let reference = invocation.clone();
    let capability = descriptor.id.0;
    let isolation = factory.isolation_profile;
    let settings = factory.context.settings();
    let pools = factory.resources.pools();
    Ok(match ran {
        Some(ran) => RunReport {
            reference,
            capability,
            work,
            request,
            generation,
            record_ref,
            revision: ran.revision,
            executed: ran.executed,
            reused: ran.reused,
            outputs: ran.outputs,
            evaluation: ran.evaluation,
            effects: ran.effects,
            suspended: ran.suspended,
            terminal: ran.terminal,
            exhausted: None,
            budget,
            producer,
            isolation,
            context: ContextView {
                settings,
                measured: ran.context,
            },
            scheduling: SchedulingView {
                pools,
                fan_outs: ran.fan_outs,
            },
        },
        None => RunReport {
            reference,
            capability,
            work,
            request,
            generation,
            record_ref,
            revision: revision.ok_or_else(|| FactoryError::BudgetExhausted {
                reason: exhausted.clone().unwrap_or_default(),
            })?,
            executed: vec![],
            reused: vec![],
            outputs: vec![],
            evaluation: None,
            effects: vec![],
            suspended: None,
            terminal: None,
            exhausted,
            budget,
            producer,
            isolation,
            context: ContextView {
                settings,
                measured: None,
            },
            scheduling: SchedulingView {
                pools,
                fan_outs: vec![],
            },
        },
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn raise(
    application: &Application,
    config: &Config,
    path: &Path,
    reference: &InvocationRef,
    capability: Option<&str>,
    input: Option<&str>,
    raise: &Raise<'_>,
) -> Result<RaiseReport, FactoryError> {
    let factory = selected(config, path)?;
    let store = factory
        .record
        .as_ref()
        .ok_or(FactoryError::RecordUnconfigured)?;
    let clients = Arc::new(Clients::configured(config));
    let assembled = application.assemble(&clients)?;
    let composed = composed(&assembled.registry, config, reference, capability, input)?;
    let descriptor = composed.entry.descriptor();
    let refused = |reason: &str| FactoryError::AmendmentRefused {
        reason: reason.to_string(),
    };
    let cancel = CancellationToken::new();
    let authority = store
        .authority(&factory.record_prefix, composed.work.clone(), &cancel)
        .await
        .map_err(|error| store.store_refusal(error))?;
    let head = authority
        .read(&cancel)
        .await
        .map_err(|error| store.store_refusal(error))?
        .ok_or_else(|| refused("the remote holds no record of this work"))?;
    let effective = *head
        .record()
        .accounts
        .iter()
        .find(|account| account.generation == composed.generation)
        .ok_or_else(|| refused("the record holds no budget account for this generation"))?
        .effective();
    let limits = BudgetLimits {
        max_calls: raise.max_calls.unwrap_or(effective.max_calls),
        max_processed_tokens: raise
            .max_processed_tokens
            .unwrap_or(effective.max_processed_tokens),
        max_cost_micros: raise.max_cost_micros.or(effective.max_cost_micros),
        expires_at_unix_ms: raise
            .deadline
            .map_or(effective.expires_at_unix_ms, |deadline| {
                WallClock.now_ms().saturating_add(
                    u64::try_from(deadline.as_duration().as_millis()).unwrap_or(u64::MAX),
                )
            }),
    };
    let policy = RunPolicy {
        record: strictest(
            config,
            Some(store.policy),
            &EffectName::shipped(RECORD_UPDATED),
        ),
        tail: vec![],
    };
    let invocation = reference.as_str();
    let scope = RecordScope {
        capability: descriptor.id,
        project: &config.project.name,
        invocation_ref: &invocation,
        deployment: &policy,
        cancel: &cancel,
    };
    let amendment = Amendment {
        operator: raise.operator.to_string(),
        reason: raise.reason.to_string(),
        limits,
    };
    let head = match amend(&authority, &scope, &head, composed.generation, amendment).await {
        Ok(Proceeded::Ran(head)) => head,
        Ok(Proceeded::Conflict { current }) => {
            return Err(FactoryError::RecordMoved {
                held: Some(head.revision().to_string()),
                current,
            })
        }
        Err(ReservationError::Update(update)) => return Err(store.update_refusal(update)),
        Err(error) => return Err(refused(&store.redacted(&error.to_string()))),
    };
    Ok(RaiseReport {
        reference: invocation.clone(),
        capability: descriptor.id.0,
        work: composed.work,
        request: composed.request,
        generation: composed.generation,
        record_ref: authority.record_ref(),
        revision: head.revision().to_string(),
        budget: budget_view(head.record(), composed.generation),
    })
}

fn transient(facts: &[Fact]) -> bool {
    facts.iter().all(|fact| match fact.observed {
        Observed::Bound(_) | Observed::Unavailable(_) => true,
        Observed::Unlinked(_) => false,
    })
}

fn linked(registry: &CapabilityRegistry) -> String {
    let ids: Vec<&str> = registry
        .capabilities()
        .map(|entry| entry.descriptor().id.0)
        .collect();
    match ids.is_empty() {
        true => "links no factory capability".to_string(),
        false => format!("links {}", ids.join(", ")),
    }
}

fn observed(
    sources: &[FactSource],
    stub_root: &Path,
    requirements: &[Requirement<'_>],
) -> Result<Vec<Fact>, IdentityError> {
    let mut required: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for requirement in requirements {
        for fact in &requirement.requirements.facts {
            required
                .entry(fact.as_str())
                .or_default()
                .push(requirement.required_by.to_string());
        }
    }
    required
        .into_iter()
        .map(|(fact, required_by)| {
            let observed = match sources.iter().find(|source| source.fact == fact) {
                None => {
                    Observed::Unlinked("no source this application links observes it".to_string())
                }
                Some(source) => read(source, stub_root)?,
            };
            Ok(Fact {
                fact: fact.to_string(),
                required_by,
                observed,
            })
        })
        .collect()
}

fn read(source: &FactSource, stub_root: &Path) -> Result<Observed, IdentityError> {
    match std::fs::read(stub_root.join(source.path)) {
        Ok(content) => {
            let revision = Digest::of_fields(STUB_REVISION, &[&content]).to_string();
            Ok(Observed::Bound(FactBinding::observe(
                source.fact,
                &revision,
                &content,
            )?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Observed::Unavailable(
            format!("nothing is stored at {} under the [stub] root", source.path),
        )),
        Err(error) => Ok(Observed::Unavailable(format!(
            "{} under the [stub] root could not be read: {error}",
            source.path
        ))),
    }
}

fn selected<'a>(config: &'a Config, path: &Path) -> Result<&'a Factory, FactoryError> {
    config
        .factory
        .as_ref()
        .ok_or_else(|| FactoryError::Unselected {
            path: path.display().to_string(),
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route {
    Factory,
    Legacy,
    Unparsed,
}

pub fn route(path: &Path) -> Route {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Route::Legacy;
    };
    match text.parse::<toml::Table>() {
        Ok(document) if document.contains_key(FACTORY_TABLE) => Route::Factory,
        Ok(_) => Route::Legacy,
        Err(_) => Route::Unparsed,
    }
}

fn reference(argument: &str) -> Result<InvocationRef, FactoryError> {
    argument
        .parse()
        .map_err(|source| FactoryError::InvocationRef {
            reference: argument.to_string(),
            source,
        })
}

pub fn main(application: &Application) -> ExitCode {
    let cli = cli::Cli::parse();
    let served = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| FactoryError::Failed {
            reason: format!("the runtime does not start: {error}"),
        })
        .and_then(|runtime| runtime.block_on(serve(&cli, application)));
    match served {
        Ok((answer, outcome)) => {
            println!("{answer}");
            ExitCode::from(crate::exit::code(Exit::Ran(&outcome)))
        }
        Err(error) => {
            eprintln!("{}", render::diagnostic(&error));
            ExitCode::from(crate::exit::code(error.exit()))
        }
    }
}

pub async fn budget(
    application: &Application,
    path: &Path,
    action: &cli::BudgetCommand,
) -> Result<String, FactoryError> {
    let cli::BudgetCommand::Raise {
        invocation_ref,
        capability,
        input,
        operator,
        reason,
        max_calls,
        max_processed_tokens,
        max_cost_micros,
        deadline,
        json,
    } = action;
    let reference = reference(invocation_ref)?;
    let config = config::load(path)?;
    let deadline = deadline
        .as_deref()
        .map(str::parse::<HumanDuration>)
        .transpose()
        .map_err(|reason| FactoryError::AmendmentRefused { reason })?;
    let report = raise(
        application,
        &config,
        path,
        &reference,
        capability.as_deref(),
        input.as_deref(),
        &Raise {
            operator,
            reason,
            max_calls: *max_calls,
            max_processed_tokens: *max_processed_tokens,
            max_cost_micros: *max_cost_micros,
            deadline,
        },
    )
    .await?;
    Ok(match json {
        true => render::factory_raise_json(&report),
        false => render::factory_raise_human(&report),
    })
}

async fn serve(
    cli: &cli::Cli,
    application: &Application,
) -> Result<(String, RunOutcome), FactoryError> {
    match &cli.command {
        cli::Command::Inspect {
            invocation_ref,
            capability,
            input,
            json,
        } => {
            let reference = reference(invocation_ref)?;
            let config = config::load(&cli.config)?;
            inspect(
                application,
                &config,
                &cli.config,
                &reference,
                capability.as_deref(),
                input.as_deref(),
                *json,
            )
            .await
            .map(|answer| (answer, RunOutcome::Completed))
        }
        cli::Command::Run {
            invocation_ref,
            capability,
            input,
            json,
            ..
        } => {
            let reference = reference(invocation_ref)?;
            let config = config::load(&cli.config)?;
            let report = run(
                application,
                &config,
                &cli.config,
                &reference,
                capability.as_deref(),
                input.as_deref(),
            )
            .await?;
            let answer = match json {
                true => render::factory_run_json(&report),
                false => render::factory_run_human(&report),
            };
            Ok((answer, report.outcome()))
        }
        cli::Command::Budget { action } => budget(application, &cli.config, action)
            .await
            .map(|answer| (answer, RunOutcome::Completed)),
        cli::Command::Config { .. } => Err(FactoryError::Unserved),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fiddle_runtime::effect::EffectError;

    const DOCUMENT: &str = "[factory]\n\
        mode = \"observed\"\n\
        record_prefix = \"fiddle/meta\"\n\
        lease = \"5m\"\n\
        isolation_profile = \"trusted-host\"\n\
        agent_profile = \"current\"\n\
        [factory.budget]\n\
        max_calls = 64\n\
        max_processed_tokens = 2000000\n\
        deadline = \"2h\"\n\
        verification_calls = 8\n\
        [factory.resources]\n\
        model_requests = 3\n\
        commands = 2\n\
        provider_requests = 3\n\
        [factory.context]\n\
        max_prompt_tokens = 32000\n\
        max_result_bytes = 16384\n\
        max_repeated_queries = 3\n";

    #[derive(Debug, Deserialize)]
    struct Selected {
        factory: Factory,
    }

    fn parsed(text: &str) -> Result<Factory, String> {
        toml::from_str::<Selected>(text)
            .map(|selected| selected.factory)
            .map_err(|error| error.message().to_string())
    }

    fn routed(text: Option<&str>) -> Route {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        if let Some(text) = text {
            std::fs::write(&path, text).unwrap();
        }
        route(&path)
    }

    #[test]
    fn each_blocking_cause_maps_to_its_own_error_and_exit() {
        let store = RecordSettings {
            repository: PathBuf::from("record"),
            remote: "/srv/record.git".to_string(),
            policy: DeploymentRule::Allow,
        };
        let mapped = |cause| {
            let error = store.run_refusal(RunError::Blocked {
                cause,
                reasons: vec!["a reason".to_string()],
            });
            let named = match &error {
                FactoryError::FactsUnavailable { .. } => "facts_unavailable",
                FactoryError::RecordUnavailable { .. } => "record_unavailable",
                FactoryError::RecordCorrupt { .. } => "record_corrupt",
                _ => "other",
            };
            (named, crate::exit::code(error.exit()))
        };
        assert_eq!(
            [
                mapped(Blocking::Facts),
                mapped(Blocking::Unreadable),
                mapped(Blocking::Lost),
            ],
            [
                ("facts_unavailable", 11),
                ("record_unavailable", 11),
                ("record_corrupt", 20),
            ]
        );
    }

    #[test]
    fn each_recurrence_of_a_tail_failure_maps_to_its_own_error_and_exit() {
        let store = RecordSettings {
            repository: PathBuf::from("record"),
            remote: "/srv/record.git".to_string(),
            policy: DeploymentRule::Allow,
        };
        let kind = || EffectName::shipped("fixture.tracker_link");
        let mapped = |source: EffectError| {
            let error = store.run_refusal(RunError::Effect {
                segment: "tracker-link".to_string(),
                source,
            });
            let named = match &error {
                FactoryError::TailIncomplete { .. } => "tail_incomplete",
                FactoryError::TailAwaiting { .. } => "tail_awaiting",
                FactoryError::Failed { .. } => "failed",
                _ => "other",
            };
            (named, crate::exit::code(error.exit()))
        };
        let reason = || "a reason".to_string();
        assert_eq!(
            [
                mapped(EffectError::Unresolved {
                    kind: kind(),
                    reason: reason()
                }),
                mapped(EffectError::HumanDecisionRequired {
                    kind: kind(),
                    reason: reason()
                }),
                mapped(EffectError::PolicyDenied {
                    kind: kind(),
                    reason: reason()
                }),
            ],
            [
                ("tail_incomplete", 11),
                ("tail_awaiting", 10),
                ("failed", 20),
            ]
        );
    }

    #[test]
    fn each_admission_and_claim_failure_maps_to_its_own_error_and_exit() {
        let store = RecordSettings {
            repository: PathBuf::from("record"),
            remote: "/srv/record.git".to_string(),
            policy: DeploymentRule::Allow,
        };
        let kind = || EffectName::shipped("fixture.sink_publish");
        let generation = Digest([3; 32]);
        let held = || LeaseError::Held {
            generation,
            owner: "another worker".to_string(),
            epoch: 1,
            expires_at_ms: 2,
            now_ms: 1,
        };
        let claim = |source| RunError::Claim {
            segment: "sink-publish".to_string(),
            source: Box::new(source),
        };
        let mapped = |error: RunError| {
            let error = store.run_refusal(error);
            let named = match &error {
                FactoryError::AdmissionHeld { .. } => "admission_held",
                FactoryError::RecordUnavailable { .. } => "record_unavailable",
                FactoryError::TailIncomplete { .. } => "tail_incomplete",
                FactoryError::TailAwaiting { .. } => "tail_awaiting",
                FactoryError::Failed { .. } => "failed",
                _ => "other",
            };
            (named, crate::exit::code(error.exit()))
        };
        assert_eq!(
            [
                mapped(RunError::Lease(held())),
                mapped(RunError::Lease(LeaseError::Superseded {
                    generation,
                    held: 1,
                    current: Some(2),
                })),
                mapped(claim(DeliveryError::Lease(held()))),
                mapped(claim(DeliveryError::Claim(ClaimError::Lease(held())))),
                mapped(claim(DeliveryError::AwaitingDecision {
                    effect: kind(),
                    reason: "a reason".to_string(),
                })),
                mapped(claim(DeliveryError::Destination {
                    effect: kind(),
                    fault: fiddle_runtime::factory::effect_delivery::Fault::Unreachable,
                })),
                mapped(claim(DeliveryError::Claim(ClaimError::IdentityConflict {
                    id: generation,
                    part: "payload",
                }))),
                mapped(RunError::NotSent {
                    segment: "sink-publish".to_string(),
                    proof: "refused".to_string(),
                }),
                mapped(RunError::Unsettled {
                    segment: "tracker-link".to_string(),
                    effect: kind(),
                    phase: fiddle_runtime::factory::claim::ClaimPhase::Applying,
                }),
                mapped(RunError::SettlementFailed {
                    envelope: generation,
                    error: Box::new(RunError::Empty),
                    settlement: Box::new(RunError::Moved {
                        held: None,
                        current: None,
                    }),
                }),
            ],
            [
                ("admission_held", 11),
                ("admission_held", 11),
                ("admission_held", 11),
                ("admission_held", 11),
                ("tail_awaiting", 10),
                ("tail_incomplete", 11),
                ("failed", 20),
                ("tail_incomplete", 11),
                ("failed", 20),
                ("record_unavailable", 11),
            ]
        );
    }

    #[test]
    fn each_fan_out_refusal_maps_to_its_own_error_and_exit() {
        use fiddle_runtime::agent::account::Refused;
        use fiddle_runtime::core::Digest;
        let store = RecordSettings {
            repository: PathBuf::from("record"),
            remote: "/srv/record.git".to_string(),
            policy: DeploymentRule::Allow,
        };
        let envelope = Digest::of_fields("fixture.envelope", &[]);
        let mapped = |error: RunError| {
            let error = store.run_refusal(error);
            let named = match &error {
                FactoryError::JoinWaiting { .. } => "join_waiting",
                FactoryError::Rejected { .. } => "rejected",
                FactoryError::RecordMoved { .. } => "record_moved",
                FactoryError::RecordUnavailable { .. } => "record_unavailable",
                FactoryError::BudgetExhausted { .. } => "budget_exhausted",
                FactoryError::Failed { .. } => "failed",
                _ => "other",
            };
            (named, crate::exit::code(error.exit()))
        };
        assert_eq!(
            [
                mapped(RunError::FanOutSuspended {
                    at: "variants".to_string(),
                    required: 2,
                    accepted: 1,
                    open: vec!["variants/2".to_string()],
                }),
                mapped(RunError::FanOutUnreachable {
                    at: "variants".to_string(),
                    required: 3,
                    accepted: 2,
                    rejected: vec!["variants/1".to_string()],
                }),
                mapped(RunError::FanOut(FanOutError::Moved {
                    slot: "the outcome of slot `variants/0`".to_string(),
                    attempts: 3,
                    held: Some("held".to_string()),
                    current: Some("current".to_string()),
                })),
                mapped(RunError::FanOut(FanOutError::Repository)),
                mapped(RunError::FanOut(FanOutError::NoRecord)),
                mapped(RunError::FanOut(FanOutError::Share {
                    slot: "variants/1".to_string(),
                    refused: Refused::Closed { envelope },
                })),
                mapped(RunError::FanOut(FanOutError::ProducedLane(
                    "variants/0/attempt".to_string()
                ))),
            ],
            [
                ("join_waiting", 10),
                ("rejected", 12),
                ("record_moved", 11),
                ("record_unavailable", 11),
                ("record_unavailable", 11),
                ("budget_exhausted", 10),
                ("failed", 20),
            ]
        );
    }

    #[test]
    fn a_rejected_candidate_exits_12_and_an_unwritable_scratch_exits_11() {
        let store = RecordSettings {
            repository: PathBuf::from("record"),
            remote: "/srv/record.git".to_string(),
            policy: DeploymentRule::Allow,
        };
        let rejected = store.run_refusal(RunError::Rejected("\"unsatisfied\"".to_string()));
        let unscratched = FactoryError::ScratchUnavailable {
            reason: "not a directory".to_string(),
        };
        assert!(matches!(rejected, FactoryError::Rejected { .. }));
        assert_eq!(
            [
                crate::exit::code(rejected.exit()),
                crate::exit::code(unscratched.exit())
            ],
            [12, 11]
        );
    }

    struct Unreviewed;

    #[async_trait::async_trait]
    impl SemanticReviewer for Unreviewed {
        async fn review(
            &self,
            _request: &fiddle_runtime::factory::evaluation::ReviewRequest<'_>,
        ) -> Result<
            fiddle_runtime::factory::evaluation::Judgment,
            fiddle_runtime::factory::evaluation::ReviewUnavailable,
        > {
            Err(fiddle_runtime::factory::evaluation::ReviewUnavailable(
                "no review".to_string(),
            ))
        }
    }

    fn unchecked() -> Validator {
        Validator {
            checks: vec![],
            review: fiddle_runtime::factory::evaluation::SemanticReview::NotDeclared,
        }
    }

    fn untailed() -> Vec<TailStep<'static>> {
        vec![]
    }

    const fn gate(capability: &'static str, root: &'static str) -> Gate {
        Gate {
            capability,
            root,
            validator: unchecked,
            reviewer: unreviewed,
            tail: untailed,
            transport: untransported,
            profiles: None,
            developer: None,
        }
    }

    fn refusal_of(gates: &'static [Gate]) -> String {
        let application = Application {
            effects: &[],
            registrations: |_| Vec::new(),
            facts: &[],
            gates,
        };
        match application.assemble(&Arc::new(Clients::default())) {
            Ok(_) => "assembled".to_string(),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn a_gate_with_a_malformed_root_a_twin_or_no_capability_is_refused_at_assembly() {
        static UNROOTED_GATE: &[Gate] = &[gate("fixture.absent", "/tests/acceptance")];
        static TWINS: &[Gate] = &[
            gate("fixture.absent", "tests/acceptance"),
            gate("fixture.absent", "tests/acceptance"),
        ];
        static UNLINKED: &[Gate] = &[gate("fixture.absent", "tests/acceptance")];
        static UNGATED: &[Gate] = &[];
        assert_eq!(
            [
                refusal_of(UNROOTED_GATE),
                refusal_of(TWINS),
                refusal_of(UNLINKED),
                refusal_of(UNGATED),
            ],
            [
                format!("the gate linked for `fixture.absent` does not assemble: {UNROOTED}"),
                "the gate linked for `fixture.absent` does not assemble: the application links \
                 a second gate for it"
                    .to_string(),
                "the gate linked for `fixture.absent` does not assemble: the application links \
                 no capability of that id"
                    .to_string(),
                "assembled".to_string(),
            ]
        );
    }

    #[test]
    fn an_acceptance_base_is_a_full_lowercase_commit_name() {
        let named = |base: &str| {
            parsed(&format!(
                "{DOCUMENT}[factory.acceptance]\nbase = {base:?}\n"
            ))
            .map(|factory| {
                factory
                    .acceptance
                    .map(|acceptance| acceptance.base.to_string())
            })
        };
        let commit = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(named(commit), Ok(Some(commit.to_string())));
        assert_eq!(
            parsed(DOCUMENT).map(|factory| factory.acceptance.is_none()),
            Ok(true)
        );
        for refused in [
            "main",
            "HEAD~1",
            "0123456789ABCDEF0123456789ABCDEF01234567",
            "",
        ] {
            let refusal = named(refused).unwrap_err();
            assert!(
                refusal.contains("factory.acceptance.base is not a commit name"),
                "{refused}: {refusal}"
            );
        }
        let unknown = parsed(&format!(
            "{DOCUMENT}[factory.acceptance]\nbase = {commit:?}\nroot = \"tests\"\n"
        ))
        .unwrap_err();
        assert!(unknown.contains("unknown field `root`"), "{unknown}");
    }

    #[test]
    fn a_top_level_factory_table_routes_to_the_factory() {
        assert_eq!(routed(Some(DOCUMENT)), Route::Factory);
    }

    #[test]
    fn a_factory_table_nested_under_another_table_routes_to_legacy() {
        assert_eq!(
            routed(Some("[orchestration.factory]\nmode = \"observed\"\n")),
            Route::Legacy
        );
    }

    #[test]
    fn a_document_without_a_factory_table_routes_to_legacy() {
        assert_eq!(
            routed(Some("[project]\nname = \"icecube\"\n")),
            Route::Legacy
        );
    }

    #[test]
    fn a_document_holding_a_factory_table_that_does_not_parse_is_unparsed() {
        let malformed = format!("{DOCUMENT}\n[factory\n");
        assert!(malformed.contains("[factory]\n"));
        assert_eq!(routed(Some(&malformed)), Route::Unparsed);
    }

    #[test]
    fn an_unreadable_path_routes_to_legacy_which_reports_it() {
        assert_eq!(routed(None), Route::Legacy);
    }

    #[test]
    fn the_seeded_document_selects_every_bound_it_names() {
        let factory = parsed(DOCUMENT).unwrap();
        assert_eq!(factory.record_prefix, "fiddle/meta");
        assert_eq!(factory.lease.to_string(), "5m");
        assert_eq!(factory.isolation_profile, IsolationProfile::TrustedHost);
        assert_eq!(factory.agent_profile.as_str(), "current");
        assert_eq!(factory.budget.max_calls, 64);
        assert_eq!(factory.budget.max_processed_tokens, 2_000_000);
        assert_eq!(factory.budget.deadline.to_string(), "2h");
        assert_eq!(factory.budget.verification_calls, 8);
        assert_eq!(
            factory.resources,
            Resources {
                model_requests: 3,
                commands: 2,
                provider_requests: 3
            }
        );
        assert_eq!(
            factory.context,
            Context {
                max_prompt_tokens: 32_000,
                max_result_bytes: 16_384,
                max_repeated_queries: 3,
                reuse: Reuse::Reference,
            }
        );
    }

    #[test]
    fn each_limit_at_zero_is_refused_by_its_own_key() {
        let keys = [
            ("budget", "max_calls = 64", "factory.budget.max_calls"),
            (
                "budget",
                "max_processed_tokens = 2000000",
                "factory.budget.max_processed_tokens",
            ),
            (
                "budget",
                "verification_calls = 8",
                "factory.budget.verification_calls",
            ),
            (
                "resources",
                "model_requests = 3",
                "factory.resources.model_requests",
            ),
            ("resources", "commands = 2", "factory.resources.commands"),
            (
                "resources",
                "provider_requests = 3",
                "factory.resources.provider_requests",
            ),
            (
                "context",
                "max_prompt_tokens = 32000",
                "factory.context.max_prompt_tokens",
            ),
            (
                "context",
                "max_result_bytes = 16384",
                "factory.context.max_result_bytes",
            ),
            (
                "context",
                "max_repeated_queries = 3",
                "factory.context.max_repeated_queries",
            ),
        ];
        for (table, line, key) in keys {
            let (name, _) = line.split_once(" = ").unwrap();
            let zeroed = DOCUMENT.replace(line, &format!("{name} = 0"));
            assert_ne!(zeroed, DOCUMENT, "{table}: {line} is not in the document");
            let refused = parsed(&zeroed).unwrap_err();
            assert!(
                refused.contains(&format!("{key} is 0, a bound no work can satisfy")),
                "{key}: the refusal must name the key, got {refused}"
            );
        }
    }

    #[test]
    fn each_count_past_what_the_scheduler_holds_is_refused_by_its_own_key() {
        let keys = [
            ("model_requests = 3", "factory.resources.model_requests"),
            ("commands = 2", "factory.resources.commands"),
            (
                "provider_requests = 3",
                "factory.resources.provider_requests",
            ),
            (
                "max_repeated_queries = 3",
                "factory.context.max_repeated_queries",
            ),
        ];
        let widest = u64::from(u32::MAX);
        for (line, key) in keys {
            let (name, _) = line.split_once(" = ").unwrap();
            let held = DOCUMENT.replace(line, &format!("{name} = {widest}"));
            assert_ne!(held, DOCUMENT, "{line} is not in the document");
            assert!(parsed(&held).is_ok(), "{key} at {widest} is refused");
            let past = DOCUMENT.replace(line, &format!("{name} = {}", widest + 1));
            let refused = parsed(&past).unwrap_err();
            assert!(
                refused.contains(&format!("{key} is {}", widest + 1)),
                "{key}: the refusal must name the key, got {refused}"
            );
        }
    }

    #[test]
    fn the_context_reuse_is_reference_unless_the_document_names_resend() {
        let named = |reuse: &str| {
            DOCUMENT.replace(
                "max_repeated_queries = 3\n",
                &format!("max_repeated_queries = 3\nreuse = \"{reuse}\"\n"),
            )
        };
        assert_eq!(parsed(DOCUMENT).unwrap().context.reuse, Reuse::Reference);
        assert_eq!(
            parsed(&named("resend")).unwrap().context.settings().reuse,
            Reuse::Resend
        );
        assert_eq!(
            parsed(&named("reference")).unwrap().context.reuse,
            Reuse::Reference
        );
        assert!(parsed(&named("sometimes")).is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(
            &path,
            format!(
                "[project]\nname = \"icecube\"\n[stub]\nroot = \"stub\"\n[report]\n\
                 dir = \"report\"\n{}",
                named("sometimes")
            ),
        )
        .unwrap();
        let refused = match config::load(&path) {
            Err(refused) => refused.to_string(),
            Ok(_) => panic!("an unknown reuse value was admitted"),
        };
        assert!(
            refused.contains(
                "unknown variant at `factory.context.reuse`, expected `reference` or `resend`"
            ) && !refused.contains("sometimes"),
            "the refusal must name the key and not echo the value, got {refused}"
        );
        let settings = parsed(DOCUMENT).unwrap().context.settings();
        assert_eq!(
            (
                settings.bound.max_prompt_tokens,
                settings.bound.max_result_bytes,
                settings.allowance.max_repeated_queries.get(),
                settings.estimator,
            ),
            (32_000, 16_384, 3, TokenEstimator::ConservativeBytes)
        );
    }

    #[test]
    fn verification_calls_equal_to_max_calls_pass_and_one_more_is_refused() {
        let equal = DOCUMENT.replace("verification_calls = 8", "verification_calls = 64");
        assert_eq!(parsed(&equal).unwrap().budget.verification_calls, 64);
        let above = DOCUMENT.replace("verification_calls = 8", "verification_calls = 65");
        let refused = parsed(&above).unwrap_err();
        assert!(
            refused.contains("verification_calls is 65"),
            "got {refused}"
        );
    }

    fn with_record(remote: &str, policy: &str) -> String {
        format!(
            "{DOCUMENT}[factory.record]\nrepository = \"/srv/checkout\"\nremote = {remote:?}\n{policy}"
        )
    }

    #[test]
    fn an_absent_record_table_selects_no_record_store() {
        assert!(parsed(DOCUMENT).unwrap().record.is_none());
    }

    #[test]
    fn a_record_table_selects_its_repository_remote_and_policy() {
        let factory = parsed(&with_record("/srv/record.git", "policy = \"deny\"\n")).unwrap();
        let record = factory.record.unwrap();
        assert_eq!(record.repository, PathBuf::from("/srv/checkout"));
        assert_eq!(record.remote, "/srv/record.git");
        assert_eq!(record.policy, DeploymentRule::Deny);
        let defaulted = parsed(&with_record("/srv/record.git", "")).unwrap();
        assert_eq!(defaulted.record.unwrap().policy, DeploymentRule::Allow);
    }

    #[test]
    fn the_debug_form_of_a_record_store_never_spells_its_remote() {
        let factory = parsed(&with_record("/srv/remote-sentinel-3e1a.git", "")).unwrap();
        let debugged = format!("{factory:?}");
        assert!(!debugged.contains("remote-sentinel-3e1a"), "{debugged}");
        assert!(debugged.contains(RECORD_REMOTE), "{debugged}");
    }

    #[test]
    fn a_remote_outside_the_allowlist_or_with_userinfo_is_refused_without_its_value() {
        let cases = [
            (
                "https://bot:secret-7f2a@example.invalid/record.git",
                "an https authority holds no user information",
            ),
            (
                "ssh://git:secret-7f2a@example.invalid/org/record.git",
                "a user name holds only ASCII letters",
            ),
            (
                "git:secret-7f2a@example.invalid:org/record.git",
                "is not an accepted remote",
            ),
            ("ext::sh -c secret-7f2a", "is not an accepted remote"),
            ("secret-7f2a/record.git", "is not an accepted remote"),
            (
                "ftp://example.invalid/secret-7f2a.git",
                "is not an accepted remote",
            ),
        ];
        for (remote, named) in cases {
            let refused = parsed(&with_record(remote, "")).unwrap_err();
            assert!(refused.contains(named), "{remote}: {refused}");
            assert!(refused.contains(RECORD_REMOTE), "{remote}: {refused}");
            assert!(!refused.contains("secret-7f2a"), "{remote}: {refused}");
        }
        for accepted in [
            "/srv/record.git",
            "file:///srv/record.git",
            "https://example.invalid/org/record.git",
            "ssh://example.invalid/org/record.git",
            "ssh://git@example.invalid/org/record.git",
            "git@example.invalid:org/record.git",
        ] {
            assert!(
                parsed(&with_record(accepted, "")).is_ok(),
                "{accepted} must be accepted"
            );
        }
    }

    fn fact(observed: Observed) -> Fact {
        Fact {
            fact: "fixture.text".to_string(),
            required_by: vec![CAPABILITY.to_string()],
            observed,
        }
    }

    #[test]
    fn only_a_linked_source_that_cannot_answer_makes_unbound_facts_transient() {
        let unreadable = || fact(Observed::Unavailable("nothing is stored".to_string()));
        let unlinked = || fact(Observed::Unlinked("no source".to_string()));
        assert!(transient(&[unreadable()]));
        assert!(transient(&[unreadable(), unreadable()]));
        assert!(!transient(&[unlinked()]));
        assert!(!transient(&[unreadable(), unlinked()]));
    }

    #[test]
    fn only_a_remote_reached_over_a_network_is_told_it_has_no_credential() {
        let settings = |remote: &str| RecordSettings {
            repository: PathBuf::from("/srv/checkout"),
            remote: remote.to_string(),
            policy: DeploymentRule::Allow,
        };
        let failed = |operation: &'static str| StoreError::Unavailable {
            operation,
            repository: PathBuf::from("/srv/checkout"),
            reason: "down".to_string(),
        };
        let missing = StoreError::RepositoryUnavailable {
            repository: PathBuf::from("/srv/checkout"),
            reason: "No such file or directory".to_string(),
        };
        let noted = |remote: &str, error: &StoreError| {
            settings(remote)
                .unreachable(error)
                .ends_with(NO_CREDENTIAL_PATH)
        };
        for local in ["/srv/record.git", "file:///srv/record.git"] {
            for operation in ["ls-remote", "fetch", "push"] {
                assert!(!noted(local, &failed(operation)), "{local} {operation}");
            }
        }
        for networked in [
            "https://example.invalid/org/record.git",
            "git@example.invalid:org/record.git",
        ] {
            for operation in ["ls-remote", "fetch", "push"] {
                assert!(
                    noted(networked, &failed(operation)),
                    "{networked} {operation}"
                );
            }
            for local_cause in [failed("cat-file"), failed("rev-parse"), missing.clone()] {
                assert!(
                    !noted(networked, &local_cause),
                    "{networked}: {local_cause}"
                );
            }
        }
    }

    #[test]
    fn the_run_policy_gates_the_record_update_and_only_the_linked_tail_effects() {
        let policy = RunPolicy {
            record: DeploymentRule::RequireHuman,
            tail: vec![(
                EffectName::shipped("fixture.tracker_link"),
                DeploymentRule::Allow,
            )],
        };
        assert_eq!(
            policy.rule_for(&EffectName::shipped(RECORD_UPDATED)),
            DeploymentRule::RequireHuman
        );
        assert_eq!(
            policy.rule_for(&EffectName::shipped("fixture.tracker_link")),
            DeploymentRule::Allow
        );
        assert_eq!(
            policy.rule_for(&EffectName::shipped("fixture.publish")),
            DeploymentRule::Deny
        );
    }

    #[test]
    fn redaction_replaces_every_spelling_of_the_remote() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote-sentinel-3e1a.git");
        std::fs::create_dir_all(&remote).unwrap();
        let canonical = remote.canonicalize().unwrap().display().to_string();
        let store = RecordSettings {
            repository: PathBuf::from("/srv/checkout"),
            remote: remote.display().to_string(),
            policy: DeploymentRule::Allow,
        };
        let text = format!("fatal: '{}' and '{canonical}' failed", remote.display());
        let redacted = store.redacted(&text);
        assert!(!redacted.contains("remote-sentinel-3e1a"), "{redacted}");
        assert_eq!(redacted.matches(RECORD_REMOTE).count(), 2, "{redacted}");
    }

    const METERED: &str = "[factory.provider]\n\
        protocol = \"chat-completions\"\n\
        reports_usage = true\n\
        caps_output = true\n\
        [factory.prices]\n\
        revision = \"2026-10-20\"\n\
        currency = \"USD\"\n\
        fresh_input = 4\n\
        cache_read = 1\n\
        cache_write = 5\n\
        output = 8\n";

    fn metered_document(budget: &str) -> String {
        format!(
            "{}{METERED}",
            DOCUMENT.replace("[factory.budget]\n", &format!("[factory.budget]\n{budget}"))
        )
    }

    const MONEY: &str = "max_cost_micros = 1000\nverification_cost_micros = 100\n\
        verification_tokens = 1000\n";

    #[test]
    fn each_budget_refusal_has_a_corrected_twin_that_loads() {
        let cases: Vec<(&str, String, String)> =
            vec![
            (
                "factory.budget.verification_tokens is 2000001 and \
                 factory.budget.max_processed_tokens is 2000000",
                metered_document("verification_tokens = 2000001\n"),
                metered_document("verification_tokens = 2000000\n"),
            ),
            (
                "factory.budget.verification_cost_micros is 1001 and \
                 factory.budget.max_cost_micros is 1000",
                metered_document(&MONEY.replace("= 100\n", "= 1001\n")),
                metered_document(&MONEY.replace("= 100\n", "= 1000\n")),
            ),
            (
                "missing field `revision`",
                metered_document(MONEY).replace("revision = \"2026-10-20\"\n", ""),
                metered_document(MONEY),
            ),
            (
                "a price profile needs a non-empty revision",
                metered_document(MONEY).replace("\"2026-10-20\"", "\"\""),
                metered_document(MONEY),
            ),
            (
                "factory.prices needs a conservative provider contract",
                metered_document(MONEY).replace("reports_usage = true", "reports_usage = false"),
                metered_document(MONEY),
            ),
            (
                "max_cost_micros needs a price profile",
                metered_document(MONEY).split("[factory.prices]").next().unwrap().to_string(),
                metered_document(MONEY),
            ),
            (
                "max_cost_micros needs a conservative provider contract",
                metered_document(MONEY).replace(
                    "[factory.provider]\nprotocol = \"chat-completions\"\nreports_usage = true\n\
                     caps_output = true\n",
                    "",
                ),
                metered_document(MONEY),
            ),
            (
                "max_cost_micros needs factory.budget.verification_cost_micros",
                metered_document(&MONEY.replace("verification_cost_micros = 100\n", "")),
                metered_document(MONEY),
            ),
            (
                "names no money limit to withhold it from",
                metered_document(&MONEY.replace("max_cost_micros = 1000\n", "")),
                metered_document(&MONEY.replace(
                    "max_cost_micros = 1000\nverification_cost_micros = 100\n",
                    "",
                )),
            ),
            (
                "factory.provider cannot meter a paid request",
                metered_document(MONEY).replace("caps_output = true", "caps_output = false"),
                metered_document(MONEY),
            ),
            (
                "factory.budget.verification_tokens is 0",
                metered_document("verification_tokens = 0\n"),
                metered_document("verification_tokens = 1\n"),
            ),
        ];
        for (refusal, refused, corrected) in cases {
            assert_ne!(refused, corrected, "{refusal}: the twin changes nothing");
            let error = parsed(&refused).map(|_| ()).unwrap_err();
            assert!(error.contains(refusal), "expected `{refusal}`, got {error}");
            assert!(
                parsed(&corrected).is_ok(),
                "{refusal}: the corrected twin must load: {:?}",
                parsed(&corrected).err()
            );
        }
    }

    fn unreviewed(_clients: &Arc<Clients>) -> Box<dyn SemanticReviewer + Send> {
        Box::new(Unreviewed)
    }

    fn untransported(_clients: &Clients) -> Option<Protocol> {
        None
    }

    fn metered_gate() -> Gate {
        Gate {
            capability: "fixture.metered",
            root: "tests/acceptance",
            validator: unchecked,
            reviewer: unreviewed,
            tail: untailed,
            transport: untransported,
            profiles: None,
            developer: None,
        }
    }

    fn metering_of(document: &str, transport: Option<Protocol>) -> Result<&'static str, String> {
        let factory = parsed(document)?;
        let checked = Validator {
            checks: vec![fiddle_runtime::evaluate::Check {
                program: "sh".to_string(),
                args: vec!["tests/acceptance/check.sh".to_string()],
                success: fiddle_runtime::evaluate::Success::ExitZero,
            }],
            review: fiddle_runtime::factory::evaluation::SemanticReview::NotDeclared,
        };
        let profile = selected_profile(&factory.agent_profile, &checked, None)
            .map_err(|error| error.to_string())?;
        metered(&factory, &metered_gate(), transport, &profile)
            .map(|metering| match metering {
                None => "unmetered",
                Some(Metering::Tokens(_)) => "tokens",
                Some(Metering::Priced(_)) => "priced",
            })
            .map_err(|error| error.to_string())
    }

    #[test]
    fn a_metered_gate_is_refused_before_any_request_until_its_twin_names_what_it_lacks() {
        let tokens = metered_document("verification_tokens = 1000\n")
            .split("[factory.prices]")
            .next()
            .unwrap()
            .to_string();
        let chat = Some(Protocol::ChatCompletions);
        assert_eq!(metering_of(&tokens, chat), Ok("tokens"));
        assert_eq!(metering_of(&metered_document(MONEY), chat), Ok("priced"));
        assert_eq!(metering_of(DOCUMENT, None), Ok("unmetered"));
        let refusals = [
            (
                metering_of(&tokens, Some(Protocol::Messages)),
                "the profile describes the chat-completions protocol, and the model speaks \
                 messages",
            ),
            (
                metering_of(&tokens.replace("chat-completions", "messages"), chat),
                "the profile describes the messages protocol, and the model speaks \
                 chat-completions",
            ),
            (
                metering_of(&tokens.replace("verification_tokens = 1000\n", ""), chat),
                "names no factory.budget.verification_tokens",
            ),
            (
                metering_of(DOCUMENT, chat),
                "the document names no [factory.provider]",
            ),
        ];
        for (refused, named) in refusals {
            let refusal = refused.unwrap_err();
            assert!(
                refusal.starts_with(
                    "the gate linked for `fixture.metered` cannot meter its paid requests"
                ) && refusal.contains(named),
                "expected `{named}`, got {refusal}"
            );
        }
    }

    fn demanding(acceptance: DefinitionDigest) -> Approved {
        let mut profile = AgentProfile::current(acceptance);
        profile.id = AgentProfileId("on-demand".to_string());
        profile.feedback = DevelopmentFeedback::OnDemand;
        Approved {
            approval: Approval {
                tools: vec![],
                sensors: vec![],
                acceptance,
                repairs: 0,
            },
            profiles: vec![profile],
        }
    }

    #[test]
    fn a_profile_the_gate_cannot_run_is_refused_with_exit_2_and_its_twin_is_selected() {
        let checked = Validator {
            checks: vec![fiddle_runtime::evaluate::Check {
                program: "sh".to_string(),
                args: vec!["tests/acceptance/check.sh".to_string()],
                success: fiddle_runtime::evaluate::Success::ExitZero,
            }],
            review: fiddle_runtime::factory::evaluation::SemanticReview::NotDeclared,
        };
        let gate = Gate {
            profiles: Some(demanding),
            ..metered_gate()
        };
        let select = |id: &str| {
            selected_profile(
                &AgentSelection::try_from(id.to_string()).unwrap(),
                &checked,
                Some(&gate),
            )
        };
        let unknown = select("unapproved").unwrap_err();
        let undeveloped = select("on-demand").unwrap_err();
        assert_eq!(
            [
                unknown.to_string(),
                undeveloped.to_string(),
                crate::exit::code(unknown.exit()).to_string(),
                crate::exit::code(undeveloped.exit()).to_string(),
            ],
            [
                "the selected agent profile cannot run here: no registered agent profile has \
                 the selected name"
                    .to_string(),
                "the selected agent profile cannot run here: it selects on_demand feedback, and \
                 the gate links no developer to run it"
                    .to_string(),
                "2".to_string(),
                "2".to_string(),
            ]
        );
        assert_eq!(select("current").unwrap().id().to_string(), "current");
    }

    #[test]
    fn an_exhausted_budget_exits_10_and_an_amendment_refusal_exits_2() {
        let store = RecordSettings {
            repository: PathBuf::from("record"),
            remote: "/srv/record.git".to_string(),
            policy: DeploymentRule::Allow,
        };
        let exhausted = store.run_refusal(RunError::Exhausted {
            reason: "no calls left".to_string(),
        });
        assert!(matches!(exhausted, FactoryError::BudgetExhausted { .. }));
        assert_eq!(
            [
                crate::exit::code(exhausted.exit()),
                crate::exit::code(
                    FactoryError::AmendmentRefused {
                        reason: "an amendment must raise at least one limit".to_string()
                    }
                    .exit()
                ),
                crate::exit::code(
                    FactoryError::MeteringRefused {
                        capability: "fixture.metered".to_string(),
                        reason: "no provider".to_string()
                    }
                    .exit()
                ),
            ],
            [10, 2, 2]
        );
    }

    const CONFINED: &str = "[factory.confined]\n\
        image = { env = \"FIDDLE_WORKER_IMAGE\" }\n\
        cpus = 2\n\
        memory_bytes = 1073741824\n\
        pids = 256\n\
        tmp_bytes = 67108864\n\
        [factory.confined.caches]\n\
        cargo = \"/var/cache/fiddle/cargo\"\n";

    #[test]
    fn the_confined_table_is_required_exactly_for_confined_and_becomes_a_worker_declaration() {
        let confined = DOCUMENT.replace("\"trusted-host\"", "\"confined\"");
        let declared = parsed(&format!("{confined}{CONFINED}"))
            .expect("a complete [factory.confined] table parses")
            .confined
            .expect("confined names a worker declaration");
        assert_eq!(declared.image, "FIDDLE_WORKER_IMAGE");
        assert_eq!(
            [
                declared.bounds.cpus.get(),
                declared.bounds.memory_bytes.get(),
                declared.bounds.pids.get(),
                declared.bounds.tmp_bytes.get(),
            ],
            [2, 1073741824, 256, 67108864]
        );
        assert_eq!(declared.commands, vec![]);
        assert_eq!(
            declared
                .caches
                .iter()
                .map(|cache| (cache.name.as_str(), cache.source.as_path()))
                .collect::<Vec<_>>(),
            vec![("cargo", Path::new("/var/cache/fiddle/cargo"))]
        );
        assert!(!format!("{declared:?}").contains("/var/cache"));
        let cases = [
            (
                confined.clone(),
                "needs a [factory.confined] table naming image, cpus, memory_bytes, pids and \
                 tmp_bytes",
            ),
            (
                format!("{DOCUMENT}{CONFINED}"),
                "[factory.confined] declares a worker container",
            ),
            (
                format!("{confined}{}", CONFINED.replace("cpus = 2", "cpus = 0")),
                "factory.confined.cpus is 0",
            ),
            (
                format!("{confined}{}", CONFINED.replace("pids = 256", "pids = 0")),
                "factory.confined.pids is 0",
            ),
            (
                format!(
                    "{confined}{}",
                    CONFINED.replace("\"/var/cache/fiddle/cargo\"", "\"relative/cargo\"")
                ),
                "factory.confined.caches names a relative path",
            ),
            (
                format!(
                    "{confined}{}",
                    CONFINED.replace("pids = 256\n", "pids = 256\nnetwork = \"host\"\n")
                ),
                "unknown field `network`",
            ),
            (
                format!(
                    "{confined}{}",
                    CONFINED.replace("cargo = ", "\"Cargo Home\" = ")
                ),
                "factory.confined.caches names a cache fiddle cannot mount",
            ),
        ];
        for (document, refusal) in cases {
            let refused = parsed(&document).unwrap_err();
            assert!(
                refused.contains(refusal),
                "expected `{refusal}`, got {refused}"
            );
            assert!(
                !refused.contains("cargo"),
                "a refusal printed a cache path: {refused}"
            );
        }
        let duplicated = parsed(&format!(
            "{confined}{CONFINED}dep = \"/srv/a\"\ndep = \"/srv/b\"\n"
        ))
        .unwrap_err();
        assert!(duplicated.contains("duplicate key"), "{duplicated}");
        let table: ConfinedTable = toml::from_str(
            CONFINED
                .replace("[factory.confined]\n", "")
                .replace("[factory.confined.caches]", "[caches]")
                .as_str(),
        )
        .expect("the confined table parses on its own");
        let shown = format!("{table:?}");
        assert!(shown.contains("FIDDLE_WORKER_IMAGE"), "{shown}");
        assert!(!shown.contains("/var/cache"), "{shown}");
        let trusted = parsed(DOCUMENT).expect("trusted-host needs no [factory.confined] table");
        assert_eq!(trusted.isolation_profile, IsolationProfile::TrustedHost);
        assert!(trusted.confined.is_none());
    }

    #[test]
    fn unfinished_forms_and_unknown_spellings_are_refused() {
        let cases = [
            (
                DOCUMENT.replace("mode = \"observed\"", "mode = \"legacy\""),
                "unknown variant `legacy`",
            ),
            (
                DOCUMENT.replace(
                    "agent_profile = \"current\"",
                    "agent_profile = \"Final Gate\"",
                ),
                "factory.agent_profile is not a profile id",
            ),
            (
                DOCUMENT.replace(
                    "[factory.budget]\n",
                    "[factory.budget]\nmax_cost_micros = 5\n",
                ),
                "max_cost_micros needs a price profile",
            ),
            (
                DOCUMENT.replace("[factory.context]\n", "[factory.context]\nmax_hops = 2\n"),
                "unknown field `max_hops`",
            ),
            (
                DOCUMENT.replace(
                    "record_prefix = \"fiddle/meta\"",
                    "record_prefix = \"fiddle//meta\"",
                ),
                "is not a ref namespace",
            ),
            (
                DOCUMENT.replace(
                    "record_prefix = \"fiddle/meta\"",
                    "record_prefix = \"refs/../meta\"",
                ),
                "is not a ref namespace",
            ),
            (
                DOCUMENT.replace("lease = \"5m\"\n", ""),
                "missing field `lease`",
            ),
        ];
        for (document, refusal) in cases {
            assert_ne!(document, DOCUMENT, "the case `{refusal}` changes nothing");
            let refused = parsed(&document).unwrap_err();
            assert!(
                refused.contains(refusal),
                "expected `{refusal}`, got {refused}"
            );
        }
    }
}
