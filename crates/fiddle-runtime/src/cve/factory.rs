use std::sync::Arc;
use std::time::Duration;

use fiddle_core::{
    AdvisoryId, AttemptId, EffectName, HumanDecisionRequirement, Observation, ProducerProfile,
    ProjectedFinding, Severities, Severity, JIRA_ISSUE_FILED,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agent::{AgentBudget, Offer};
use crate::capability::cve::{plan, today_utc, Approved, Followed, GroupMigration, CVE_LABEL};
use crate::capability::{CapabilityError, Direction, MigrationConfig};
use crate::cve::project::project;
use crate::cve::verdict::{ticket_proposals, Disposed, Judgement, Row, TicketFiling, Verdict};
use crate::effect::{DynEffect, EffectError};
use crate::evaluate::{Baseline, Check, Success};
use crate::factory::evaluation::{SemanticReview, Validator};
use crate::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use crate::factory::registry::{Capability, ContractRequirements, EffectAuthority};
use crate::factory::runner::{Delivered, DeliveryClass, Edit, TailEffect, TailStep};
use crate::gateway::Gateway;
use crate::github::{find_labelled_pull_request, observe_genuine_failure, GenuineFailure, GhCli};
use crate::jira::file_verdict::FileVerdict;
use crate::scanner::ScanReport;
use crate::workspace::{Content, DeclaredCommand, Workspace, WorkspaceCommand, WorkspacePath};

pub const MITIGATE: &str = "fiddle.cve";

pub const LEGACY_REFERENCE: &str = "cve";

pub const ORACLE_ROOT: &str = "fiddle/acceptance";

pub const ORACLE_CHECK: &str = "fiddle/acceptance/cve.sh";

pub const FILING_SEGMENT: &str = "cve-filing";

pub const REPAIR: &str = "repair";

pub const ACCEPTANCE: &str = "the change clears the selected advisory and changes nothing the \
     advisory does not need";

const FILED: &str = "the accepted candidate is filed on the tracker under the legacy marker of \
     its advisory";

const PRODUCER_PROMPT: &str = "cve.migration";

const REPAIR_ATTEMPT: &str = "repair";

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
    pub advisory: String,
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
    fn of(finding: &ProjectedFinding) -> Finding {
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
    pub project: String,
    pub project_key: String,
    pub issue_type: String,
    pub ledger_issue: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mitigation {
    pub finding: Finding,
    pub note: String,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub shared_pull_request: Option<u64>,
    pub followed: Option<String>,
    pub tracker: Tracker,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Declined {
    pub finding: Finding,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "terminal", content = "payload", rename_all = "snake_case")]
pub enum Repaired {
    Finished(Mitigation),
    NeedsInput(Declined),
}

#[derive(Clone, Debug)]
pub struct Deployment {
    pub project: String,
    pub severities: Severities,
    pub base: String,
    pub filing: TicketFiling,
    pub check: WorkspaceCommand,
    pub commands: Arc<Vec<DeclaredCommand>>,
    pub command_timeout: Duration,
    pub budget: AgentBudget,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Unqualified {
    #[error("`{0}` is not an advisory id")]
    Unnamed(String),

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

pub fn qualify(
    request: &CveRequest,
    acted_on: &Severities,
) -> Result<ProjectedFinding, Unqualified> {
    let wanted = AdvisoryId::parse(&request.advisory)
        .map_err(|_| Unqualified::Unnamed(request.advisory.clone()))?;
    let report = ScanReport {
        document: request.scan.clone(),
        scanner_version: String::new(),
        image_digest: String::new(),
    };
    let projected = |grades: &Severities| {
        project(&report, grades).map_err(|refused| Unqualified::Unreadable(refused.to_string()))
    };
    let selected = projected(acted_on)?;
    if !selected.succeeded() {
        return Err(Unqualified::Unfinished);
    }
    if let Some(found) = selected.all().find(|finding| finding.cve == wanted) {
        return Ok(found.clone());
    }
    let every =
        Severities::of(&GRADES).map_err(|refused| Unqualified::Unreadable(refused.to_string()))?;
    match projected(&every)?
        .all()
        .find(|finding| finding.cve == wanted)
    {
        Some(unselected) => Err(Unqualified::Unselected {
            cve: wanted.as_str().to_string(),
            severity: unselected.severity.as_str(),
            acted: acted_on
                .grades()
                .map(Severity::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        }),
        None => Err(Unqualified::Unreported(wanted.as_str().to_string())),
    }
}

fn requirements() -> ContractRequirements {
    ContractRequirements {
        facts: vec![],
        authority: vec![EffectAuthority {
            effect: EffectName::shipped(JIRA_ISSUE_FILED),
            minimum: HumanDecisionRequirement::Automatic,
        }],
        resources: vec![],
        acceptance: format!("{ACCEPTANCE}; {FILED}"),
    }
}

#[derive(Capability)]
#[capability(id = "fiddle.cve", version = 1, input = CveRequest, output = Repaired)]
pub struct Mitigate {
    severities: Severities,
    model: String,
}

impl Mitigate {
    pub fn new(severities: Severities, model: &str) -> Mitigate {
        Mitigate {
            severities,
            model: model.to_string(),
        }
    }

    fn requirements() -> ContractRequirements {
        requirements()
    }

    fn compose(&self, input: CveRequest) -> Result<Plan<Repaired>, PlanError> {
        let finding = qualify(&input, &self.severities)
            .map_err(|refused| PlanError::BoundaryInput(refused.to_string()))?;
        Ok(Plan::new(
            Finding::of(&finding),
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
    type Input = Finding;
    type Output = Repaired;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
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

    fn run(&self, _input: Finding) -> Result<Repaired, StepFailure> {
        Err(StepFailure(
            "the repair edits a workspace cut from the approved base, so it runs only through \
             its editor and sent no request"
                .to_string(),
        ))
    }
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

pub fn tail() -> Vec<TailStep<'static>> {
    vec![TailStep {
        segment: FILING_SEGMENT,
        kind: EffectName::shipped(JIRA_ISSUE_FILED),
        delivery: DeliveryClass::Convergent,
        effect: TailEffect::Applied(&filed),
    }]
}

fn filed(delivered: &Delivered<'_>) -> Result<Box<dyn DynEffect>, EffectError> {
    Ok(Box::new(filing(delivered)?))
}

fn filing(delivered: &Delivered<'_>) -> Result<FileVerdict, EffectError> {
    let unbuilt = |reason: &str| EffectError::Unbuildable {
        kind: EffectName::shipped(JIRA_ISSUE_FILED),
        reason: reason.to_string(),
    };
    let mitigation = match serde_json::from_value::<Repaired>(delivered.output.clone()) {
        Ok(Repaired::Finished(mitigation)) => mitigation,
        Ok(Repaired::NeedsInput(_)) | Err(_) => {
            return Err(unbuilt(
                "the accepted output is not a finished mitigation, so it names nothing to file",
            ))
        }
    };
    let finding = &mitigation.finding;
    let cve = AdvisoryId::parse(&finding.advisory)
        .map_err(|_| unbuilt("the accepted output names no advisory"))?;
    let severity = serde_json::from_value::<Severity>(Value::String(finding.severity.clone()))
        .map_err(|_| unbuilt("the accepted output names a grade this build cannot rank"))?;
    let rationale = format!(
        "fiddle retained the candidate {} for {} in {} ({} to {}); it passed the approved \
         acceptance check and the semantic review, and a person publishes it. {}",
        delivered.candidate.object,
        finding.advisory,
        finding.package,
        finding.current,
        finding
            .fixed_version
            .as_deref()
            .unwrap_or("no published fix"),
        mitigation.summary
    );
    let verdict = Verdict {
        cve,
        package: finding.package.clone(),
        rationale,
        severity,
        verdict: Judgement::NeedsWork,
        legacy_label: Row::PullRequest.legacy_label(),
        disposed: Some(Disposed {
            attempted: true,
            note: mitigation.note.clone(),
        }),
    };
    let tracker = &mitigation.tracker;
    let filing = TicketFiling {
        project_key: tracker.project_key.clone(),
        issue_type: tracker.issue_type.clone(),
        ledger_issue: tracker.ledger_issue.clone(),
    };
    let proposal = ticket_proposals(
        std::slice::from_ref(&verdict),
        &filing.over(&tracker.project, LEGACY_REFERENCE),
    )
    .into_iter()
    .next()
    .ok_or_else(|| unbuilt("the accepted output proposes no ticket"))?;
    Ok(proposal.operation())
}

pub struct Repairing<'a> {
    pub deployment: &'a Deployment,
    pub gateway: Gateway,
    pub gh: &'a GhCli,
    pub repository: &'a str,
}

struct Context {
    shared: Option<u64>,
    direction: Direction,
    feedback: Option<GenuineFailure>,
}

pub async fn repaired(edit: &Edit<'_>, repairing: Repairing<'_>) -> Result<Value, String> {
    let deployment = repairing.deployment;
    let request: CveRequest = serde_json::from_value(edit.input.clone())
        .map_err(|_| "the boundary input is not a CVE request".to_string())?;
    let finding =
        qualify(&request, &deployment.severities).map_err(|refused| refused.to_string())?;
    let account = edit.account.ok_or_else(|| {
        "the repair runs only under an attempt envelope, so it sent no request".to_string()
    })?;
    let cancel = edit.workspace.cancel().clone();
    let context = shared_context(&repairing, &cancel).await?;
    let attempt_root = edit.workspace.root().parent().ok_or_else(|| {
        "the edit workspace has no parent to hold the repair workspace".to_string()
    })?;
    let inner = Arc::new(
        Workspace::create_at(
            edit.workspace.root(),
            attempt_root,
            &AttemptId(REPAIR_ATTEMPT.to_string()),
            edit.workspace.cut_from(),
            cancel.clone(),
        )
        .map_err(|_| "the repair workspace cannot be cut from the approved base".to_string())?,
    );
    let migration = GroupMigration::new(
        account.model(repairing.gateway.model),
        MigrationConfig {
            check: deployment.check.clone(),
            commands: Arc::clone(&deployment.commands),
            command_timeout: deployment.command_timeout,
            budget: deployment.budget.clone(),
            redaction: repairing.gateway.redaction,
            transcripts: None,
            cancel,
        },
    );
    let attempt = migration
        .migrate(
            &inner,
            std::slice::from_ref(&finding),
            context.feedback.as_ref(),
            &Baseline::default(),
            &context.direction.said,
            &context.direction.asked,
        )
        .await
        .map_err(|failed| unattempted(&failed))?;
    if let Some(breach) = &attempt.undeclared {
        return Err(format!(
            "the repair attempt {breach}, and an undeclared change refuses the whole attempt"
        ));
    }
    let disposed = attempt
        .report
        .findings
        .iter()
        .find(|disposed| disposed.cve.as_str() == finding.cve.as_str())
        .ok_or_else(|| {
            format!(
                "the repair attempt did not account for {}",
                finding.cve.as_str()
            )
        })?;
    let found = Finding::of(&finding);
    if !disposed.attempted {
        return serialized(&Repaired::NeedsInput(Declined {
            finding: found,
            note: disposed.note.clone(),
        }));
    }
    carried(&inner, edit.workspace)?;
    let followed = attempt
        .report
        .quoted_from_a_comment
        .as_deref()
        .and_then(|sentence| Followed::quoted(&context.direction.said, sentence))
        .map(|followed| followed.to_string());
    serialized(&Repaired::Finished(Mitigation {
        finding: found,
        note: disposed.note.clone(),
        summary: attempt.report.summary.clone(),
        changed_files: attempt
            .changed
            .iter()
            .map(|path| path.as_str().to_string())
            .collect(),
        shared_pull_request: context.shared,
        followed,
        tracker: Tracker {
            project: deployment.project.clone(),
            project_key: deployment.filing.project_key.clone(),
            issue_type: deployment.filing.issue_type.clone(),
            ledger_issue: deployment.filing.ledger_issue.clone(),
        },
    }))
}

fn serialized(repaired: &Repaired) -> Result<Value, String> {
    serde_json::to_value(repaired).map_err(|_| "the repair output does not serialize".to_string())
}

fn unattempted(failed: &CapabilityError) -> String {
    match failed {
        CapabilityError::Agent(agent) => format!("the repair attempt produced no report: {agent}"),
        CapabilityError::Workspace(_) => "the repair workspace could not be used".to_string(),
        _ => "the repair attempt failed before it reported".to_string(),
    }
}

async fn shared_context(
    repairing: &Repairing<'_>,
    cancel: &CancellationToken,
) -> Result<Context, String> {
    let gh = repairing.gh;
    let repo = repairing.repository;
    let found = find_labelled_pull_request(gh, repo, CVE_LABEL, cancel)
        .await
        .map_err(|_| {
            format!("the open pull request labelled `{CVE_LABEL}` could not be looked up")
        })?;
    let approved = plan(found, &repairing.deployment.base, &today_utc())
        .map_err(|refused| refused.to_string())?;
    let Approved::Reuse {
        number, head_sha, ..
    } = approved
    else {
        return Ok(Context {
            shared: None,
            direction: Direction::default(),
            feedback: None,
        });
    };
    let unread = |what: &str| format!("the {what} of pull request #{number} could not be read");
    let reviews =
        crate::github::read_reviews(gh, repo, number, crate::human::CONVERSATION_PAGES, cancel)
            .await
            .map_err(|_| unread("reviews"))?;
    let conversation = crate::github::read_conversation(
        gh,
        repo,
        number,
        crate::human::CONVERSATION_PAGES,
        cancel,
    )
    .await
    .map_err(|_| unread("conversation"))?;
    let settlement = match observe_genuine_failure(gh, repo, &head_sha, cancel).await {
        Observation::Available { value, .. } => value,
        Observation::Unavailable { .. } | Observation::NotApplicable { .. } => {
            return Err(unread("checks on the head"))
        }
    };
    if !settlement.has_settled() {
        return Err(format!(
            "{} of {} checks on the head of pull request #{number} have not settled, so the \
             repair sent no request; run again when they settle",
            settlement.pending(),
            settlement.read
        ));
    }
    Ok(Context {
        shared: Some(number),
        direction: Direction::read_from(reviews, conversation, &head_sha),
        feedback: settlement.failure,
    })
}

fn carried(from: &Workspace, into: &Workspace) -> Result<(), String> {
    let unread = |_| "the repair workspace could not be read".to_string();
    for edit in from.edits().map_err(unread)? {
        let refused = |reason: &str| format!("the repair left `{}` {reason}", edit.path.as_str());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::IntegrationOperation;
    use crate::factory::artifact::{ArtifactKind, ArtifactRef, ObjectId};
    use fiddle_core::Digest;
    use serde_json::json;

    const CANDIDATE: &str = "0123456789abcdef0123456789abcdef01234567";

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
                advisory: advisory.to_string(),
            },
            &Severities::default(),
        )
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

    fn mitigation() -> Mitigation {
        Mitigation {
            finding: Finding {
                advisory: "CVE-2026-1111".to_string(),
                package: "example.com/lib".to_string(),
                current: "v1.2.3".to_string(),
                fixed_version: Some("v1.2.4".to_string()),
                severity: "HIGH".to_string(),
            },
            note: "moved the library".to_string(),
            summary: "moved the requirement".to_string(),
            changed_files: vec!["go.mod".to_string()],
            shared_pull_request: None,
            followed: None,
            tracker: Tracker {
                project: "icecube".to_string(),
                project_key: "SEC".to_string(),
                issue_type: "Task".to_string(),
                ledger_issue: "SEC-1".to_string(),
            },
        }
    }

    fn delivered(output: &Value) -> Result<FileVerdict, EffectError> {
        let candidate = ArtifactRef {
            object: ObjectId::parse(CANDIDATE).unwrap(),
            digest: Digest([7; 32]),
            kind: ArtifactKind::Candidate,
        };
        let context = crate::effect::EffectContext {
            gh: None,
            git: None,
            jira: None,
            work: std::path::PathBuf::from("unused"),
            cancel: CancellationToken::new(),
        };
        filing(&Delivered {
            output,
            candidate: &candidate,
            context: &context,
            project: "icecube",
            invocation_ref: LEGACY_REFERENCE,
            checkout: None,
            receipts: &[],
            findings: &[],
        })
    }

    #[test]
    fn a_finished_mitigation_files_under_the_legacy_marker_of_its_advisory() {
        let output = serde_json::to_value(Repaired::Finished(mitigation())).unwrap();
        let filed = delivered(&output).unwrap();
        let marker = format!(
            "fiddle-cve-{}",
            fiddle_core::effect_id(
                "icecube",
                LEGACY_REFERENCE,
                JIRA_ISSUE_FILED,
                "SEC/CVE-2026-1111"
            )
            .0
        );
        assert_eq!(filed.marker(), marker);
        assert_eq!(
            IntegrationOperation::target(&filed),
            format!("SEC/{marker}")
        );
        let payload: Value = serde_json::from_str(&IntegrationOperation::payload(&filed)).unwrap();
        assert_eq!(payload["label"], json!("cve-needs-work"));
        assert_eq!(payload["cve"], json!("CVE-2026-1111"));
        assert!(
            payload["rationale"]
                .as_str()
                .is_some_and(|rationale| rationale.contains(CANDIDATE)),
            "the filing names the retained candidate: {payload}"
        );
    }

    #[test]
    fn a_declined_or_unreadable_output_files_nothing() {
        let declined = serde_json::to_value(Repaired::NeedsInput(Declined {
            finding: mitigation().finding,
            note: "no release carries the fix".to_string(),
        }))
        .unwrap();
        for output in [declined, json!({"terminal": "finished", "payload": {}})] {
            assert!(matches!(
                delivered(&output),
                Err(EffectError::Unbuildable { .. })
            ));
        }
    }
}
