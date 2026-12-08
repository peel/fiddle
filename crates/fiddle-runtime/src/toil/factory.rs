use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use fiddle_core::{
    EffectName, HumanDecisionRequirement, ProducerProfile, Published, WorkItemComment,
    ENSURE_BRANCH_PUBLISHED, ENSURE_CHECK_REQUESTED, ENSURE_PULL_REQUEST, JIRA_COMMENT_ADDED,
    JIRA_ISSUE_TRANSITIONED, JIRA_PULL_REQUEST_LINKED,
};
use rig_core::completion::message::AssistantContent;
use rig_core::completion::CompletionModel;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::qualify::{
    authorized_comments, deterministic, review_of, ticket_text, Deterministic, Eligibility,
    Qualification, Refusal,
};
use super::review::{ModelReview, ReviewBounds};
use super::scope::{Change as Measured, Scope};
use super::TicketFacts;
use crate::agent::account::{Refused, RequestAccount};
use crate::agent::exchange::Recorder;
use crate::capability::workflow::{question_note, rejection_note};
use crate::evaluate::{Check, Success};
use crate::factory::evaluation::{
    Conclusion, Judgment, ReviewRequest, ReviewUnavailable, SemanticReview, SemanticReviewer,
    Validator,
};
use crate::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use crate::factory::publication::{
    self, CheckReads, Notes, Publication, Publishes, TicketTarget, TrackerNote,
};
use crate::factory::registry::{Capability, ContractRequirements, EffectAuthority};
use crate::factory::runner::{Delivered, Edit, Editor, TailStep};
use crate::factory::sources::JIRA_ISSUE;
use crate::gateway::{GatewayModel, Redaction};
use crate::git::publish::Interrupted;
use crate::git::GitCli;
use crate::human::validate::Decider;
use crate::workspace::{Workspace, WorkspacePath};

pub const TOIL: &str = "toil";

pub const TICKET: &str = JIRA_ISSUE;

pub const ORACLE_ROOT: &str = "fiddle/acceptance";

pub const ORACLE_CHECK: &str = "fiddle/acceptance/toil.sh";

pub const VERDICT: &str = "Answer with one JSON object and nothing else: {\"verdict\": \
     \"satisfied\" or \"unsatisfied\", \"uncertainty\": \"low\", \"medium\" or \"high\", \
     \"rationale\": \"why\"}.";

pub const PUBLISHED_EFFECTS: [&str; 4] = [
    ENSURE_BRANCH_PUBLISHED,
    ENSURE_PULL_REQUEST,
    JIRA_PULL_REQUEST_LINKED,
    JIRA_ISSUE_TRANSITIONED,
];

pub const NOTED_EFFECTS: [&str; 1] = [JIRA_COMMENT_ADDED];

pub const CHECKED_EFFECTS: [&str; 1] = [ENSURE_CHECK_REQUESTED];

const ACCEPTANCE: &str = "the change does what the ticket asks and nothing more";

const IMPLEMENT: &str = "implement";

const PROMPT: &str = "Make the change the ticket below asks for in the repository below.";

const ANSWER: &str = "Answer with one JSON object and nothing else. When you made the change, \
     answer {\"terminal\":\"finished\",\"payload\":{\"summary\":\"...\",\"files\":[{\"path\":\"...\",\
     \"contents\":\"...\"}]}} and give the whole new contents of each file you change. When the \
     repository already does what the ticket asks, answer {\"terminal\":\"no_change\",\"payload\":\
     {\"reason\":\"...\"}}. When the ticket leaves a decision open that only a person can make, \
     answer {\"terminal\":\"needs_input\",\"payload\":{\"reason\":\"the question\"}}. When the \
     ticket asks for something this repository must not do, answer {\"terminal\":\"rejected\",\
     \"payload\":{\"reason\":\"...\"}}.";

const MAX_OUTPUT_TOKENS: u64 = 4096;

const SHOWN_BYTES: usize = 32 * 1024;

