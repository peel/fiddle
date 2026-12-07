use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use fiddle_core::{
    AdvisoryId, AttemptId, DefinitionDigest, Digest, Direction as Directed, EffectName,
    FactBinding, GenerationId, HumanDecisionRequirement, Observation, ProducerProfile,
    ProjectedFinding, RequestKey, Severities, Severity, WorkKey, ENSURE_PULL_REQUEST_BODY,
    JIRA_ISSUE_FILED, PULL_REQUEST_ANSWERED,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agent::transcript::Transcripts;
use crate::agent::{AgentBudget, Offer};
use crate::capability::cve::{
    noted_body, plan, today_utc, Approved, ChangesRequested, Followed, GroupMigration, GroupStatus,
    HumanSaid, NeedsWork, Refusal, CVE_LABEL, PUSHABLE_PREFIX,
};
use crate::capability::mitigate::{rendered_title, summary_of};
use crate::capability::{speaks, CapabilityError, Direction, MigrationConfig};
use crate::cve::attempts;
use crate::cve::project::project;
use crate::cve::verdict::{
    ticket_proposals, Attempted, Disposed, Judgement, Row, TicketFiling, TicketProposal, Verdict,
};
use crate::effect::{
    AdapterError, EffectContext, EffectError, EffectOutcome, EffectPhase, IntegrationOperation,
};
use crate::evaluate::{Baseline, Check, Success};
use crate::factory::agent_profile::{
    AgentProfile, AgentProfileId, Approval, DevelopmentFeedback, Sensor,
};
use crate::factory::artifact::{ArtifactKind, ObjectId};
use crate::factory::claim::{ArrivalBarred, Delivery, Inspection};
use crate::factory::effect_delivery::{Barrier, ByClaim, Fault, Grant, GrantView};
use crate::factory::evaluation::{SemanticReview, Validator};
use crate::factory::git_record::CheckedOutput;
use crate::factory::legacy::{DestinationFacts, Held, Legacy, LegacyIdentity, ShortRef};
use crate::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use crate::factory::publication::{self, Publication, Publishes};
use crate::factory::record_authority::RecordAuthority;
use crate::factory::registry::{Capability, ContractRequirements, EffectAuthority};
use crate::factory::runner::{
    ClaimedDestination, Delivered, DeliveryClass, Edit, Editor, TailEffect, TailStep,
};
use crate::factory::sources::{FactSource, Observed, Unavailable};
use crate::gateway::Gateway;
use crate::git::GitCli;
use crate::github::pulls::{read_pull_request_body, EnsurePullRequestBody};
use crate::github::{
    already_answered, answer, answering, encode, find_labelled_pull_request,
    observe_genuine_failure, without_fiddle, AnswerPullRequest, Answered, AnsweredComment,
    BlamedCheck, Earlier, GenuineFailure, GhCli,
};
use crate::jira::file_verdict::{FileVerdict, FiledIssue};
use crate::jira::JiraError;
use crate::scanner::ScanReport;
use crate::workspace::{Content, DeclaredCommand, Workspace, WorkspaceCommand, WorkspacePath};

pub const MITIGATE: &str = "fiddle.cve";

pub const SHARED: &str = "cve.shared";

pub const ORACLE_ROOT: &str = "fiddle/acceptance";

pub const ORACLE_CHECK: &str = "fiddle/acceptance/cve.sh";

pub const GROUP_LIMIT: usize = 16;

pub const UNINDEXED_BOUND_MS: u64 = 24 * 60 * 60 * 1000;

pub const REPAIR: &str = "repair";

pub const ACCEPTANCE: &str = "the change clears each selected advisory it claims to fix and \
     changes nothing those advisories do not need";

const PUBLISHED: &str = "the accepted candidate is published on the shared pull request of the \
     label security/cve, and no ticket is filed for an advisory whose fix landed";

const PRODUCER_PROMPT: &str = "cve.migration";

const REPAIR_ATTEMPT: &str = "repair";

const FILED: &str = "filed";

const DESCRIBED: &str = "described";

const PULL_PREFIX: &str = "pull/";

pub const BODY_SEGMENT: &str = "pull-request-body";

const REJECTED_COUNT: &str = "rejected-count";

const DECLINED_COUNT: &str = "declined-count";

const ASKED_COUNT: &str = "asked-count";

const ASKED_SEGMENT: &str = "asked";

pub const LEGACY_REFERENCE: &str = "cve";

const NO_SHARED_WORK: &str = "none";

const DIRECTION: &str = "cve.direction";

const PULL_REQUEST_PAGES: u32 = 10;

const GRADES: [Severity; 5] = [
    Severity::Critical,
    Severity::High,
    Severity::Medium,
    Severity::Low,
    Severity::Informational,
];

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CveRequest {
    pub scan: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisory: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisories: Vec<String>,
}

impl CveRequest {
    pub fn named(&self) -> Result<Vec<String>, Unqualified> {
        let named = match (&self.advisory, self.advisories.as_slice()) {
            (Some(one), []) => vec![one.clone()],
            (None, many) if !many.is_empty() => many.to_vec(),
            _ => return Err(Unqualified::Ambiguous),
        };
        if named.len() > GROUP_LIMIT {
            return Err(Unqualified::TooMany {
                named: named.len(),
                limit: GROUP_LIMIT,
            });
        }
        Ok(named)
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub advisory: String,
    pub package: String,
    pub current: String,
    pub fixed_version: Option<String>,
    pub severity: String,
}

impl Finding {
    pub fn of(finding: &ProjectedFinding) -> Finding {
        Finding {
            advisory: finding.cve.as_str().to_string(),
            package: finding.package.clone(),
            current: finding.current.clone(),
            fixed_version: finding.fixed_version.clone(),
            severity: finding.severity.as_str().to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Tracker {
    pub project_key: String,
    pub issue_type: String,
    pub ledger_issue: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Publishing {
    pub repo: String,
    pub head_owner: String,
    pub branch: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub described: String,
    pub draft: bool,
    pub extends: Option<String>,
    pub pull_request: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Disposition {
    pub finding: Finding,
    pub attempted: bool,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mitigation {
    pub findings: Vec<Disposition>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub shared_pull_request: Option<u64>,
    pub followed: Option<String>,
    pub tracker: Tracker,
    pub publishing: Publishing,
    pub counted: Option<Counted>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Counted {
    pub repo: String,
    pub pull_request: u64,
    pub head: String,
    pub held: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Declined {
    pub findings: Vec<Disposition>,
    pub tracker: Tracker,
    pub counted: Option<Counted>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "terminal", content = "payload", rename_all = "snake_case")]
pub enum Repaired {
    Finished(Box<Mitigation>),
    NoChange(Box<Declined>),
    NeedsInput(Box<Questioned>),
    Rejected(Box<Refused>),
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Questioned {
    pub findings: Vec<Finding>,
    pub question: String,
    pub changed_files: Vec<String>,
    pub answer: Option<Answer>,
    pub counted: Option<Counted>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub repo: String,
    pub pull_request: u64,
    pub body: String,
    pub account: Option<String>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Refused {
    pub findings: Vec<Finding>,
    pub reason: String,
    pub tracker: Tracker,
    pub counted: Option<Counted>,
}

impl Repaired {
    fn counted(&self) -> Option<&Counted> {
        match self {
            Repaired::Finished(mitigation) => mitigation.counted.as_ref(),
            Repaired::NoChange(declined) => declined.counted.as_ref(),
            Repaired::NeedsInput(asked) => asked.counted.as_ref(),
            Repaired::Rejected(refused) => refused.counted.as_ref(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedHead {
    pub number: u64,
    pub branch: String,
    pub head_sha: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
    pub attempts: Option<u32>,
    pub duplicates: Vec<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    pub author: String,
    pub body: String,
    pub blocking: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Said {
    pub author: String,
    pub body: String,
    pub entitled: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blamed {
    pub name: String,
    pub details_url: Option<String>,
}

const PREFIX_REMEDY: &str = "close the shared pull request, or move its head branch under \
     security/";

const FRESH_REMEDY: &str = "close the shared pull request, so that the next run opens a fresh one";

const UNASKED_REMEDY: &str = "review the shared pull request: merge it, or request changes on its \
     head so that the next run answers them";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unadmission {
    OutsideThePushablePrefix,
    Uncounted,
    AtTheBound,
    Unasked,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Unadmitted {
    pub stated: String,
    pub remedy: &'static str,
    pub kind: Unadmission,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedWork {
    pub pull_request: Option<SharedHead>,
    pub asked: Vec<Asked>,
    pub said: Vec<Said>,
    pub blamed: Vec<Blamed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answering: Option<Answering>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<Earlier>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answering {
    pub reviews: Vec<u64>,
    pub comments: Vec<u64>,
}

impl Answering {
    fn of(answered: Answered) -> Answering {
        Answering {
            reviews: answered.reviews.into_iter().collect(),
            comments: answered.comments.into_iter().collect(),
        }
    }

    fn answered(&self) -> Answered {
        Answered {
            reviews: self.reviews.iter().copied().collect(),
            comments: self.comments.iter().copied().collect(),
        }
    }
}

impl SharedHead {
    pub fn admitted(&self, bound: u32) -> Result<(), Unadmitted> {
        let refused = |stated: String, remedy: &'static str, kind: Unadmission| {
            Err(Unadmitted {
                stated,
                remedy,
                kind,
            })
        };
        if !self.branch.starts_with(PUSHABLE_PREFIX) {
            return refused(
                Refusal::HeadOutsideThePushablePrefix {
                    number: self.number,
                    head: self.branch.clone(),
                    prefix: PUSHABLE_PREFIX,
                }
                .to_string(),
                PREFIX_REMEDY,
                Unadmission::OutsideThePushablePrefix,
            );
        }
        match self.attempts {
            None => refused(
                format!(
                    "the body of pull request #{} holds no readable attempt count, so this run \
                     carries no attempt bound and attempts nothing",
                    self.number
                ),
                FRESH_REMEDY,
                Unadmission::Uncounted,
            ),
            Some(spent) if spent >= bound => refused(
                format!(
                    "pull request #{} has used {spent} of its {bound} attempts, so the attempt \
                     bound is reached and nothing is attempted (ADR 037)",
                    self.number
                ),
                FRESH_REMEDY,
                Unadmission::AtTheBound,
            ),
            Some(_) => Ok(()),
        }
    }
}

impl SharedWork {
    pub fn read(content: &Value) -> Result<SharedWork, String> {
        serde_json::from_value(content.clone())
            .map_err(|_| format!("the fact `{SHARED}` does not hold shared work"))
    }

    pub fn admitted(&self, bound: u32) -> Result<(), Unadmitted> {
        let Some(head) = &self.pull_request else {
            return Ok(());
        };
        head.admitted(bound)?;
        match self.blamed.is_empty() && self.asked.is_empty() {
            true => Err(Unadmitted {
                stated: format!(
                    "the checks on the head of pull request #{} have settled and blame nothing, \
                     and no change request asks for work, so nothing is attempted",
                    head.number
                ),
                remedy: UNASKED_REMEDY,
                kind: Unadmission::Unasked,
            }),
            false => Ok(()),
        }
    }

    fn answer(&self, repo: &str, question: &str) -> Option<Answer> {
        let head = self.pull_request.as_ref()?;
        let answering = self.answering.as_ref()?;
        Some(Answer {
            repo: repo.to_string(),
            pull_request: head.number,
            body: answer::asked(question, &answering.answered()),
            account: self.account.clone(),
        })
    }

    fn feedback(&self) -> Option<GenuineFailure> {
        let head = self.pull_request.as_ref()?;
        (!self.blamed.is_empty()).then(|| GenuineFailure {
            head_sha: head.head_sha.clone(),
            blamed: self
                .blamed
                .iter()
                .map(|blamed| BlamedCheck {
                    name: blamed.name.clone(),
                    details_url: blamed.details_url.clone(),
                })
                .collect(),
        })
    }

    fn said(&self) -> Vec<HumanSaid> {
        self.said
            .iter()
            .map(|said| HumanSaid {
                author: said.author.clone(),
                body: said.body.clone(),
                entitled: said.entitled,
            })
            .collect()
    }

    fn asked(&self) -> Vec<ChangesRequested> {
        self.asked
            .iter()
            .map(|asked| ChangesRequested {
                author: asked.author.clone(),
                body: asked.body.clone(),
                blocking: asked.blocking,
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct Deployment {
    pub project: String,
    pub repo: String,
    pub head_owner: String,
    pub title: String,
    pub severities: Severities,
    pub base: String,
    pub filing: TicketFiling,
    pub check: WorkspaceCommand,
    pub commands: Arc<Vec<DeclaredCommand>>,
    pub command_timeout: Duration,
    pub budget: AgentBudget,
    pub max_attempts: u32,
}

impl Deployment {
    fn tracker(&self) -> Tracker {
        Tracker {
            project_key: self.filing.project_key.clone(),
            issue_type: self.filing.issue_type.clone(),
            ledger_issue: self.filing.ledger_issue.clone(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Unqualified {
    #[error("`{0}` is not an advisory id")]
    Unnamed(String),

    #[error("the input names `advisory` or `advisories`, exactly one of the two")]
    Ambiguous,

    #[error("the input names {named} advisories, and one run takes at most {limit}")]
    TooMany { named: usize, limit: usize },

    #[error("the input names {0} twice")]
    Repeated(String),

    #[error("the scan cannot be read as a scanner report: {0}")]
    Unreadable(String),

    #[error("the scanner did not report a finished scan, so no advisory in it is qualified")]
    Unfinished,

    #[error("the scan does not report {0} against this image")]
    Unreported(String),

    #[error(
        "the scan reports {cve} as {severity} without a published exploit, and this deployment \
         acts on {acted}; the advisory is not selected, so nothing is attempted"
    )]
    Unselected {
        cve: String,
        severity: &'static str,
        acted: String,
    },
}

pub fn subject_of(input: &Value) -> Option<String> {
    let request: CveRequest = serde_json::from_value(input.clone()).ok()?;
    let found = locate(&request).ok()?;
    Some(
        found
            .iter()
            .map(|found| {
                let fixed = match &found.fixed_version {
                    Some(fixed) => format!(", fixed in {fixed}"),
                    None => ", with no fixed version named".to_string(),
                };
                format!(
                    "{} in {} {}{fixed}",
                    found.cve.as_str(),
                    found.package,
                    found.current
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

pub fn locate(request: &CveRequest) -> Result<Vec<ProjectedFinding>, Unqualified> {
    let mut wanted: Vec<AdvisoryId> = Vec::new();
    for named in request.named()? {
        let id = AdvisoryId::parse(&named).map_err(|_| Unqualified::Unnamed(named.clone()))?;
        if wanted.contains(&id) {
            return Err(Unqualified::Repeated(id.as_str().to_string()));
        }
        wanted.push(id);
    }
    let report = ScanReport {
        document: request.scan.clone(),
        scanner_version: String::new(),
        image_digest: String::new(),
    };
    let every =
        Severities::of(&GRADES).map_err(|refused| Unqualified::Unreadable(refused.to_string()))?;
    let projected =
        project(&report, &every).map_err(|refused| Unqualified::Unreadable(refused.to_string()))?;
    if !projected.succeeded() {
        return Err(Unqualified::Unfinished);
    }
    let mut found = Vec::new();
    for wanted in &wanted {
        let before = found.len();
        found.extend(
            projected
                .all()
                .filter(|finding| &finding.cve == wanted)
                .cloned(),
        );
        if found.len() == before {
            return Err(Unqualified::Unreported(wanted.as_str().to_string()));
        }
    }
    Ok(found)
}

pub fn qualify(
    request: &CveRequest,
    acted_on: &Severities,
) -> Result<Vec<ProjectedFinding>, Unqualified> {
    let found = locate(request)?;
    let report = ScanReport {
        document: request.scan.clone(),
        scanner_version: String::new(),
        image_digest: String::new(),
    };
    let selected = project(&report, acted_on)
        .map_err(|refused| Unqualified::Unreadable(refused.to_string()))?;
    for finding in &found {
        if !selected.all().any(|chosen| chosen.cve == finding.cve) {
            return Err(Unqualified::Unselected {
                cve: finding.cve.as_str().to_string(),
                severity: finding.severity.as_str(),
                acted: acted_on
                    .grades()
                    .map(Severity::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
            });
        }
    }
    Ok(found)
}

fn requirements() -> ContractRequirements {
    ContractRequirements {
        facts: vec![SHARED.to_string()],
        authority: vec![
            EffectAuthority {
                effect: EffectName::shipped(JIRA_ISSUE_FILED),
                minimum: HumanDecisionRequirement::Automatic,
            },
            EffectAuthority {
                effect: EffectName::shipped(fiddle_core::ENSURE_BRANCH_PUBLISHED),
                minimum: HumanDecisionRequirement::Automatic,
            },
            EffectAuthority {
                effect: EffectName::shipped(fiddle_core::ENSURE_PULL_REQUEST),
                minimum: HumanDecisionRequirement::Automatic,
            },
            EffectAuthority {
                effect: EffectName::shipped(ENSURE_PULL_REQUEST_BODY),
                minimum: HumanDecisionRequirement::Automatic,
            },
            EffectAuthority {
                effect: EffectName::shipped(PULL_REQUEST_ANSWERED),
                minimum: HumanDecisionRequirement::Automatic,
            },
        ],
        resources: vec![],
        acceptance: format!("{ACCEPTANCE}; {PUBLISHED}"),
    }
}

#[derive(Capability)]
#[capability(id = "fiddle.cve", version = 1, input = CveRequest, output = Repaired)]
pub struct Mitigate {
    model: String,
}

impl Mitigate {
    pub fn new(model: &str) -> Mitigate {
        Mitigate {
            model: model.to_string(),
        }
    }

    fn requirements() -> ContractRequirements {
        requirements()
    }

    fn compose(&self, input: CveRequest) -> Result<Plan<Repaired>, PlanError> {
        let found =
            locate(&input).map_err(|refused| PlanError::BoundaryInput(refused.to_string()))?;
        Ok(Plan::new(
            found.iter().map(Finding::of).collect::<Vec<_>>(),
            step(
                REPAIR,
                Repair {
                    model: self.model.clone(),
                },
            )?,
        ))
    }
}

struct Repair {
    model: String,
}

impl PureStep for Repair {
    type Input = Vec<Finding>;
    type Output = Repaired;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![SHARED.to_string()],
            authority: vec![],
            resources: vec![],
            acceptance: ACCEPTANCE.to_string(),
        }
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: self.model.clone(),
            reasoning: "none".to_string(),
            prompt: PRODUCER_PROMPT.to_string(),
            tools: Offer::Repair
                .abilities(false)
                .into_iter()
                .map(|ability| ability.name().to_string())
                .collect(),
            guides: vec![],
            context_policy: "bounded".to_string(),
            feedback: "final_gate".to_string(),
        })
    }

    fn run(&self, _input: Vec<Finding>) -> Result<Repaired, StepFailure> {
        Err(StepFailure(
            "the repair edits a workspace cut from the approved base or the shared head, so it \
             runs only through its editor and sent no request"
                .to_string(),
        ))
    }
}

pub const PILOT_GUIDE: &str = "go-module-repair";
pub const PILOT_SENSOR: &str = "acceptance";
pub const PILOT_MODEL: &str = "claude-sonnet-5-5";
pub const PILOT_REASONING: &str = "medium";

pub fn pilot_profiles(acceptance: DefinitionDigest) -> (Approval, Vec<AgentProfile>) {
    let tools = Offer::Repair.abilities(true);
    let approval = Approval {
        tools: tools.clone(),
        sensors: vec![Sensor {
            name: PILOT_SENSOR.to_string(),
            clauses: vec![ACCEPTANCE.to_string()],
            check: Check {
                program: "sh".to_string(),
                args: vec![ORACLE_CHECK.to_string()],
                success: Success::ExitZero,
            },
        }],
        acceptance,
        repairs: 1,
    };
    let minimal = AgentProfile {
        id: AgentProfileId("minimal".to_string()),
        model: PILOT_MODEL.to_string(),
        reasoning: PILOT_REASONING.to_string(),
        guides: vec![],
        context_policy: "bounded".to_string(),
        feedback: DevelopmentFeedback::FinalGate,
        tools,
        sensors: vec![],
        repairs: 0,
        acceptance,
    };
    let guided = AgentProfile {
        id: AgentProfileId("guided".to_string()),
        guides: vec![PILOT_GUIDE.to_string()],
        ..minimal.clone()
    };
    let on_demand = AgentProfile {
        id: AgentProfileId("guided-on-demand".to_string()),
        feedback: DevelopmentFeedback::OnDemand,
        sensors: vec![PILOT_SENSOR.to_string()],
        ..guided.clone()
    };
    let on_failure = AgentProfile {
        id: AgentProfileId("guided-on-failure".to_string()),
        feedback: DevelopmentFeedback::OnFailure,
        repairs: 1,
        ..guided.clone()
    };
    (approval, vec![minimal, guided, on_demand, on_failure])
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

pub struct SharedSource {
    pub gh: GhCli,
    pub account: Option<String>,
    pub attempt_bound: u32,
    pub repo: String,
    pub work: WorkKey,
    pub requirements: String,
    pub record: Option<SharedRecord>,
}

pub struct SharedRecord {
    pub repository: PathBuf,
    pub remote: String,
    pub namespace: String,
    pub git: GitCli,
}

fn direction(kind: &str, id: &str, body: &str, authorized: bool) -> Directed {
    let digest = Digest::of_fields(DIRECTION, &[kind.as_bytes(), body.as_bytes()]);
    Directed {
        id: format!("{SHARED}:{kind}/{id}/{digest}"),
        authorized,
    }
}

impl SharedSource {
    fn unavailable(&self, reason: String) -> Unavailable {
        Unavailable {
            fact: SHARED.to_string(),
            reason,
            directs: true,
        }
    }

    async fn head(
        &self,
        number: u64,
        duplicates: Vec<u64>,
        cancel: &CancellationToken,
    ) -> Result<SharedHead, Unavailable> {
        let unread = || self.unavailable(format!("pull request #{number} could not be read"));
        let answered = self
            .gh
            .api(
                "GET",
                &format!("/repos/{}/pulls/{number}", self.repo),
                None,
                cancel,
            )
            .await
            .map_err(|_| unread())?;
        let text = |value: &Value| value.as_str().map(str::to_string).ok_or_else(unread);
        let pull = &answered.body;
        let body = pull["body"].as_str().unwrap_or_default().to_string();
        Ok(SharedHead {
            number,
            branch: text(&pull["head"]["ref"])?,
            head_sha: text(&pull["head"]["sha"])?,
            base: text(&pull["base"]["ref"])?,
            title: text(&pull["title"])?,
            attempts: attempts::read(&body).ok(),
            body,
            draft: pull["draft"].as_bool().unwrap_or(false),
            duplicates,
        })
    }

    async fn retained(
        &self,
        generation: GenerationId,
        cancel: &CancellationToken,
    ) -> Result<Vec<CheckedOutput>, Unavailable> {
        let Some(record) = &self.record else {
            return Ok(vec![]);
        };
        let unread = |_| self.unavailable("the retained CVE work could not be read".to_string());
        let authority = RecordAuthority::open(
            &record.repository,
            &record.remote,
            &record.namespace,
            self.work.clone(),
            record.git.clone(),
            cancel,
        )
        .await
        .map_err(unread)?;
        let Some(peeked) = authority.peek(cancel).await.map_err(unread)? else {
            return Ok(vec![]);
        };
        Ok(peeked
            .outputs
            .into_iter()
            .filter(|checked| {
                checked.invalid.is_none()
                    && checked.binding.key.generation == generation
                    && checked.binding.key.node.as_str() == REPAIR
            })
            .collect())
    }

    fn repaired(&self, checked: &CheckedOutput) -> Result<Repaired, Unavailable> {
        let output = checked.output.clone().ok_or_else(|| {
            self.unavailable("the retained CVE repair has no readable output".to_string())
        })?;
        serde_json::from_value(output)
            .map_err(|_| self.unavailable("the retained CVE repair is malformed".to_string()))
    }

    fn extended(
        &self,
        retained: &[CheckedOutput],
        head: &mut SharedHead,
    ) -> Result<bool, Unavailable> {
        let Some(pushed) = retained.iter().find(|checked| {
            checked.binding.artifacts.iter().any(|artifact| {
                artifact.kind == ArtifactKind::Candidate
                    && artifact.object.as_str() == head.head_sha
            })
        }) else {
            return Ok(false);
        };
        let Repaired::Finished(mitigation) = self.repaired(pushed)? else {
            return Ok(false);
        };
        let publishing = mitigation.publishing;
        if publishing.branch != head.branch {
            return Ok(false);
        }
        let Some(parent) = publishing.extends else {
            return Ok(true);
        };
        head.head_sha = parent;
        if head.body == publishing.described {
            head.body = publishing.body;
            head.attempts = attempts::read(&head.body).ok();
        }
        Ok(false)
    }

    fn recounted(
        &self,
        retained: &[CheckedOutput],
        head: &SharedHead,
    ) -> Result<SharedHead, Unavailable> {
        for checked in retained {
            if let Some(counted) = self.repaired(checked)?.counted().filter(|counted| {
                counted.pull_request == head.number
                    && counted.head == head.head_sha
                    && counted.body == head.body
            }) {
                return Ok(SharedHead {
                    body: counted.held.clone(),
                    attempts: attempts::read(&counted.held).ok(),
                    ..head.clone()
                });
            }
        }
        Ok(head.clone())
    }

    fn uncounted(
        &self,
        retained: &[CheckedOutput],
        work: SharedWork,
    ) -> Result<SharedWork, Unavailable> {
        let Some(head) = &work.pull_request else {
            return Ok(work);
        };
        for checked in retained {
            let repaired = self.repaired(checked)?;
            let Some(counted) = repaired
                .counted()
                .filter(|counted| counted.pull_request == head.number && counted.body == head.body)
            else {
                continue;
            };
            let mut held = work.clone();
            if let Some(head) = held.pull_request.as_mut() {
                head.body = counted.held.clone();
                head.attempts = attempts::read(&head.body).ok();
            }
            let rebound = bound(NO_SHARED_WORK, &held, vec![])
                .map_err(|reason| self.unavailable(reason))?
                .binding;
            let same = checked
                .binding
                .facts
                .iter()
                .filter(|fact| fact.source == SHARED)
                .any(|fact| fact.retains(&rebound).unwrap_or(false));
            if same {
                return Ok(held);
            }
        }
        Ok(work)
    }
}

#[async_trait::async_trait]
impl FactSource for SharedSource {
    fn fact(&self) -> &str {
        SHARED
    }

    fn directs(&self) -> bool {
        true
    }

    async fn observe(&self, cancel: &CancellationToken) -> Result<Observed, Unavailable> {
        let found = find_labelled_pull_request(&self.gh, &self.repo, CVE_LABEL, cancel)
            .await
            .map_err(|_| {
                self.unavailable(format!(
                    "the open pull request labelled `{CVE_LABEL}` could not be looked up"
                ))
            })?;
        let Some(found) = found else {
            return bound(NO_SHARED_WORK, &SharedWork::default(), vec![])
                .map_err(|reason| self.unavailable(reason));
        };
        let number = found.number;
        let mut head = self.head(number, found.duplicates, cancel).await?;
        let unread = |what: &str| {
            self.unavailable(format!(
                "the {what} of pull request #{number} could not be read"
            ))
        };
        let reviews =
            crate::github::read_reviews(&self.gh, &self.repo, number, PULL_REQUEST_PAGES, cancel)
                .await
                .map_err(|_| unread("reviews"))?;
        let conversation = crate::github::read_conversation(
            &self.gh,
            &self.repo,
            number,
            PULL_REQUEST_PAGES,
            cancel,
        )
        .await
        .map_err(|_| unread("conversation"))?;
        let (heard_reviews, heard_conversation) = without_fiddle(
            reviews.clone(),
            conversation.clone(),
            self.account.as_deref(),
        );
        let directions: Vec<Directed> = heard_reviews
            .iter()
            .filter(|review| !review.body.trim().is_empty() && !review.author_kind.is_a_bot())
            .map(|review| {
                direction(
                    "review",
                    &review.id.to_string(),
                    &review.body,
                    speaks(review.author_kind, &review.author_association),
                )
            })
            .chain(
                heard_conversation
                    .iter()
                    .filter(|comment| !comment.author_kind.is_a_bot())
                    .map(|comment| {
                        direction(
                            "comment",
                            &comment.comment.to_string(),
                            &comment.body,
                            speaks(comment.author_kind, &comment.author_association),
                        )
                    }),
            )
            .collect();
        let selected: Vec<&str> = directions
            .iter()
            .filter(|direction| direction.authorized)
            .map(|direction| direction.id.as_str())
            .collect();
        let request = RequestKey::derive(&self.work, &self.requirements, &directions, &selected)
            .map_err(|error| {
                self.unavailable(format!(
                    "the directions of pull request #{number} name no request: {error}"
                ))
            })?;
        let retained = self.retained(GenerationId::of(&request), cancel).await?;
        if self.extended(&retained, &mut head)? {
            return bound(NO_SHARED_WORK, &SharedWork::default(), vec![])
                .map_err(|reason| self.unavailable(reason));
        }
        if self
            .recounted(&retained, &head)?
            .admitted(self.attempt_bound)
            .is_err()
        {
            let revision = head.head_sha.clone();
            let refused = SharedWork {
                pull_request: Some(head),
                ..SharedWork::default()
            };
            return bound(&revision, &refused, directions)
                .map_err(|reason| self.unavailable(reason));
        }
        let latest = reviews
            .iter()
            .filter_map(|review| review.submitted_at.clone())
            .chain(
                conversation
                    .iter()
                    .map(|comment| comment.updated_at.clone()),
            )
            .max()
            .unwrap_or_default();
        let asked_before: Vec<Earlier> =
            already_answered(&reviews, &conversation, self.account.as_deref())
                .into_iter()
                .filter(|it| it.by_fiddle)
                .collect();
        let to_answer = answering(reviews, conversation, self.account.as_deref());
        let read = Direction::read_from(heard_reviews, heard_conversation, &head.head_sha);
        let settlement =
            match observe_genuine_failure(&self.gh, &self.repo, &head.head_sha, cancel).await {
                Observation::Available { value, .. } => value,
                Observation::Unavailable { .. } | Observation::NotApplicable { .. } => {
                    return Err(unread("checks on the head"))
                }
            };
        if settlement.failure.is_none() && !settlement.has_settled() && read.asked.is_empty() {
            return Err(self.unavailable(format!(
                "{} of {} checks on the head of pull request #{number} have not settled; run \
                 again when they settle",
                settlement.pending(),
                settlement.read
            )));
        }
        let work = SharedWork {
            asked: read
                .asked
                .iter()
                .map(|asked| Asked {
                    author: asked.author.clone(),
                    body: asked.body.clone(),
                    blocking: asked.blocking,
                })
                .collect(),
            said: read
                .said
                .iter()
                .map(|said| Said {
                    author: said.author.clone(),
                    body: said.body.clone(),
                    entitled: said.entitled,
                })
                .collect(),
            blamed: settlement
                .failure
                .map(|failure| {
                    failure
                        .blamed
                        .into_iter()
                        .map(|blamed| Blamed {
                            name: blamed.name,
                            details_url: blamed.details_url,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            pull_request: Some(head),
            answering: to_answer.map(Answering::of),
            account: self.account.clone(),
            earlier: match read.is_empty() {
                true => Vec::new(),
                false => asked_before,
            },
        };
        let work = self.uncounted(&retained, work)?;
        let sha = work
            .pull_request
            .as_ref()
            .map(|head| head.head_sha.clone())
            .unwrap_or_default();
        bound(&format!("{sha}@{latest}"), &work, directions)
            .map_err(|reason| self.unavailable(reason))
    }
}

fn bound(revision: &str, work: &SharedWork, directions: Vec<Directed>) -> Result<Observed, String> {
    let content =
        serde_json::to_value(work).map_err(|_| "the shared work does not serialize".to_string())?;
    let bytes = serde_json::to_vec(&content)
        .map_err(|_| "the shared work does not serialize".to_string())?;
    let binding = FactBinding::observe(SHARED, revision, &bytes)
        .map_err(|error| format!("the shared work cannot be bound: {error}"))?;
    Ok(Observed {
        binding,
        content,
        directions,
    })
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RepairError {
    #[error("the boundary input is not a CVE request")]
    Request,

    #[error("{0}")]
    Unqualified(#[from] Unqualified),

    #[error("the repair runs only under an attempt envelope, so it sent no request")]
    Unenveloped,

    #[error("the repair workspace cannot be cut from the edit workspace")]
    Uncut,

    #[error("the repair attempt produced no report: {0}")]
    Unreported(String),

    #[error("the repair workspace could not be used")]
    Workspace,

    #[error("the repair attempt failed before it reported")]
    Failed,

    #[error("the repair attempt did not account for {0}")]
    Unaccounted(String),

    #[error("the repair left `{path}` {reason}")]
    Uncarried { path: String, reason: &'static str },

    #[error("the repair output does not serialize")]
    Unserializable,

    #[error("the body of the pull request cannot carry its attempt count: {0}")]
    Uncounted(String),
}

pub struct CveEditor {
    deployment: Deployment,
    gateway: Gateway,
    shared: SharedWork,
    extends: Option<ObjectId>,
    transcripts: Option<Transcripts>,
}

impl CveEditor {
    pub fn new(
        deployment: Deployment,
        gateway: Gateway,
        shared: SharedWork,
    ) -> Result<CveEditor, String> {
        let extends = shared
            .pull_request
            .as_ref()
            .map(|head| {
                ObjectId::parse(&head.head_sha).map_err(|_| {
                    format!(
                        "the head of pull request #{} is not a commit name",
                        head.number
                    )
                })
            })
            .transpose()?;
        Ok(CveEditor {
            deployment,
            gateway,
            shared,
            extends,
            transcripts: None,
        })
    }

    pub fn recording(mut self, transcripts: Option<Transcripts>) -> CveEditor {
        self.transcripts = transcripts;
        self
    }

    fn approved(&self) -> Approved {
        let deployment = &self.deployment;
        match &self.shared.pull_request {
            Some(head) => Approved::Reuse {
                number: head.number,
                branch: head.branch.clone(),
                head_sha: head.head_sha.clone(),
                base: head.base.clone(),
                duplicates: head.duplicates.clone(),
            },
            None => Approved::Fresh {
                branch: plan(None, &deployment.base, &today_utc())
                    .map(|approved| approved.branch().to_string())
                    .unwrap_or_default(),
                base: deployment.base.clone(),
            },
        }
    }

    fn counted(&self) -> Result<Option<Counted>, RepairError> {
        self.shared
            .pull_request
            .as_ref()
            .map(|head| {
                attempts::write(&head.body, head.attempts.unwrap_or(0) + 1)
                    .map(|body| Counted {
                        repo: self.deployment.repo.clone(),
                        pull_request: head.number,
                        head: head.head_sha.clone(),
                        held: head.body.clone(),
                        body,
                    })
                    .map_err(|refused| RepairError::Uncounted(refused.to_string()))
            })
            .transpose()
    }

    fn publishing(&self, summary: &str, advisories: usize) -> Result<Publishing, RepairError> {
        let deployment = &self.deployment;
        let approved = self.approved();
        let spent = self
            .shared
            .pull_request
            .as_ref()
            .and_then(|head| head.attempts)
            .unwrap_or(0);
        let described = attempts::write(&noted_body(summary, &approved, CVE_LABEL), spent + 1)
            .map_err(|refused| RepairError::Uncounted(refused.to_string()))?;
        Ok(match &self.shared.pull_request {
            Some(head) => Publishing {
                repo: deployment.repo.clone(),
                head_owner: deployment.head_owner.clone(),
                branch: head.branch.clone(),
                base: head.base.clone(),
                title: head.title.clone(),
                body: head.body.clone(),
                described,
                draft: head.draft,
                extends: Some(head.head_sha.clone()),
                pull_request: Some(head.number),
            },
            None => Publishing {
                repo: deployment.repo.clone(),
                head_owner: deployment.head_owner.clone(),
                branch: approved.branch().to_string(),
                base: deployment.base.clone(),
                title: rendered_title(&deployment.title, &deployment.project, advisories),
                body: described.clone(),
                described,
                draft: false,
                extends: None,
                pull_request: None,
            },
        })
    }

    async fn repaired(&self, edit: &Edit<'_>) -> Result<Value, RepairError> {
        let deployment = &self.deployment;
        let request: CveRequest =
            serde_json::from_value(edit.input.clone()).map_err(|_| RepairError::Request)?;
        let findings = qualify(&request, &deployment.severities)?;
        let found: Vec<Finding> = findings.iter().map(Finding::of).collect();
        let account = edit.account.ok_or(RepairError::Unenveloped)?;
        let cancel = edit.workspace.cancel().clone();
        let attempt_root = edit.workspace.root().parent().ok_or(RepairError::Uncut)?;
        let inner = Arc::new(
            Workspace::create_at(
                edit.workspace.root(),
                attempt_root,
                &AttemptId(REPAIR_ATTEMPT.to_string()),
                edit.workspace.cut_from(),
                cancel.clone(),
            )
            .map_err(|_| RepairError::Uncut)?,
        );
        let migration = GroupMigration::new(
            account.model(self.gateway.model.clone()),
            MigrationConfig {
                check: deployment.check.clone(),
                commands: Arc::clone(&deployment.commands),
                command_timeout: deployment.command_timeout,
                budget: deployment.budget.clone(),
                redaction: self.gateway.redaction.clone(),
                transcripts: self.transcripts.clone(),
                cancel,
            },
        )
        .answered_before(self.shared.earlier.clone());
        let said = self.shared.said();
        let attempt = migration
            .migrate(
                &inner,
                &findings,
                self.shared.feedback().as_ref(),
                &Baseline::default(),
                &said,
                &self.shared.asked(),
            )
            .await
            .map_err(|failed| match failed {
                CapabilityError::Agent(agent) => RepairError::Unreported(agent.to_string()),
                CapabilityError::Workspace(_) => RepairError::Workspace,
                _ => RepairError::Failed,
            })?;
        if let Some(breach) = &attempt.undeclared {
            let refused = Repaired::Rejected(Box::new(Refused {
                findings: found,
                reason: format!(
                    "the repair attempt {breach}, and an undeclared change refuses the whole \
                     attempt"
                ),
                tracker: deployment.tracker(),
                counted: self.counted()?,
            }));
            return serde_json::to_value(&refused).map_err(|_| RepairError::Unserializable);
        }
        if let Some(question) = attempt.report.question() {
            let asked = Repaired::NeedsInput(Box::new(Questioned {
                findings: found,
                question: question.to_string(),
                changed_files: attempt
                    .changed
                    .iter()
                    .map(|path| path.as_str().to_string())
                    .collect(),
                answer: self.shared.answer(&deployment.repo, question),
                counted: self.counted()?,
            }));
            return serde_json::to_value(&asked).map_err(|_| RepairError::Unserializable);
        }
        let mut dispositions = Vec::with_capacity(findings.len());
        for (finding, of) in findings.iter().zip(found) {
            let disposed = attempt
                .report
                .findings
                .iter()
                .find(|disposed| disposed.cve.as_str() == finding.cve.as_str())
                .ok_or_else(|| RepairError::Unaccounted(finding.cve.as_str().to_string()))?;
            dispositions.push(Disposition {
                finding: of,
                attempted: disposed.attempted,
                note: disposed.note.clone(),
            });
        }
        let repaired = match dispositions.iter().any(|disposed| disposed.attempted) {
            false => Repaired::NoChange(Box::new(Declined {
                findings: dispositions,
                tracker: deployment.tracker(),
                counted: self.counted()?,
            })),
            true => {
                carried(&inner, edit.workspace)?;
                let summary = attempt.report.summary.clone();
                let changed_files = attempt
                    .changed
                    .iter()
                    .map(|path| path.as_str().to_string())
                    .collect();
                let followed = attempt
                    .report
                    .quoted_from_a_comment
                    .as_deref()
                    .and_then(|sentence| Followed::quoted_in(&said, &self.shared.asked(), sentence))
                    .map(|followed| followed.to_string());
                let advisories = findings.len();
                let declined: Vec<AdvisoryId> = findings
                    .iter()
                    .zip(&dispositions)
                    .filter(|(_, disposed)| !disposed.attempted)
                    .map(|(finding, _)| finding.cve.clone())
                    .collect();
                let status = match declined.is_empty() {
                    true => GroupStatus::Clean,
                    false => GroupStatus::NeedsWork {
                        reason: NeedsWork::Declined(declined),
                    },
                };
                let legacy = summary_of(&[Attempted {
                    findings,
                    status,
                    attempt,
                }]);
                Repaired::Finished(Box::new(Mitigation {
                    publishing: self.publishing(&legacy, advisories)?,
                    findings: dispositions,
                    summary,
                    changed_files,
                    shared_pull_request: self.shared.pull_request.as_ref().map(|head| head.number),
                    followed,
                    tracker: deployment.tracker(),
                    counted: self.counted()?,
                }))
            }
        };
        serde_json::to_value(&repaired).map_err(|_| RepairError::Unserializable)
    }
}

#[async_trait::async_trait]
impl Editor for CveEditor {
    fn debits_account(&self) -> bool {
        true
    }

    fn extends(&self) -> Option<&ObjectId> {
        self.extends.as_ref()
    }

    fn writes_its_rejection(&self) -> bool {
        true
    }

    async fn edit(&self, edit: &Edit<'_>) -> Result<Value, String> {
        self.repaired(edit)
            .await
            .map_err(|refused| refused.to_string())
    }
}

fn carried(from: &Workspace, into: &Workspace) -> Result<(), RepairError> {
    let edits = from.edits().map_err(|_| RepairError::Workspace)?;
    for edit in edits {
        let refused = |reason: &'static str| RepairError::Uncarried {
            path: edit.path.as_str().to_string(),
            reason,
        };
        match &edit.after {
            Content::Text(text) => into
                .write(&edit.path, text)
                .map_err(|_| refused("where the edit workspace cannot write it"))?,
            Content::Absent => removed(into, &edit.path)
                .map_err(|_| refused("removed, and the edit workspace cannot remove it"))?,
            Content::Opaque => {
                return Err(refused(
                    "as a file that is not text, which this route does not carry",
                ))
            }
        }
    }
    Ok(())
}

fn removed(into: &Workspace, path: &WorkspacePath) -> Result<(), std::io::Error> {
    let resolved = into
        .resolve(path)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    match std::fs::remove_file(resolved) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

type BuiltFiling = Result<Box<dyn ClaimedDestination>, EffectError>;

macro_rules! indexed {
    ($($index:literal),*) => {
        static FILING_SEGMENTS: [&str; GROUP_LIMIT] = [$(concat!("filing-", $index)),*];
        static DECLINED_SEGMENTS: [&str; GROUP_LIMIT] = [$(concat!("declined-filing-", $index)),*];
        static REJECTED_SEGMENTS: [&str; GROUP_LIMIT] = [$(concat!("rejected-filing-", $index)),*];
        static FILINGS: [fn(&Delivered<'_>) -> BuiltFiling; GROUP_LIMIT] =
            [$(|delivered| open_filing(delivered, $index)),*];
        static EVERY: [fn(&Value) -> bool; GROUP_LIMIT] = [$(|output| files_every(output, $index)),*];
        static WHEN_MIXED: [fn(&Value) -> bool; GROUP_LIMIT] =
            [$(|output| files_when_mixed(output, $index)),*];
    };
}

indexed!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);

pub fn filed_advisory(segment: &str) -> Option<usize> {
    [&FILING_SEGMENTS, &DECLINED_SEGMENTS, &REJECTED_SEGMENTS]
        .iter()
        .find_map(|segments| segments.iter().position(|named| *named == segment))
}

pub fn open_advisories(output: &Value) -> Option<Vec<Disposition>> {
    match serde_json::from_value::<Repaired>(output.clone()).ok()? {
        Repaired::Finished(mitigation) => Some(mitigation.findings),
        Repaired::NoChange(declined) => Some(declined.findings),
        Repaired::Rejected(refused) => Some(
            refused
                .findings
                .into_iter()
                .map(|finding| Disposition {
                    finding,
                    attempted: true,
                    note: refused.reason.clone(),
                })
                .collect(),
        ),
        Repaired::NeedsInput(_) => None,
    }
}

fn filed_dispositions(output: &Value) -> Option<Vec<Disposition>> {
    let mut filed: Vec<Disposition> = Vec::new();
    for disposed in open_advisories(output)? {
        if !filed
            .iter()
            .any(|held| held.finding.advisory == disposed.finding.advisory)
        {
            filed.push(disposed);
        }
    }
    Some(filed)
}

pub fn filed_advisories(output: &Value) -> Vec<String> {
    filed_dispositions(output)
        .unwrap_or_default()
        .into_iter()
        .map(|disposed| disposed.finding.advisory)
        .collect()
}

fn files_every(output: &Value, index: usize) -> bool {
    filed_dispositions(output).is_some_and(|filed| index < filed.len())
}

fn files_when_mixed(output: &Value, index: usize) -> bool {
    match serde_json::from_value::<Repaired>(output.clone()) {
        Ok(Repaired::Finished(mitigation)) => {
            mitigation
                .findings
                .iter()
                .any(|disposed| !disposed.attempted)
                && files_every(output, index)
        }
        _ => false,
    }
}

fn tracker_of(output: &Value) -> Option<Tracker> {
    match serde_json::from_value::<Repaired>(output.clone()).ok()? {
        Repaired::Finished(mitigation) => Some(mitigation.tracker),
        Repaired::NoChange(declined) => Some(declined.tracker),
        Repaired::Rejected(refused) => Some(refused.tracker),
        Repaired::NeedsInput(_) => None,
    }
}

pub fn open_ticket(output: &Value, index: usize, project: &str) -> Result<TicketProposal, String> {
    let filed = filed_dispositions(output)
        .ok_or_else(|| "the output names no advisory still open".to_string())?;
    let disposed = filed
        .get(index)
        .ok_or_else(|| format!("the output names no advisory at position {index}"))?;
    let tracker =
        tracker_of(output).ok_or_else(|| "the output names no tracker to file into".to_string())?;
    ticket(
        &disposed.finding,
        &disposed.note,
        disposed.attempted,
        Row::UnsafeWithoutDirection,
        &tracker,
        project,
    )
}

fn open_filing(delivered: &Delivered<'_>, index: usize) -> BuiltFiling {
    let proposal = open_ticket(delivered.output, index, delivered.project).map_err(|reason| {
        EffectError::Unbuildable {
            kind: EffectName::shipped(JIRA_ISSUE_FILED),
            reason,
        }
    })?;
    Ok(Box::new(Filing::new(
        proposal,
        delivered.context.clone(),
        delivered.project,
    )))
}

fn filings(
    segments: &'static [&'static str; GROUP_LIMIT],
    guards: &'static [fn(&Value) -> bool; GROUP_LIMIT],
) -> Vec<TailStep<'static>> {
    segments
        .iter()
        .zip(guards)
        .zip(&FILINGS)
        .map(|((segment, when), build)| TailStep {
            segment,
            kind: EffectName::shipped(JIRA_ISSUE_FILED),
            delivery: DeliveryClass::Claimed,
            effect: TailEffect::Guarded { when, build },
        })
        .collect()
}

pub fn tail() -> Vec<TailStep<'static>> {
    let mut steps = publication::forge_tail::<Published>();
    steps.push(TailStep {
        segment: BODY_SEGMENT,
        kind: EffectName::shipped(ENSURE_PULL_REQUEST_BODY),
        delivery: DeliveryClass::Claimed,
        effect: TailEffect::Claimed(&describing),
    });
    steps.extend(filings(&FILING_SEGMENTS, &WHEN_MIXED));
    steps
}

struct Published;

impl Publishes for Published {
    fn publication(delivered: &Delivered<'_>) -> Result<Publication, String> {
        let mitigation = finished(delivered.output)?;
        let publishing = mitigation.publishing;
        Ok(Publication {
            repo: publishing.repo,
            head_owner: publishing.head_owner,
            branch: publishing.branch,
            base: publishing.base,
            title: publishing.title,
            body: publishing.body,
            draft: publishing.draft,
            labels: vec![CVE_LABEL.to_string()],
            extends: publishing.extends,
            ticket: None,
        })
    }
}

fn finished(output: &Value) -> Result<Mitigation, String> {
    match serde_json::from_value::<Repaired>(output.clone()) {
        Ok(Repaired::Finished(mitigation)) => Ok(*mitigation),
        Ok(Repaired::NoChange(_) | Repaired::NeedsInput(_) | Repaired::Rejected(_)) | Err(_) => {
            Err(
                "the accepted output is not a finished mitigation, so it names nothing to publish"
                    .to_string(),
            )
        }
    }
}

fn severity(finding: &Finding) -> Result<Severity, String> {
    serde_json::from_value::<Severity>(Value::String(finding.severity.clone()))
        .map_err(|_| "the output names a grade this build cannot rank".to_string())
}

pub fn verdict_of(
    finding: &Finding,
    note: &str,
    attempted: bool,
    row: Row,
) -> Result<Verdict, String> {
    Ok(Verdict {
        cve: AdvisoryId::parse(&finding.advisory)
            .map_err(|_| "the output names no advisory".to_string())?,
        package: finding.package.clone(),
        rationale: format!(
            "{} in {}, {} to {}: {note}",
            finding.advisory,
            finding.package,
            finding.current,
            finding
                .fixed_version
                .as_deref()
                .unwrap_or("no published fix"),
        ),
        severity: severity(finding)?,
        verdict: Judgement::NeedsWork,
        legacy_label: row.legacy_label(),
        disposed: Some(Disposed {
            attempted,
            note: note.to_string(),
        }),
    })
}

fn ticket(
    finding: &Finding,
    note: &str,
    attempted: bool,
    row: Row,
    tracker: &Tracker,
    project: &str,
) -> Result<TicketProposal, String> {
    let verdict = verdict_of(finding, note, attempted, row)?;
    let filing = TicketFiling {
        project_key: tracker.project_key.clone(),
        issue_type: tracker.issue_type.clone(),
        ledger_issue: tracker.ledger_issue.clone(),
    };
    ticket_proposals(
        std::slice::from_ref(&verdict),
        &filing.over(project, LEGACY_REFERENCE),
    )
    .into_iter()
    .next()
    .ok_or_else(|| "the output proposes no ticket".to_string())
}

pub fn declined_tail(shared: &SharedWork) -> Vec<TailStep<'static>> {
    let mut steps = filings(&DECLINED_SEGMENTS, &EVERY);
    steps.extend(counted_tail(shared, DECLINED_COUNT));
    steps
}

pub fn rejected_tail(shared: &SharedWork) -> Vec<TailStep<'static>> {
    let mut steps = filings(&REJECTED_SEGMENTS, &EVERY);
    steps.extend(counted_tail(shared, REJECTED_COUNT));
    steps
}

pub fn needs_input_tail(shared: &SharedWork) -> Vec<TailStep<'static>> {
    let mut steps = counted_tail(shared, ASKED_COUNT);
    if shared.pull_request.is_some() && shared.answering.is_some() {
        steps.push(TailStep {
            segment: ASKED_SEGMENT,
            kind: EffectName::shipped(PULL_REQUEST_ANSWERED),
            delivery: DeliveryClass::Claimed,
            effect: TailEffect::Claimed(&asking),
        });
    }
    steps
}

fn asking(delivered: &Delivered<'_>) -> Result<Box<dyn ClaimedDestination>, EffectError> {
    let unbuilt = |reason: &str| EffectError::Unbuildable {
        kind: EffectName::shipped(PULL_REQUEST_ANSWERED),
        reason: reason.to_string(),
    };
    let Repaired::NeedsInput(questioned) =
        serde_json::from_value::<Repaired>(delivered.output.clone())
            .map_err(|_| unbuilt("the output is not a CVE disposition"))?
    else {
        return Err(unbuilt("the output asks no question"));
    };
    let answer = questioned
        .answer
        .ok_or_else(|| unbuilt("the output names no pull request to ask on"))?;
    Ok(Box::new(Asking {
        operation: AnswerPullRequest::new(answer.repo, answer.pull_request, answer.body)?
            .written_as(answer.account),
        context: delivered.context.clone(),
    }))
}

pub struct Asking {
    operation: AnswerPullRequest,
    context: EffectContext,
}

impl Asking {
    fn operation(&self) -> AnswerPullRequest {
        self.operation.clone()
    }
}

fn comment(answered: AnsweredComment) -> String {
    format!("comment/{}", answered.comment)
}

#[async_trait::async_trait]
impl ClaimedDestination for Asking {
    fn barrier(&self) -> Barrier {
        Barrier::Unbarred
    }

    fn resource(&self) -> String {
        self.operation().target()
    }

    fn payload(&self) -> String {
        self.operation().payload()
    }

    async fn dispatch(&self, grant: &Grant<ByClaim>) -> Delivery {
        dispatched(grant, || self.operation(), &self.context, comment).await
    }

    async fn inspect(&self, _grant: &GrantView<'_>) -> Inspection {
        inspected(self.operation(), &self.context, comment).await
    }
}

fn counted_tail(shared: &SharedWork, segment: &'static str) -> Vec<TailStep<'static>> {
    shared
        .pull_request
        .iter()
        .map(|_| TailStep {
            segment,
            kind: EffectName::shipped(ENSURE_PULL_REQUEST_BODY),
            delivery: DeliveryClass::Claimed,
            effect: TailEffect::Claimed(&counting),
        })
        .collect()
}

fn counting(delivered: &Delivered<'_>) -> Result<Box<dyn ClaimedDestination>, EffectError> {
    let unbuilt = |reason: &str| EffectError::Unbuildable {
        kind: EffectName::shipped(ENSURE_PULL_REQUEST_BODY),
        reason: reason.to_string(),
    };
    let repaired = serde_json::from_value::<Repaired>(delivered.output.clone())
        .map_err(|_| unbuilt("the output is not a CVE disposition"))?;
    let counted = repaired
        .counted()
        .cloned()
        .ok_or_else(|| unbuilt("the output names no shared pull request to count against"))?;
    Ok(Box::new(Describing::new(
        counted.repo,
        counted.pull_request,
        counted.body,
        delivered,
    )))
}

async fn dispatched<O, F, R>(
    grant: &Grant<ByClaim>,
    build: F,
    context: &EffectContext,
    receipt: R,
) -> Delivery
where
    O: IntegrationOperation,
    F: Fn() -> O,
    R: Fn(O::State) -> String,
{
    let authorized = match grant.authorize(build()) {
        Ok(authorized) => authorized,
        Err(refused) => {
            return Delivery::NotSent {
                proof: refused.to_string(),
            }
        }
    };
    let operation = build();
    if let Err(error) = operation.apply(context, &authorized).await {
        return match error.outcome(EffectPhase::Apply) {
            EffectOutcome::NotCommitted => Delivery::NotSent {
                proof: error.to_string(),
            },
            EffectOutcome::Committed | EffectOutcome::Unknown => Delivery::Unknown {
                reason: error.to_string(),
            },
        };
    }
    match operation.inspect(context).await {
        Ok(Some(state)) => Delivery::Delivered {
            receipt: receipt(state),
        },
        Ok(None) => Delivery::Unknown {
            reason: "the destination took the write and does not show its result yet".to_string(),
        },
        Err(error) => Delivery::Unknown {
            reason: format!("the destination took the write and could not be read: {error}"),
        },
    }
}

async fn inspected<O, R>(operation: O, context: &EffectContext, receipt: R) -> Inspection
where
    O: IntegrationOperation,
    R: Fn(O::State) -> String,
{
    read(operation.inspect(context).await, receipt)
}

fn read<S, E: std::fmt::Display>(
    inspected: Result<Option<S>, E>,
    receipt: impl Fn(S) -> String,
) -> Inspection {
    match inspected {
        Ok(Some(state)) => Inspection::Committed {
            receipt: receipt(state),
        },
        Ok(None) => Inspection::Unresolved {
            reason: "the destination does not show the write, and that does not prove it never \
                     landed"
                .to_string(),
        },
        Err(error) => Inspection::Unresolved {
            reason: format!("the destination could not be read: {error}"),
        },
    }
}

fn identity_of<O: IntegrationOperation>(operation: &O, project: &str) -> LegacyIdentity {
    LegacyIdentity {
        project: project.to_string(),
        invocation_ref: LEGACY_REFERENCE.to_string(),
        effect: operation.kind(),
        target: operation.target(),
    }
}

pub struct Filing {
    proposal: TicketProposal,
    context: EffectContext,
    identity: LegacyIdentity,
}

impl Filing {
    pub fn new(proposal: TicketProposal, context: EffectContext, project: &str) -> Filing {
        Filing {
            identity: identity_of(&proposal.operation(), project),
            proposal,
            context,
        }
    }
}

fn issue_key(issue: FiledIssue) -> String {
    issue.key
}

#[async_trait::async_trait]
impl ClaimedDestination for Filing {
    fn barrier(&self) -> Barrier {
        Barrier::Unbarred
    }

    fn resource(&self) -> String {
        self.proposal.operation().target()
    }

    fn payload(&self) -> String {
        self.proposal.operation().payload()
    }

    async fn dispatch(&self, grant: &Grant<ByClaim>) -> Delivery {
        dispatched(
            grant,
            || self.proposal.operation(),
            &self.context,
            issue_key,
        )
        .await
    }

    async fn inspect(&self, _grant: &GrantView<'_>) -> Inspection {
        match self.proposal.operation().inspect(&self.context).await {
            Err(JiraError::Claimed {
                anchor,
                marker,
                claimed_at_ms: Some(claimed_at_ms),
            }) => Inspection::NotSent {
                barred: ArrivalBarred::Unindexed {
                    claimed_at_ms,
                    bound_ms: UNINDEXED_BOUND_MS,
                },
                proof: format!(
                    "the ledger issue `{anchor}` holds a claim for `{marker}`, and no issue \
                     carrying that marker can be read"
                ),
            },
            other => read(other, issue_key),
        }
    }

    fn legacy(&self) -> Option<Legacy<'_>> {
        Some(Legacy {
            identity: self.identity.clone(),
            postcondition: FILED.to_string(),
            head: String::new(),
            approval: None,
            facts: self,
        })
    }
}

fn described(description: &Value) -> String {
    description["content"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|block| block["content"].as_array().into_iter().flatten())
        .filter_map(|inline| inline["text"].as_str())
        .collect()
}

fn held_label(labels: &Value, marker: &str) -> String {
    let mut others: Vec<&str> = labels
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|label| *label != marker)
        .collect();
    others.sort_unstable();
    others.join(",")
}

#[async_trait::async_trait]
impl DestinationFacts for Filing {
    async fn held(&self, identity: &LegacyIdentity) -> Result<Vec<Held>, Fault> {
        let operation = self.proposal.operation();
        let marker = operation.marker().to_string();
        let jira = self.context.jira_client().map_err(|_| Fault::Unreachable)?;
        let jql = format!(
            "project = {} AND labels = {marker}",
            self.proposal.project_key()
        );
        let answered = jira
            .api(
                "GET",
                &format!(
                    "/rest/api/3/search/jql?jql={}&fields=summary,labels,description",
                    encode(&jql)
                ),
                None,
                &self.context.cancel,
            )
            .await
            .map_err(|_| Fault::Unreachable)?;
        if !(200..300).contains(&answered.status) {
            return Err(Fault::Rejected {
                status: answered.status,
            });
        }
        let issues = answered.body["issues"]
            .as_array()
            .ok_or(Fault::Unreadable)?;
        issues
            .iter()
            .map(|issue| {
                let key = issue["key"].as_str().ok_or(Fault::Unreadable)?;
                let fields = &issue["fields"];
                let summary = fields["summary"].as_str().unwrap_or_default();
                let read = summary.split_once(": ").and_then(|(severity, rest)| {
                    rest.split_once(" in ")
                        .map(|(cve, package)| (severity, cve, package))
                });
                let payload = match read {
                    Some((severity, cve, package)) => FileVerdict::new(
                        cve.to_string(),
                        severity.to_string(),
                        package.to_string(),
                        described(&fields["description"]),
                        held_label(&fields["labels"], &marker),
                        self.proposal.project_key().to_string(),
                        String::new(),
                        self.proposal.ledger_issue().to_string(),
                        marker.clone(),
                    )
                    .payload(),
                    None => summary.to_string(),
                };
                Ok(Held {
                    resource: identity.target.clone(),
                    payload,
                    state: FILED.to_string(),
                    reference: ShortRef::parse(key).map_err(|_| Fault::Unreadable)?,
                })
            })
            .collect()
    }
}

fn describing(delivered: &Delivered<'_>) -> Result<Box<dyn ClaimedDestination>, EffectError> {
    let unbuilt = |reason: &str| EffectError::Unbuildable {
        kind: EffectName::shipped(ENSURE_PULL_REQUEST_BODY),
        reason: reason.to_string(),
    };
    let publishing = finished(delivered.output)
        .map_err(|reason| unbuilt(&reason))?
        .publishing;
    let number = match publishing.pull_request {
        Some(number) => number,
        None => delivered
            .receipt(publication::PULL_REQUEST_SEGMENT)
            .and_then(|receipt| receipt["receipt"].as_str())
            .and_then(|receipt| receipt.strip_prefix(PULL_PREFIX))
            .and_then(|number| number.parse().ok())
            .ok_or_else(|| {
                unbuilt("no earlier step of this tail names the pull request it opened")
            })?,
    };
    Ok(Box::new(Describing::new(
        publishing.repo,
        number,
        publishing.described,
        delivered,
    )))
}

pub struct Describing {
    repo: String,
    number: u64,
    body: String,
    context: EffectContext,
    identity: LegacyIdentity,
}

impl Describing {
    fn new(repo: String, number: u64, body: String, delivered: &Delivered<'_>) -> Describing {
        let operation = EnsurePullRequestBody::new(repo.clone(), number, body.clone());
        Describing {
            identity: identity_of(&operation, delivered.project),
            repo,
            number,
            body,
            context: delivered.context.clone(),
        }
    }

    fn operation(&self) -> EnsurePullRequestBody {
        EnsurePullRequestBody::new(self.repo.clone(), self.number, self.body.clone())
    }

    fn receipt(&self) -> String {
        format!("{PULL_PREFIX}{}", self.number)
    }
}

#[async_trait::async_trait]
impl ClaimedDestination for Describing {
    fn barrier(&self) -> Barrier {
        Barrier::Unbarred
    }

    fn resource(&self) -> String {
        self.operation().target()
    }

    fn payload(&self) -> String {
        self.operation().payload()
    }

    async fn dispatch(&self, grant: &Grant<ByClaim>) -> Delivery {
        dispatched(
            grant,
            || self.operation(),
            &self.context,
            |_| self.receipt(),
        )
        .await
    }

    async fn inspect(&self, _grant: &GrantView<'_>) -> Inspection {
        inspected(self.operation(), &self.context, |_| self.receipt()).await
    }

    fn legacy(&self) -> Option<Legacy<'_>> {
        Some(Legacy {
            identity: self.identity.clone(),
            postcondition: DESCRIBED.to_string(),
            head: String::new(),
            approval: None,
            facts: self,
        })
    }
}

#[async_trait::async_trait]
impl DestinationFacts for Describing {
    async fn held(&self, identity: &LegacyIdentity) -> Result<Vec<Held>, Fault> {
        let held = read_pull_request_body(&self.context, &self.repo, self.number)
            .await
            .map_err(|_| Fault::Unreachable)?;
        match held == self.body {
            false => Ok(vec![]),
            true => Ok(vec![Held {
                resource: identity.target.clone(),
                payload: self.operation().payload(),
                state: DESCRIBED.to_string(),
                reference: ShortRef::parse(&self.receipt()).map_err(|_| Fault::Unreadable)?,
            }]),
        }
    }
}

pub async fn fetched_head(
    git: &GitCli,
    repository: &std::path::Path,
    shared: &SharedWork,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let Some(head) = &shared.pull_request else {
        return Ok(());
    };
    git.fetch(repository, &head.branch, cancel)
        .await
        .map_err(|_| {
            format!(
                "the head of pull request #{} could not be fetched into the record repository",
                head.number
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shared_work_written_before_answering_and_account_keeps_its_digest() {
        let head = SharedHead {
            number: 41,
            branch: "security/cve-remediation-2026-10-01".to_string(),
            head_sha: "a1b2".to_string(),
            base: "main".to_string(),
            title: "icecube: dependency advisories".to_string(),
            body: "Attempts: 3".to_string(),
            draft: false,
            attempts: Some(3),
            duplicates: vec![],
        };
        let refused = SharedWork {
            pull_request: Some(head.clone()),
            ..SharedWork::default()
        };
        let before = |pull_request: Value| json!({"pull_request": pull_request, "asked": [], "said": [], "blamed": []});
        let held = |written: &Value| {
            FactBinding::observe(SHARED, "a1b2", &serde_json::to_vec(written).unwrap()).unwrap()
        };
        for (work, written) in [
            (SharedWork::default(), before(Value::Null)),
            (refused, before(serde_json::to_value(&head).unwrap())),
        ] {
            let now = bound("a1b2", &work, vec![]).unwrap().binding;
            assert!(
                held(&written).retains(&now).unwrap(),
                "a record written before the two fields existed keeps its digest: {written}"
            );
            assert_eq!(SharedWork::read(&written), Ok(work));
        }
        let accounted = SharedWork {
            account: Some("fiddle-deploy".to_string()),
            ..SharedWork::default()
        };
        let now = bound("a1b2", &accounted, vec![]).unwrap().binding;
        assert!(
            !held(&before(Value::Null)).retains(&now).unwrap(),
            "a configured account is new content, so it binds a new digest"
        );
    }

    fn scan(state: &str) -> Value {
        json!({
            "status": {"state": state},
            "result": {
                "libraries": [{
                    "name": "example.com/lib",
                    "version": "v1.2.3",
                    "vulnerabilities": [
                        {"name": "CVE-2026-1111", "severity": "HIGH", "fixedVersion": "v1.2.4"},
                        {"name": "CVE-2026-2222", "severity": "LOW", "fixedVersion": "v1.2.9"},
                        {"name": "CVE-2026-3333", "severity": "LOW", "hasExploit": true},
                    ],
                }],
                "osPackages": [],
            },
        })
    }

    fn asked(advisory: &str, state: &str) -> Result<ProjectedFinding, Unqualified> {
        qualify(
            &CveRequest {
                scan: scan(state),
                advisory: Some(advisory.to_string()),
                advisories: Vec::new(),
            },
            &Severities::default(),
        )
        .map(|mut found| found.remove(0))
    }

    #[test]
    fn qualification_admits_only_the_advisories_the_deployment_acts_on() {
        assert_eq!(
            asked("cve-2026-1111", "SUCCESS").map(|found| found.package),
            Ok("example.com/lib".to_string())
        );
        assert_eq!(
            asked("CVE-2026-3333", "SUCCESS").map(|found| found.cve.as_str().to_string()),
            Ok("CVE-2026-3333".to_string())
        );
        assert_eq!(
            asked("CVE-2026-2222", "SUCCESS"),
            Err(Unqualified::Unselected {
                cve: "CVE-2026-2222".to_string(),
                severity: "LOW",
                acted: "CRITICAL, HIGH".to_string(),
            })
        );
        assert_eq!(
            asked("CVE-2026-9999", "SUCCESS"),
            Err(Unqualified::Unreported("CVE-2026-9999".to_string()))
        );
        assert_eq!(
            asked("CVE-2026-1111", "FAILED"),
            Err(Unqualified::Unfinished)
        );
        assert_eq!(
            asked(" ", "SUCCESS"),
            Err(Unqualified::Unnamed(" ".to_string()))
        );
    }

    fn finding() -> Finding {
        Finding {
            advisory: "CVE-2026-1111".to_string(),
            package: "example.com/lib".to_string(),
            current: "v1.2.3".to_string(),
            fixed_version: Some("v1.2.4".to_string()),
            severity: "HIGH".to_string(),
        }
    }

    fn tracker() -> Tracker {
        Tracker {
            project_key: "SEC".to_string(),
            issue_type: "Task".to_string(),
            ledger_issue: "SEC-1".to_string(),
        }
    }

    fn marker() -> String {
        format!(
            "fiddle-cve-{}",
            fiddle_core::effect_id("icecube", "cve", JIRA_ISSUE_FILED, "SEC/CVE-2026-1111").0
        )
    }

    #[test]
    fn a_declined_advisory_files_as_upstream_blocked_under_the_legacy_marker() {
        let declined = Repaired::NoChange(Box::new(Declined {
            findings: vec![Disposition {
                finding: finding(),
                attempted: false,
                note: "no release carries the fix".to_string(),
            }],
            tracker: tracker(),
            counted: None,
        }));
        let output = serde_json::to_value(&declined).unwrap();
        let filed = open_ticket(&output, 0, "icecube").unwrap().operation();
        assert_eq!(filed.marker(), marker());
        assert_eq!(
            IntegrationOperation::target(&filed),
            format!("SEC/{}", marker())
        );
        let payload: Value = serde_json::from_str(&IntegrationOperation::payload(&filed)).unwrap();
        assert_eq!(payload["label"], json!("cve-upstream-blocked"));
        assert_eq!(payload["cve"], json!("CVE-2026-1111"));
    }

    fn shared(branch: &str, attempts: Option<u32>) -> SharedWork {
        SharedWork {
            pull_request: Some(SharedHead {
                number: 41,
                branch: branch.to_string(),
                head_sha: "4d1c0a5b6e7f8091a2b3c4d5e6f708192a3b4c5d".to_string(),
                base: "main".to_string(),
                title: "Mitigate advisories".to_string(),
                body: String::new(),
                draft: false,
                attempts,
                duplicates: vec![],
            }),
            blamed: vec![Blamed {
                name: "integration-build".to_string(),
                details_url: None,
            }],
            ..SharedWork::default()
        }
    }

    #[test]
    fn a_shared_head_outside_the_prefix_or_past_its_attempts_is_refused() {
        let under = "security/cve-remediation-2026-10-01";
        let refuses = |work: SharedWork, said: &str| {
            work.admitted(3)
                .is_err_and(|refused| refused.stated.contains(said))
        };
        assert_eq!(shared(under, Some(2)).admitted(3), Ok(()));
        assert_eq!(SharedWork::default().admitted(3), Ok(()));
        assert!(refuses(shared("feature/cve", Some(0)), "security/"));
        assert!(refuses(shared(under, Some(3)), "3 of its 3 attempts"));
        assert!(refuses(shared(under, None), "no readable attempt count"));
    }

    #[test]
    fn a_shared_head_whose_checks_blame_nothing_is_attempted_only_when_asked() {
        let under = "security/cve-remediation-2026-10-01";
        let passing = SharedWork {
            blamed: vec![],
            ..shared(under, Some(1))
        };
        assert!(passing
            .admitted(3)
            .is_err_and(|refused| refused.stated.contains("blame nothing")));
        let asked = SharedWork {
            asked: vec![Asked {
                author: "a-reviewer".to_string(),
                body: "pin the toolchain line".to_string(),
                blocking: true,
            }],
            ..passing
        };
        assert_eq!(asked.admitted(3), Ok(()));
    }

    #[test]
    fn two_comments_with_one_text_are_two_directions() {
        let first = direction("comment", "5001", "the same words", true);
        let second = direction("comment", "5006", "the same words", true);
        assert_ne!(first.id, second.id);
        assert!(first.id.starts_with("cve.shared:comment/5001/"));
    }

    #[test]
    fn a_held_label_is_read_whatever_the_order_of_the_labels() {
        let read = |labels: Value| held_label(&labels, "fiddle-cve-1");
        assert_eq!(
            read(json!(["cve-needs-work", "fiddle-cve-1"])),
            "cve-needs-work"
        );
        assert_eq!(
            read(json!(["fiddle-cve-1", "cve-needs-work"])),
            "cve-needs-work"
        );
        assert_eq!(read(json!(["b", "fiddle-cve-1", "a"])), "a,b");
        let description = json!({
            "type": "doc",
            "version": 1,
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "the reason"}]}],
        });
        assert_eq!(described(&description), "the reason");
    }
}