const DIFF_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToilInput {}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Planned {
    pub repo: String,
    pub head_owner: String,
    pub branch: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
    pub reaching: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_reads: Option<CheckReads>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Change {
    pub issue: String,
    pub revision: String,
    pub summary: String,
    pub files: Vec<String>,
    pub publication: Planned,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Note {
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Refusing {
    pub issue: String,
    pub revision: String,
    pub reason: String,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "terminal", content = "payload", rename_all = "snake_case")]
pub enum Concluded {
    Finished(Box<Change>),
    NoChange(Note),
    Rejected(Refusing),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ticket {
    pub facts: TicketFacts,
    pub text: String,
}

impl Ticket {
    pub fn read(
        content: &Value,
        revision: &str,
        repository: Option<&str>,
        authorized: &[Decider],
    ) -> Result<Ticket, String> {
        let text = |field: &str| content[field].as_str().map(str::to_string);
        let id = text("id").ok_or_else(|| {
            format!("the content of the fact `{TICKET}` names no issue key, so it is no ticket")
        })?;
        let labels = content["labels"].as_array().map(|labels| {
            labels
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        });
        let comments: Vec<WorkItemComment> = content["comments"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|comment| {
                Some(WorkItemComment {
                    author: comment["author"].as_str()?.to_string(),
                    text: comment["text"].as_str()?.to_string(),
                })
            })
            .collect();
        let facts = TicketFacts {
            id,
            revision: Some(revision.to_string()),
            issue_type: text("issue_type").unwrap_or_default(),
            labels,
            repository: repository.map(str::to_string),
            summary: text("summary").unwrap_or_default(),
            description: text("description"),
            comments: Some(comments),
        };
        let text = ticket_text(
            &facts.summary,
            facts.description.as_deref(),
            &authorized_comments(facts.comments.as_deref(), authorized),
        );
        Ok(Ticket { facts, text })
    }

    pub fn qualified(&self, eligibility: &Eligibility) -> Result<(), Box<Refusal>> {
        match deterministic(&self.facts, eligibility).refused() {
            Some(refusal) => Err(Box::new(refusal.clone())),
            None => Ok(()),
        }
    }
}

pub fn refused(refusal: &Refusal) -> String {
    format!(
        "`{}` is not work this build takes on. The rule that failed: {}. What the gate found: {}",
        refusal.work_item, refusal.failed_rule, refusal.found
    )
}

fn requirements() -> ContractRequirements {
    ContractRequirements {
        facts: vec![TICKET.to_string()],
        authority: PUBLISHED_EFFECTS
            .iter()
            .chain(&NOTED_EFFECTS)
            .chain(&CHECKED_EFFECTS)
            .map(|effect| EffectAuthority {
                effect: EffectName::shipped(effect),
                minimum: HumanDecisionRequirement::Automatic,
            })
            .collect(),
        resources: vec![],
        acceptance: ACCEPTANCE.to_string(),
    }
}

#[derive(Capability)]
#[capability(id = "toil", version = 1, input = ToilInput, output = Concluded)]
pub struct Toil {
    model: String,
}

impl Toil {
    pub fn new(model: &str) -> Toil {
        Toil {
            model: model.to_string(),
        }
    }

    fn requirements() -> ContractRequirements {
        requirements()
    }

    fn compose(&self, input: ToilInput) -> Result<Plan<Concluded>, PlanError> {
        Ok(Plan::new(
            input,
            step(
                IMPLEMENT,
                Implement {
                    model: self.model.clone(),
                },
            )?,
        ))
    }
}

struct Implement {
    model: String,
}

impl PureStep for Implement {
    type Input = ToilInput;
    type Output = Concluded;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![TICKET.to_string()],
            authority: vec![],
            resources: vec![],
            acceptance: ACCEPTANCE.to_string(),
        }
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: self.model.clone(),
            reasoning: "none".to_string(),
            prompt: PROMPT.to_string(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".to_string(),
            feedback: "final_gate".to_string(),
        })
    }

    fn run(&self, _input: ToilInput) -> Result<Concluded, StepFailure> {
        Err(StepFailure(
            "the toil change is made only by its editor in a workspace cut from the declared \
             base, so this step sent no request"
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

pub(crate) async fn answered(
    model: &GatewayModel,
    recorder: &Recorder,
    account: &RequestAccount,
    prompt: String,
) -> Result<String, String> {
    let request = model
        .completion_request(prompt)
        .max_tokens(MAX_OUTPUT_TOKENS)
        .build();
    let answered = account
        .model(recorder.wrap(model.clone()))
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

pub struct AmbiguityGate {
    pub eligibility: Eligibility,
    pub bounds: ReviewBounds,
    pub redaction: Redaction,
    pub noted: fn(&Refusal) -> String,
    pub recorder: Recorder,
}

impl AmbiguityGate {
    async fn unclear(
        &self,
        model: &GatewayModel,
        account: &RequestAccount,
        ticket: &Ticket,
    ) -> Result<Option<Refusal>, String> {
        let reached = match deterministic(&ticket.facts, &self.eligibility) {
            Deterministic::Refused(refusal) => return Ok(Some(refusal)),
            Deterministic::Reached(reached) => reached,
        };
        let review = ModelReview::new(
            account.model(self.recorder.wrap(model.clone())),
            self.bounds.clone(),
            self.redaction.clone(),
        );
        match review_of(reached, &review).await {
            Qualification::Eligible(_) => Ok(None),
            Qualification::Refused(refusal) => Ok(Some(refusal)),
            Qualification::Unreachable(unreachable) => Err(unreachable.reason),
        }
    }
}

pub struct ToilEditor {
    model: GatewayModel,
    ticket: Ticket,
    scope: Scope,
    gate: AmbiguityGate,
    planned: Planned,
    cleared: AtomicBool,
    recorder: Recorder,
}

impl ToilEditor {
    pub fn new(
        model: GatewayModel,
        ticket: Ticket,
        scope: Scope,
        gate: AmbiguityGate,
        planned: Planned,
    ) -> ToilEditor {
        ToilEditor {
            model,
            ticket,
            scope,
            gate,
            planned,
            cleared: AtomicBool::new(false),
            recorder: Recorder::off(),
        }
    }

    pub fn recorded(mut self, recorder: Recorder) -> ToilEditor {
        self.recorder = recorder;
        self
    }

    async fn unclear(&self, account: &RequestAccount) -> Result<Option<Refusal>, String> {
        if self.cleared.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let unclear = self
            .gate
            .unclear(&self.model, account, &self.ticket)
            .await?;
        if unclear.is_none() {
            self.cleared.store(true, Ordering::SeqCst);
        }
        Ok(unclear)
    }

    fn written(&self, workspace: &Workspace, files: &Value) -> Result<Vec<String>, String> {
        let written = wrote(workspace, files)?;
        let measured = Measured {
            files_changed: workspace
                .changed_files()
                .map_err(|_| "the changed files could not be counted".to_string())?
                .len(),
            diff_lines: workspace
                .changed_lines()
                .map_err(|_| "the changed lines could not be counted".to_string())?,
        };
        self.scope
            .admits(&measured)
            .map_err(|out_of_scope| out_of_scope.to_string())?;
        Ok(written)
    }

    fn refusing(&self, reason: String, note: String) -> Value {
        json!({
            "terminal": "rejected",
            "payload": {
                "issue": self.ticket.facts.id,
                "revision": self.ticket.facts.revision,
                "reason": reason,
                "note": note,
            },
        })
    }

    fn concluded_without_change(&self, terminal: &str, reason: &str) -> Option<Value> {
        let issue = &self.ticket.facts.id;
        match terminal {
            "no_change" => Some(json!({"terminal": "no_change", "payload": {"reason": reason}})),
            "rejected" => Some(self.refusing(
                reason.to_string(),
                rejection_note(issue, &[Published::of(reason)]),
            )),
            "needs_input" => Some(self.refusing(
                format!(
                    "the ticket leaves a question open that only a person can answer: {reason}"
                ),
                question_note(issue, reason),
            )),
            _ => None,
        }
    }

    fn finished(&self, summary: &str, files: Vec<String>) -> Value {
        json!({
            "terminal": "finished",
            "payload": {
                "issue": self.ticket.facts.id,
                "revision": self.ticket.facts.revision,
                "summary": summary,
                "files": files,
                "publication": self.planned,
            },
        })
    }
}

pub(crate) fn unfenced(answer: &str) -> &str {
    let trimmed = answer.trim();
    trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|inner| inner.strip_suffix("```"))
        .map_or(trimmed, str::trim)
}

pub(crate) fn shown(workspace: &Workspace) -> Result<String, String> {
    let unlisted = |_| "the edit workspace could not be listed".to_string();
    let mut shown = String::new();
    for path in workspace.list().map_err(unlisted)? {
        let entry = match workspace.read(&path) {
            Ok(contents) => format!("=== {} ===\n{contents}\n", path.as_str()),
            Err(_) => format!("=== {} === (not text, not shown)\n", path.as_str()),
        };
        match shown.len() + entry.len() > SHOWN_BYTES {
            true => shown.push_str(&format!("=== {} === (not shown)\n", path.as_str())),
            false => shown.push_str(&entry),
        }
    }
    Ok(shown)
}

pub(crate) fn wrote(workspace: &Workspace, files: &Value) -> Result<Vec<String>, String> {
    let files = files
        .as_array()
        .ok_or_else(|| "the finished answer names no files array".to_string())?;
    let mut written = Vec::with_capacity(files.len());
    for file in files {
        let (Some(path), Some(contents)) = (file["path"].as_str(), file["contents"].as_str())
        else {
            return Err("a finished file names no path or no contents".to_string());
        };
        let path = WorkspacePath::parse(path)
            .map_err(|_| "a finished file names a path outside the workspace".to_string())?;
        workspace
            .write(&path, contents)
            .map_err(|_| format!("the file {} could not be written", path.as_str()))?;
        written.push(path.as_str().to_string());
    }
    Ok(written)
}

#[async_trait::async_trait]
impl Editor for ToilEditor {
    fn debits_account(&self) -> bool {
        true
    }

    async fn edit(&self, edit: &Edit<'_>) -> Result<Value, String> {
        let account = edit.account.ok_or_else(|| {
            "the toil editor runs only under an attempt envelope, so it sent no request".to_string()
        })?;
        if let Some(refusal) = self.unclear(account).await? {
            return Ok(self.refusing(refused(&refusal), (self.gate.noted)(&refusal)));
        }
        let prompt = format!(
            "{PROMPT}\n\nTicket {}:\n{}\n\nRepository:\n{}\n{ANSWER}",
            self.ticket.facts.id,
            self.ticket.text,
            shown(edit.workspace)?
        );
        let answer = answered(&self.model, &self.recorder, account, prompt).await?;
        let concluded: Value = serde_json::from_str(unfenced(&answer))
            .map_err(|_| "the model answered no JSON terminal value".to_string())?;
        let payload = &concluded["payload"];
        match concluded["terminal"].as_str() {
            Some("finished") => {
                let files = self.written(edit.workspace, &payload["files"])?;
                Ok(self.finished(payload["summary"].as_str().unwrap_or_default(), files))
            }
            Some(terminal) => self
                .concluded_without_change(terminal, payload["reason"].as_str().unwrap_or_default())
                .ok_or_else(|| "the model answered no terminal value this step knows".to_string()),
            None => Err("the model answered no terminal value this step knows".to_string()),
        }
    }
}

pub struct ToilReviewer {
    model: GatewayModel,
    ticket: Ticket,
    repository: PathBuf,
    git: GitCli,
    cancel: CancellationToken,
    recorder: Recorder,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Satisfied,
    Unsatisfied,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Uncertainty {
    Low,
    Medium,
    High,
}

#[derive(serde::Deserialize)]
struct Reviewed {
    verdict: Verdict,
    uncertainty: Uncertainty,
    rationale: String,
}

fn judged(answer: &str) -> Result<Judgment, ReviewUnavailable> {
    let reviewed: Reviewed = serde_json::from_str(unfenced(answer)).map_err(|_| {
        ReviewUnavailable(
            "the review answered no verdict and uncertainty this build reads".to_string(),
        )
    })?;
    Ok(Judgment {
        conclusion: match reviewed.verdict {
            Verdict::Satisfied => Conclusion::Satisfied,
            Verdict::Unsatisfied => Conclusion::Unsatisfied,
        },
        rationale: reviewed.rationale,
        uncertainty: match reviewed.uncertainty {
            Uncertainty::Low => "low",
            Uncertainty::Medium => "medium",
            Uncertainty::High => "high",
        }
        .to_string(),
        dispositions: vec![],
    })
}

impl ToilReviewer {
    pub fn new(
        model: GatewayModel,
        ticket: Ticket,
        repository: PathBuf,
        git: GitCli,
        cancel: CancellationToken,
    ) -> ToilReviewer {
        ToilReviewer {
            model,
            ticket,
            repository,
            git,
            cancel,
            recorder: Recorder::off(),
        }
    }

    pub fn recorded(mut self, recorder: Recorder) -> ToilReviewer {
        self.recorder = recorder;
        self
    }

    async fn diff(&self, base: &str, candidate: &str) -> Result<String, ReviewUnavailable> {
        let mut command = self.git.repository_command(&self.repository, false);
        command.args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            base,
            candidate,
            "--",
        ]);
        let out = self
            .git
            .bounded(&mut command, None, &self.cancel)
            .await
            .map_err(|interrupted| {
                ReviewUnavailable(match interrupted {
                    Interrupted::Cancelled => "the run was cancelled before the candidate diff \
                                               was read"
                        .to_string(),
                    _ => "the candidate diff could not be read".to_string(),
                })
            })?;
        if !out.status.success() {
            return Err(ReviewUnavailable(
                "the record repository holds no diff between the base and the candidate"
                    .to_string(),
            ));
        }
        let diff = String::from_utf8_lossy(&out.stdout);
        Ok(match diff.len() > DIFF_BYTES {
            true => format!(
                "{}\n(the diff is {} bytes; the rest is not shown)",
                &diff[..diff.floor_char_boundary(DIFF_BYTES)],
                diff.len()
            ),
            false => diff.into_owned(),
        })
    }
}

#[async_trait::async_trait]
impl SemanticReviewer for ToilReviewer {
    fn debits_account(&self) -> bool {
        true
    }

    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        let account = request.account.ok_or_else(|| {
            ReviewUnavailable(
                "the review runs only under an attempt envelope, so it sent no request".to_string(),
            )
        })?;
        let diff = self
            .diff(
                request.facts.base.as_str(),
                request.facts.candidate.as_str(),
            )
            .await?;
        let checks: Vec<String> = request
            .facts
            .checks
            .iter()
            .map(|check| serde_json::to_string(check).unwrap_or_default())
            .collect();
        let prompt = format!(
            "Review the candidate {} against each clause.\nTicket {}:\n{}\nClauses:\n{}\n\
             Checks:\n{}\nDiff:\n{diff}\n{VERDICT}",
            request.binding.candidate.object,
            self.ticket.facts.id,
            self.ticket.text,
            request.clauses.join("\n"),
            checks.join("\n"),
        );
        let answer = answered(&self.model, &self.recorder, account, prompt)
            .await
            .map_err(ReviewUnavailable)?;
        judged(&answer)
    }
}

pub struct Publishing;

impl Publishes for Publishing {
    fn publication(delivered: &Delivered<'_>) -> Result<Publication, String> {
        let change = match serde_json::from_value(delivered.output.clone()) {
            Ok(Concluded::Finished(change)) => change,
            Ok(Concluded::NoChange(_) | Concluded::Rejected(_)) => {
                return Err("only a finished toil change is published".to_string())
            }
            Err(_) => return Err("the accepted output is not a toil change".to_string()),
        };
        let Change {
            issue,
            revision,
            publication: planned,
            ..
        } = *change;
        Ok(Publication {
            repo: planned.repo,
            head_owner: planned.head_owner,
            branch: planned.branch,
            base: planned.base,
            title: planned.title,
            body: planned.body,
            draft: planned.draft,
            labels: vec![],
            extends: None,
            ticket: Some(TicketTarget {
                key: issue,
                updated: revision,
                reaching: planned.reaching,
            }),
            check_workflow: planned.check_workflow,
            check_reads: planned.check_reads,
        })
    }

    fn requests_a_check(output: &Value) -> bool {
        matches!(
            serde_json::from_value::<Concluded>(output.clone()),
            Ok(Concluded::Finished(change)) if change.publication.check_workflow.is_some()
        )
    }
}

pub fn checked_tail() -> Vec<TailStep<'static>> {
    publication::checked_tail::<Publishing>()
}

pub fn tail() -> Vec<TailStep<'static>> {
    publication::tail::<Publishing>()
}

pub struct Noting;

impl Notes for Noting {
    fn note(delivered: &Delivered<'_>) -> Result<TrackerNote, String> {
        match serde_json::from_value(delivered.output.clone()) {
            Ok(Concluded::Rejected(refusing)) => Ok(TrackerNote {
                key: refusing.issue,
                updated: refusing.revision,
                text: refusing.note,
            }),
            Ok(Concluded::Finished(change)) if !delivered.findings.is_empty() => {
                let findings: Vec<Published> =
                    delivered.findings.iter().map(Published::of).collect();
                Ok(TrackerNote {
                    text: rejection_note(&change.issue, &findings),
                    key: change.issue,
                    updated: change.revision,
                })
            }
            Ok(_) => Err("only a rejected toil run is noted on its ticket".to_string()),
            Err(_) => Err("the output is not a toil conclusion".to_string()),
        }
    }
}

pub fn rejected() -> Vec<TailStep<'static>> {
    publication::note_tail::<Noting>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::EffectContext;
    use crate::factory::artifact::{ArtifactKind, ArtifactRef, ObjectId};
    use crate::factory::runner::TailEffect;
    use fiddle_core::Digest;

    const TRIGGER: &str = "fiddle/toil";

    fn content(labels: &[&str]) -> Value {
        json!({
            "id": "ISP-42",
            "status": "Ready",
            "summary": "Rename the deprecated helper",
            "description": "Rename the deprecated helper in src/lib.rs so the last index is one \
                            less than the length.",
            "issue_type": "Task",
            "labels": labels,
            "comments": [
                {"author": "70121:operator", "text": "Keep the old name as an alias."},
                {"author": "70121:stranger", "text": "Delete the whole module."},
            ],
        })
    }

    fn eligibility() -> Eligibility {
        Eligibility {
            trigger_label: TRIGGER.to_string(),
            worked_issue_types: vec!["Task".to_string()],
            bounded_repositories: vec!["acme/icecube".to_string()],
            shortest_description: 20,
            authorized_commenters: vec![Decider::JiraAccount("70121:operator".to_string())],
        }
    }

    fn read(labels: &[&str]) -> Ticket {
        Ticket::read(
            &content(labels),
            "2026-08-30T10:00:00Z",
            Some("acme/icecube"),
            &eligibility().authorized_commenters,
        )
        .unwrap()
    }

    #[test]
    fn a_ticket_read_from_its_fact_is_qualified_by_the_legacy_rules() {
        let labelled = read(&[TRIGGER]);
        assert_eq!(labelled.qualified(&eligibility()), Ok(()));
        assert_eq!(
            labelled.facts.revision.as_deref(),
            Some("2026-08-30T10:00:00Z")
        );
        let unlabelled = read(&["backend"]).qualified(&eligibility());
        assert_eq!(
            unlabelled.map_err(|refusal| refusal.failed_rule),
            Err(super::super::qualify::TRIGGER_LABEL_PRESENT)
        );
    }

    #[test]
    fn the_ticket_text_carries_authorized_comments_and_no_other() {
        let ticket = read(&[TRIGGER]);
        assert!(ticket.text.contains("Keep the old name as an alias."));
        assert!(!ticket.text.contains("Delete the whole module."));
    }

    #[test]
    fn content_with_no_issue_key_is_no_ticket() {
        let refused = Ticket::read(&json!({"summary": "s"}), "r", None, &[]);
        assert!(refused.is_err_and(|reason| reason.contains("names no issue key")));
    }

    #[test]
    fn a_fenced_answer_reads_as_its_json() {
        assert_eq!(unfenced("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(unfenced("  {\"a\":1} "), "{\"a\":1}");
    }

    #[test]
    fn the_review_reports_the_uncertainty_the_model_states() {
        let fenced = judged(
            "```json\n{\"verdict\":\"unsatisfied\",\"uncertainty\":\"high\",\"rationale\":\"r\"}\n```",
        )
        .unwrap();
        assert_eq!(fenced.conclusion, Conclusion::Unsatisfied);
        assert_eq!(fenced.uncertainty, "high");
        assert_eq!(fenced.rationale, "r");
        let bare =
            judged("{\"verdict\":\"satisfied\",\"uncertainty\":\"medium\",\"rationale\":\"r\"}")
                .unwrap();
        assert_eq!(bare.conclusion, Conclusion::Satisfied);
        assert_eq!(bare.uncertainty, "medium");
        assert!(judged("satisfied").is_err());
        assert!(
            judged("{\"verdict\":\"satisfied\",\"uncertainty\":\"none\",\"rationale\":\"r\"}")
                .is_err()
        );
    }

    fn candidate() -> ArtifactRef {
        ArtifactRef {
            object: ObjectId::parse("0123456789abcdef0123456789abcdef01234567").unwrap(),
            digest: Digest([1; 32]),
            kind: ArtifactKind::Candidate,
        }
    }

    fn planned() -> Planned {
        Planned {
            repo: "acme/icecube".to_string(),
            head_owner: "acme".to_string(),
            branch: "fiddle/ISP-42".to_string(),
            base: "main".to_string(),
            title: "[ISP-42] Rename the deprecated helper".to_string(),
            body: "Opened by fiddle for jira:ISP-42 in project icecube.".to_string(),
            draft: true,
            reaching: "In Review".to_string(),
            check_workflow: None,
            check_reads: None,
        }
    }

    fn delivering<T>(output: &Value, findings: &[String], read: fn(&Delivered<'_>) -> T) -> T {
        let candidate = candidate();
        let context = EffectContext {
            gh: None,
            git: None,
            jira: None,
            work: PathBuf::from("unused"),
            cancel: CancellationToken::new(),
        };
        read(&Delivered {
            output,
            candidate: &candidate,
            context: &context,
            project: "icecube",
            invocation_ref: "jira:ISP-42",
            checkout: None,
            receipts: &[],
            findings,
        })
    }

    fn published(output: &Value) -> Result<Publication, String> {
        delivering(output, &[], Publishing::publication)
    }

    fn finished() -> Value {
        json!({"terminal": "finished", "payload": {
            "issue": "ISP-42", "revision": "2026-08-30T10:00:00Z",
            "summary": "corrected it", "files": ["src/lib.rs"], "publication": planned()}})
    }

    #[test]
    fn a_rejected_run_is_noted_with_the_text_the_legacy_route_posts() {
        let refusing = json!({"terminal": "rejected", "payload": {
            "issue": "ISP-42", "revision": "2026-08-30T10:00:00Z",
            "reason": "r", "note": question_note("ISP-42", "which name?")}});
        let asked = delivering(&refusing, &[], Noting::note).unwrap();
        assert_eq!(asked.key, "ISP-42");
        assert_eq!(asked.updated, "2026-08-30T10:00:00Z");
        assert_eq!(asked.text, question_note("ISP-42", "which name?"));
        let findings = ["the change renames nothing".to_string()];
        let rejected = delivering(&finished(), &findings, Noting::note).unwrap();
        assert_eq!(
            rejected.text,
            rejection_note("ISP-42", &[Published::of("the change renames nothing")])
        );
        assert!(delivering(&finished(), &[], Noting::note).is_err());
        let unchanged = json!({"terminal": "no_change", "payload": {"reason": "done"}});
        assert!(delivering(&unchanged, &findings, Noting::note).is_err());
    }

    #[test]
    fn the_rejected_tail_notes_the_ticket_once() {
        let kinds: Vec<String> = rejected()
            .iter()
            .map(|step| step.kind.as_str().to_string())
            .collect();
        assert_eq!(kinds, NOTED_EFFECTS.map(str::to_string));
    }

    #[tokio::test]
    async fn the_review_diff_stops_when_the_run_is_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let reviewer = ToilReviewer {
            model: crate::gateway::completion_model(
                crate::gateway::Protocol::ChatCompletions,
                Default::default(),
                "http://127.0.0.1:9",
                String::new(),
                "UNUSED",
                "a-model",
            )
            .unwrap()
            .model,
            ticket: read(&[TRIGGER]),
            repository: std::env::temp_dir(),
            git: GitCli::new(
                PathBuf::from("git"),
                String::new(),
                "UNUSED",
                std::time::Duration::from_secs(5),
            ),
            cancel,
            recorder: Recorder::off(),
        };
        let refused = reviewer.diff("main", "main").await.unwrap_err();
        assert!(refused.0.contains("cancelled"), "{refused}");
    }

    #[test]
    fn a_finished_change_is_published_where_its_output_plans_it() {
        let publication = published(&finished()).unwrap();
        assert_eq!(publication.branch, "fiddle/ISP-42");
        assert_eq!(publication.title, "[ISP-42] Rename the deprecated helper");
        assert!(publication.draft);
        assert_eq!(
            publication.body,
            "Opened by fiddle for jira:ISP-42 in project icecube."
        );
        assert_eq!(
            publication.ticket,
            Some(TicketTarget {
                key: "ISP-42".to_string(),
                updated: "2026-08-30T10:00:00Z".to_string(),
                reaching: "In Review".to_string(),
            })
        );
        let unchanged = json!({"terminal": "no_change", "payload": {"reason": "done"}});
        assert!(published(&unchanged).is_err());
        assert!(published(&json!({"terminal": "finished", "payload": {}})).is_err());
    }

    #[test]
    fn the_checked_tail_requests_the_check_after_the_pull_request() {
        let kinds: Vec<String> = checked_tail()
            .iter()
            .map(|step| step.kind.as_str().to_string())
            .collect();
        assert_eq!(
            kinds,
            vec![
                ENSURE_BRANCH_PUBLISHED,
                ENSURE_PULL_REQUEST,
                ENSURE_CHECK_REQUESTED,
                JIRA_PULL_REQUEST_LINKED,
                JIRA_ISSUE_TRANSITIONED,
            ]
        );
        assert!(
            requirements()
                .authority
                .iter()
                .any(|entry| entry.effect.as_str() == ENSURE_CHECK_REQUESTED),
            "toil declares the check request it makes"
        );
        let mut planned_with = planned();
        planned_with.check_workflow = Some("verify.yml".to_string());
        let output = json!({"terminal": "finished", "payload": {
            "issue": "ISP-42", "revision": "2026-08-30T10:00:00Z",
            "summary": "corrected it", "files": ["src/lib.rs"], "publication": planned_with}});
        assert_eq!(
            published(&output).unwrap().check_workflow.as_deref(),
            Some("verify.yml")
        );
        assert_eq!(published(&finished()).unwrap().check_workflow, None);
        assert!(Publishing::requests_a_check(&output));
        assert!(!Publishing::requests_a_check(&finished()));
        assert!(!Publishing::requests_a_check(
            &json!({"terminal": "no_change", "payload": {"reason": "r"}})
        ));
        let reads = CheckReads {
            attempts: 6,
            initial_ms: 250,
            max_ms: 2_000,
        };
        let mut planned_reads = planned();
        planned_reads.check_workflow = Some("verify.yml".to_string());
        planned_reads.check_reads = Some(reads);
        let read = json!({"terminal": "finished", "payload": {
            "issue": "ISP-42", "revision": "2026-08-30T10:00:00Z",
            "summary": "corrected it", "files": ["src/lib.rs"], "publication": planned_reads}});
        assert_eq!(published(&read).unwrap().check_reads, Some(reads));
        assert!(
            serde_json::to_value(planned())
                .unwrap()
                .get("check_reads")
                .is_none(),
            "a plan with no read bound serializes as before"
        );
        let refused = delivering(&finished(), &[], |delivered| {
            match checked_tail()[2].effect {
                TailEffect::Guarded { build, .. } => {
                    build(delivered).err().map(|error| error.to_string())
                }
                _ => None,
            }
        });
        assert!(
            refused.as_deref().is_some_and(|refused| refused
                .contains("the publication names no workflow, so no check run is requested")),
            "{refused:?}"
        );
    }

    #[test]
    fn the_tail_publishes_through_the_four_legacy_effects_in_order() {
        let kinds: Vec<String> = tail()
            .iter()
            .map(|step| step.kind.as_str().to_string())
            .collect();
        assert_eq!(kinds, PUBLISHED_EFFECTS.map(str::to_string));
    }
}
