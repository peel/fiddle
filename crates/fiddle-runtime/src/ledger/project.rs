use super::record::{
    Harness, LedgerRecordError, Name, RecordId, Ref, RefList, Refs, ReportedCost, RunFinished,
    RunStarted, StateChange, StateChanged, Timestamp, Trigger, Usage, UsageCounts, UsageLine,
    WriteBatch, WriteRecord,
};
use super::usage::ModelCall;
use fiddle_core::AttemptId;
use serde::Serialize;
use std::collections::BTreeMap;

pub const PROJECTION_SCHEMA: &str = "fiddle.activation.v2";
pub const RUN_REF_SYSTEM: &str = "fiddle-run";
pub const NOTHING_TO_DO: &str = "nothing-to-do";
const ID_DOMAIN: &str = "fiddle.ledger.record.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeClass {
    Finished,
    NoChange,
    NothingSelected,
    Waiting,
    HandedOff,
    Broken,
}

impl OutcomeClass {
    pub fn as_str(self) -> &'static str {
        match self {
            OutcomeClass::Finished => "finished",
            OutcomeClass::NoChange => "no_change",
            OutcomeClass::NothingSelected => "nothing_selected",
            OutcomeClass::Waiting => "waiting",
            OutcomeClass::HandedOff => "handed_off",
            OutcomeClass::Broken => "broken",
        }
    }
}

impl std::fmt::Display for OutcomeClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationOutcome {
    Finished,
    NoChange { reason: String },
    NothingSelected,
    Waiting { reason: String },
    HandedOff { reason: String },
    Broken { error: String },
}

impl ActivationOutcome {
    pub fn class(&self) -> OutcomeClass {
        match self {
            ActivationOutcome::Finished => OutcomeClass::Finished,
            ActivationOutcome::NoChange { .. } => OutcomeClass::NoChange,
            ActivationOutcome::NothingSelected => OutcomeClass::NothingSelected,
            ActivationOutcome::Waiting { .. } => OutcomeClass::Waiting,
            ActivationOutcome::HandedOff { .. } => OutcomeClass::HandedOff,
            ActivationOutcome::Broken { .. } => OutcomeClass::Broken,
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            ActivationOutcome::Finished | ActivationOutcome::NothingSelected => None,
            ActivationOutcome::NoChange { reason }
            | ActivationOutcome::Waiting { reason }
            | ActivationOutcome::HandedOff { reason } => Some(reason),
            ActivationOutcome::Broken { error } => Some(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeclaredOutcome {
    pub outcome: Name,
    pub leaves: Option<Name>,
    pub enters: Option<Name>,
}

impl DeclaredOutcome {
    pub fn named(outcome: Name) -> Self {
        DeclaredOutcome {
            outcome,
            leaves: None,
            enters: None,
        }
    }

    pub fn leaving(mut self, queue: Name) -> Self {
        self.leaves = Some(queue);
        self
    }

    pub fn entering(mut self, queue: Name) -> Self {
        self.enters = Some(queue);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeclaredCheck {
    pub queue: Name,
    pub rule: Ref,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeclarationError {
    #[error("{class} cannot map to nothing-to-do; the ledger reserves it for a run that selected no work")]
    ReservedOutcome { class: OutcomeClass },

    #[error("a run that selected no work keeps the reserved outcome nothing-to-do, not {outcome}")]
    EmptyRunRenamed { outcome: String },

    #[error("a run that selected no work names no item, so it cannot leave or enter a queue")]
    EmptyRunMoves,

    #[error("{class} is already mapped")]
    DuplicateOutcome { class: OutcomeClass },

    #[error("check {check:?} is already declared")]
    DuplicateCheck { check: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    actor: Name,
    harness: Harness,
    queue: Option<Name>,
    outcomes: BTreeMap<OutcomeClass, DeclaredOutcome>,
    checks: BTreeMap<String, DeclaredCheck>,
}

impl Declaration {
    pub fn new(actor: Name, harness: Harness, queue: Option<Name>) -> Self {
        Declaration {
            actor,
            harness,
            queue,
            outcomes: BTreeMap::new(),
            checks: BTreeMap::new(),
        }
    }

    pub fn map(
        mut self,
        class: OutcomeClass,
        declared: DeclaredOutcome,
    ) -> Result<Self, DeclarationError> {
        let reserved = declared.outcome.as_str() == NOTHING_TO_DO;
        match class {
            OutcomeClass::NothingSelected if !reserved => {
                return Err(DeclarationError::EmptyRunRenamed {
                    outcome: declared.outcome.as_str().to_string(),
                })
            }
            OutcomeClass::NothingSelected
                if declared.leaves.is_some() || declared.enters.is_some() =>
            {
                return Err(DeclarationError::EmptyRunMoves)
            }
            OutcomeClass::NothingSelected => {}
            _ if reserved => return Err(DeclarationError::ReservedOutcome { class }),
            _ => {}
        }
        if self.outcomes.contains_key(&class) {
            return Err(DeclarationError::DuplicateOutcome { class });
        }
        self.outcomes.insert(class, declared);
        Ok(self)
    }

    pub fn check(
        mut self,
        check: impl Into<String>,
        declared: DeclaredCheck,
    ) -> Result<Self, DeclarationError> {
        let check = check.into();
        if self.checks.contains_key(&check) {
            return Err(DeclarationError::DuplicateCheck { check });
        }
        self.checks.insert(check, declared);
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Artifact {
    PullRequest { repository: String, number: u64 },
    Commit { repository: String, sha: String },
}

impl Artifact {
    pub fn reference(&self) -> Result<Ref, ExportDiagnostic> {
        let refused = |reason: &str| ExportDiagnostic::Artifact {
            artifact: format!("{self:?}"),
            reason: reason.to_string(),
        };
        let repository = match self {
            Artifact::PullRequest { repository, .. } | Artifact::Commit { repository, .. } => {
                repository
            }
        };
        let shaped = repository.split_once('/').is_some_and(|(owner, name)| {
            !owner.is_empty()
                && !name.is_empty()
                && !name.contains('/')
                && repository
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
        });
        if !shaped {
            return Err(refused("the repository is not owner/name"));
        }
        let value = match self {
            Artifact::PullRequest { number, .. } => format!("github:{repository}#{number}"),
            Artifact::Commit { sha, .. } => {
                let full = sha.len() == 40
                    && sha
                        .chars()
                        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
                if !full {
                    return Err(refused(
                        "a commit ref needs the full lowercase sha the remote holds",
                    ));
                }
                format!("github:{repository}@{sha}")
            }
        };
        Ref::parse(&value).map_err(|error| refused(&error.to_string()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Passed,
    Failed,
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    Request,
    Artifact(Artifact),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckFact {
    pub check: String,
    pub verdict: Verdict,
    pub subject: Subject,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CostEstimate {
    pub usd: f64,
    pub price_revision: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Activation {
    pub attempt: AttemptId,
    pub resumes: Option<AttemptId>,
    pub trigger: Trigger,
    pub started_at: Timestamp,
    pub finished_at: Timestamp,
    pub requests: Vec<Ref>,
    pub outcome: ActivationOutcome,
    pub produced: Vec<Artifact>,
    pub checks: Vec<CheckFact>,
    pub calls: Vec<ModelCall>,
    pub estimate: Option<CostEstimate>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProjectionError {
    #[error("a {class} activation names no request")]
    RequestMissing { class: OutcomeClass },

    #[error("a run that selected no work cannot name request {request}")]
    EmptyRunNamesRequest { request: String },

    #[error("request {request} is not a ledger ref: {reason}")]
    RequestUnnamed { request: String, reason: String },

    #[error("the run's requests could not be named: {reason}")]
    RequestsUnnamed { reason: String },

    #[error("a run that selected no work cannot produce artifacts or report checks")]
    EmptyRunWorked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[serde(tag = "diagnostic", rename_all = "snake_case")]
pub enum ExportDiagnostic {
    #[error("the factory declaration maps no ledger outcome for {class}")]
    UnmappedOutcome { class: OutcomeClass },

    #[error("the factory declaration maps no queue and rule for check {check:?}")]
    UnmappedCheck { check: String },

    #[error("run {run_id}: {unreported} of {calls} calls to {model} reported no usage, so the ledger cannot hold its cost")]
    UsageUnreported {
        run_id: String,
        model: String,
        unreported: u64,
        calls: u64,
    },

    #[error("{artifact} is not an external artifact ref: {reason}")]
    Artifact { artifact: String, reason: String },

    #[error("run {run_id}: the {field} total for {model} overflows, so the ledger cannot hold it")]
    UsageOverflow {
        run_id: String,
        model: String,
        field: &'static str,
    },

    #[error("check {check:?} on {subject} is reported both {first:?} and {second:?}")]
    ConflictingCheck {
        check: String,
        subject: String,
        first: Verdict,
        second: Verdict,
    },

    #[error("the batch mints record id {id} twice")]
    DuplicateRecord { id: String },

    #[error("the ledger refuses the projected records: {message}")]
    Record { message: String },

    #[error("run {run_id}: {observed} model calls were answered and the journal holds {recorded}, so the usage it would report is not the run's")]
    UsageUnrecorded {
        run_id: String,
        observed: u64,
        recorded: u64,
    },

    #[error(
        "run {run_id}: the journal that holds the run's model calls could not be read: {reason}"
    )]
    UsageUnread { run_id: String, reason: String },
}

impl From<LedgerRecordError> for ExportDiagnostic {
    fn from(error: LedgerRecordError) -> Self {
        ExportDiagnostic::Record {
            message: error.to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ModelUsage {
    pub model: String,
    pub calls: u64,
    pub unreported_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reported_usd: Option<f64>,
    pub unpriced_calls: u64,
    pub reported_cost: Coverage,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overflowed: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    Complete,
    Partial,
    #[default]
    Absent,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Resumed {
    pub attempt_id: AttemptId,
    pub run_id: RecordId,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectedOutcome {
    pub class: OutcomeClass,
    pub reason: Option<String>,
    pub ledger_outcome: Option<Name>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProducedArtifact {
    #[serde(flatten)]
    pub artifact: Artifact,
    pub reference: Option<Ref>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectedCheck {
    pub check: String,
    pub verdict: Verdict,
    pub subject: Option<Ref>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<Artifact>,
    pub queue: Option<Name>,
    pub rule: Option<Ref>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Export {
    Ready { records: Vec<RecordId> },
    Refused { diagnostics: Vec<ExportDiagnostic> },
    Unconfigured,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Projection {
    schema: &'static str,
    attempt_id: AttemptId,
    run_id: RecordId,
    #[serde(skip_serializing_if = "Option::is_none")]
    resumes: Option<Resumed>,
    outcome: ProjectedOutcome,
    requests: Vec<Ref>,
    produced: Vec<ProducedArtifact>,
    checks: Vec<ProjectedCheck>,
    usage: Vec<ModelUsage>,
    estimated_cost: Option<CostEstimate>,
    export: Export,
    #[serde(skip)]
    batch: Option<WriteBatch>,
}

impl Projection {
    pub fn run_id(&self) -> &RecordId {
        &self.run_id
    }

    pub fn outcome(&self) -> &ProjectedOutcome {
        &self.outcome
    }

    pub fn usage(&self) -> &[ModelUsage] {
        &self.usage
    }

    pub fn export(&self) -> &Export {
        &self.export
    }

    pub fn batch(&self) -> Result<&WriteBatch, &[ExportDiagnostic]> {
        match (&self.batch, &self.export) {
            (Some(batch), _) => Ok(batch),
            (None, Export::Refused { diagnostics }) => Err(diagnostics),
            (None, Export::Unconfigured) => Err(&[]),
            (None, Export::Ready { .. }) => {
                unreachable!("a ready export always holds its batch")
            }
        }
    }

    pub fn activation(&self) -> ActivationReport<'_> {
        ActivationReport {
            schema: self.schema,
            attempt_id: &self.attempt_id,
            run_id: &self.run_id,
            resumes: self.resumes.as_ref(),
            outcome: ReportedOutcome {
                class: self.outcome.class,
                reason: self.outcome.reason.as_deref(),
            },
            requests: &self.requests,
            produced: &self.produced,
            checks: self
                .checks
                .iter()
                .map(|check| ReportedCheck {
                    check: &check.check,
                    verdict: check.verdict,
                    subject: check.subject.as_ref(),
                    artifact: check.artifact.as_ref(),
                })
                .collect(),
            usage: &self.usage,
            estimated_cost: self.estimated_cost.as_ref(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ActivationReport<'a> {
    schema: &'static str,
    attempt_id: &'a AttemptId,
    run_id: &'a RecordId,
    #[serde(skip_serializing_if = "Option::is_none")]
    resumes: Option<&'a Resumed>,
    outcome: ReportedOutcome<'a>,
    requests: &'a [Ref],
    produced: &'a [ProducedArtifact],
    checks: Vec<ReportedCheck<'a>>,
    usage: &'a [ModelUsage],
    estimated_cost: Option<&'a CostEstimate>,
}

#[derive(Debug, Serialize)]
struct ReportedOutcome<'a> {
    class: OutcomeClass,
    reason: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct ReportedCheck<'a> {
    check: &'a str,
    verdict: Verdict,
    subject: Option<&'a Ref>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact: Option<&'a Artifact>,
}

pub fn run_id(attempt: &AttemptId) -> RecordId {
    stable_uuid(&["run", &attempt.0])
}

pub fn project(
    declaration: &Declaration,
    activation: &Activation,
) -> Result<Projection, ProjectionError> {
    projected(Some(declaration), activation)
}

pub fn project_unexported(activation: &Activation) -> Result<Projection, ProjectionError> {
    projected(None, activation)
}

fn projected(
    declaration: Option<&Declaration>,
    activation: &Activation,
) -> Result<Projection, ProjectionError> {
    let class = activation.outcome.class();
    let empty = class == OutcomeClass::NothingSelected;
    match (activation.requests.first(), empty) {
        (Some(request), true) => {
            return Err(ProjectionError::EmptyRunNamesRequest {
                request: request.as_str().to_string(),
            })
        }
        (None, false) if class != OutcomeClass::Broken => {
            return Err(ProjectionError::RequestMissing { class })
        }
        _ => {}
    }
    if empty && !(activation.produced.is_empty() && activation.checks.is_empty()) {
        return Err(ProjectionError::EmptyRunWorked);
    }

    let run = run_id(&activation.attempt);
    let resumes = activation.resumes.as_ref().map(|prior| Resumed {
        attempt_id: prior.clone(),
        run_id: run_id(prior),
    });
    let mut diagnostics = Vec::new();
    let mut produced = Vec::new();
    for artifact in &activation.produced {
        let reference = artifact
            .reference()
            .map_err(|refused| diagnostics.push(refused))
            .ok();
        produced.push(ProducedArtifact {
            artifact: artifact.clone(),
            reference,
        });
    }
    let (usage, overflows) = fold(&run, &activation.calls);
    diagnostics.extend(overflows);
    let declared = declaration.and_then(|declaration| declaration.outcomes.get(&class));
    if declaration.is_some() && declared.is_none() {
        diagnostics.push(ExportDiagnostic::UnmappedOutcome { class });
    }

    let mut checks: Vec<ProjectedCheck> = Vec::new();
    for fact in &activation.checks {
        let subjects = match &fact.subject {
            Subject::Request if activation.requests.is_empty() => {
                return Err(ProjectionError::RequestMissing { class })
            }
            Subject::Request => activation
                .requests
                .iter()
                .map(|request| (Some(request.clone()), None))
                .collect(),
            Subject::Artifact(artifact) => vec![(
                artifact
                    .reference()
                    .map_err(|refused| diagnostics.push(refused))
                    .ok(),
                Some(artifact.clone()),
            )],
        };
        let mapped = declaration.and_then(|declaration| declaration.checks.get(&fact.check));
        let mut unmapped =
            declaration.is_some() && mapped.is_none() && fact.verdict != Verdict::Pending;
        for (subject, artifact) in subjects {
            let earlier = checks.iter().find(|seen| {
                seen.check == fact.check && seen.subject == subject && seen.artifact == artifact
            });
            match earlier {
                Some(seen) if seen.verdict == fact.verdict => continue,
                Some(seen) => diagnostics.push(ExportDiagnostic::ConflictingCheck {
                    check: fact.check.clone(),
                    subject: subject
                        .as_ref()
                        .map(|subject| subject.as_str().to_string())
                        .unwrap_or_else(|| format!("{artifact:?}")),
                    first: seen.verdict,
                    second: fact.verdict,
                }),
                None => {}
            }
            if std::mem::take(&mut unmapped) {
                diagnostics.push(ExportDiagnostic::UnmappedCheck {
                    check: fact.check.clone(),
                });
            }
            checks.push(ProjectedCheck {
                check: fact.check.clone(),
                verdict: fact.verdict,
                subject,
                artifact,
                queue: mapped.map(|declared| declared.queue.clone()),
                rule: mapped.map(|declared| declared.rule.clone()),
            });
        }
    }
    let produced_refs: Vec<Ref> = produced
        .iter()
        .filter_map(|produced| produced.reference.clone())
        .collect();
    for line in &usage {
        if line.unreported_calls > 0 {
            diagnostics.push(ExportDiagnostic::UsageUnreported {
                run_id: run.as_str().to_string(),
                model: line.model.clone(),
                unreported: line.unreported_calls,
                calls: line.calls,
            });
        }
    }

    let batch = match (diagnostics.is_empty(), declaration, declared) {
        (true, Some(declaration), Some(declared)) => {
            let projected = Projected {
                declaration,
                activation,
                run: &run,
                resumes: resumes.as_ref(),
                produced: &produced_refs,
                checks: &checks,
                usage: &usage,
            };
            match projected.batch(declared) {
                Ok(batch) => Some(batch),
                Err(diagnostic) => {
                    diagnostics.push(diagnostic);
                    None
                }
            }
        }
        _ => None,
    };
    let export = match (&batch, declaration) {
        (Some(batch), _) => Export::Ready {
            records: batch.records().iter().map(|r| r.id().clone()).collect(),
        },
        (None, None) => Export::Unconfigured,
        (None, Some(_)) => Export::Refused { diagnostics },
    };

    Ok(Projection {
        schema: PROJECTION_SCHEMA,
        attempt_id: activation.attempt.clone(),
        run_id: run,
        resumes,
        outcome: ProjectedOutcome {
            class,
            reason: activation.outcome.reason().map(str::to_string),
            ledger_outcome: declared.map(|declared| declared.outcome.clone()),
        },
        requests: activation.requests.clone(),
        produced,
        checks,
        usage,
        estimated_cost: activation.estimate.clone(),
        export,
        batch,
    })
}

struct Projected<'a> {
    declaration: &'a Declaration,
    activation: &'a Activation,
    run: &'a RecordId,
    resumes: Option<&'a Resumed>,
    produced: &'a [Ref],
    checks: &'a [ProjectedCheck],
    usage: &'a [ModelUsage],
}

impl Projected<'_> {
    fn batch(&self, declared: &DeclaredOutcome) -> Result<WriteBatch, ExportDiagnostic> {
        let declaration = self.declaration;
        let activation = self.activation;
        let mut records = vec![WriteRecord::RunStarted(RunStarted {
            id: self.event(&["run.started"]),
            actor: declaration.actor.clone(),
            run_id: self.run.clone(),
            occurred_at: activation.started_at.clone(),
            harness: declaration.harness.clone(),
            model: None,
            session: None,
            queue: declaration.queue.clone(),
            trigger: Some(activation.trigger),
            environment: None,
        })];

        let moved = [
            declared
                .leaves
                .clone()
                .map(|queue| ("left_queue", StateChange::LeftQueue { queue })),
            declared
                .enters
                .clone()
                .map(|queue| ("entered_queue", StateChange::EnteredQueue { queue })),
        ];
        if !activation.requests.is_empty() {
            for (kind, change) in moved.into_iter().flatten() {
                records.push(self.state(
                    &[kind],
                    change,
                    activation.requests.clone(),
                    self.produced,
                )?);
            }
        }

        for check in self.checks {
            let (Some(queue), Some(rule), Some(subject)) =
                (&check.queue, &check.rule, &check.subject)
            else {
                continue;
            };
            let change = match check.verdict {
                Verdict::Passed => StateChange::CheckPassed {
                    queue: queue.clone(),
                    rule: rule.clone(),
                },
                Verdict::Failed => StateChange::CheckFailed {
                    queue: queue.clone(),
                    rule: Some(rule.clone()),
                },
                Verdict::Pending => continue,
            };
            records.push(self.state(
                &["check", &check.check, subject.as_str()],
                change,
                vec![subject.clone()],
                &[],
            )?);
        }

        let lines = self
            .usage
            .iter()
            .map(ledger_line)
            .collect::<Result<Vec<_>, _>>()?;
        records.push(WriteRecord::RunFinished(RunFinished {
            id: self.event(&["run.finished"]),
            actor: declaration.actor.clone(),
            run_id: self.run.clone(),
            occurred_at: activation.finished_at.clone(),
            outcome: declared.outcome.clone(),
            notes: None,
            usage: Usage::new(lines)?,
        }));

        let mut minted = std::collections::BTreeSet::new();
        for record in &records {
            if !minted.insert(record.id().as_str()) {
                return Err(ExportDiagnostic::DuplicateRecord {
                    id: record.id().as_str().to_string(),
                });
            }
        }
        let batch = WriteBatch::new(records)?;
        batch.encode()?;
        Ok(batch)
    }

    fn state(
        &self,
        key: &[&str],
        change: StateChange,
        mut derived_from: Vec<Ref>,
        produced: &[Ref],
    ) -> Result<WriteRecord, ExportDiagnostic> {
        if let Some(prior) = self.resumes {
            derived_from.push(Ref::parse(&format!(
                "{RUN_REF_SYSTEM}:{}",
                prior.run_id.as_str()
            ))?);
        }
        let produced = match produced {
            [] => None,
            refs => Some(RefList::new(refs.to_vec())?),
        };
        let mut identity = vec!["state.changed"];
        identity.extend_from_slice(key);
        Ok(WriteRecord::StateChanged(StateChanged {
            id: self.event(&identity),
            run_id: self.run.clone(),
            occurred_at: self.activation.finished_at.clone(),
            change,
            refs: Refs::new(Some(RefList::new(derived_from)?), produced, None)?,
            notes: None,
        }))
    }

    fn event(&self, key: &[&str]) -> RecordId {
        let mut fields = vec!["record", self.run.as_str()];
        fields.extend_from_slice(key);
        stable_uuid(&fields)
    }
}

fn ledger_line(line: &ModelUsage) -> Result<UsageLine, ExportDiagnostic> {
    let reported_cost = match (line.unpriced_calls, line.reported_usd) {
        (0, Some(usd)) => Some(ReportedCost::new(usd)?),
        _ => None,
    };
    Ok(UsageLine::new(
        line.model.clone(),
        UsageCounts {
            input_tokens: Some(line.input_tokens),
            output_tokens: Some(line.output_tokens),
            cache_read_tokens: Some(line.cache_read_tokens),
            cache_write_tokens: Some(line.cache_write_tokens),
            calls: Some(line.calls),
            web_search_requests: None,
            reported_cost,
        },
    )?)
}

fn fold(run: &RecordId, calls: &[ModelCall]) -> (Vec<ModelUsage>, Vec<ExportDiagnostic>) {
    let mut lines: BTreeMap<&str, ModelUsage> = BTreeMap::new();
    for call in calls {
        let line = lines
            .entry(call.model.as_str())
            .or_insert_with(|| ModelUsage {
                model: call.model.clone(),
                ..ModelUsage::default()
            });
        let overflowed = &mut line.overflowed;
        add(overflowed, &mut line.calls, 1, "calls");
        match &call.tokens {
            Some(tokens) => {
                add(
                    overflowed,
                    &mut line.input_tokens,
                    tokens.input,
                    "input_tokens",
                );
                add(
                    overflowed,
                    &mut line.output_tokens,
                    tokens.output,
                    "output_tokens",
                );
                add(
                    overflowed,
                    &mut line.reasoning_tokens,
                    tokens.reasoning,
                    "reasoning_tokens",
                );
                add(
                    overflowed,
                    &mut line.cache_read_tokens,
                    tokens.cache_read,
                    "cache_read_tokens",
                );
                add(
                    overflowed,
                    &mut line.cache_write_tokens,
                    tokens.cache_write,
                    "cache_write_tokens",
                );
            }
            None => add(
                overflowed,
                &mut line.unreported_calls,
                1,
                "unreported_calls",
            ),
        }
        match call.reported_usd {
            Some(usd) => line.reported_usd = Some(line.reported_usd.unwrap_or(0.0) + usd),
            None => add(overflowed, &mut line.unpriced_calls, 1, "unpriced_calls"),
        }
    }
    let mut diagnostics = Vec::new();
    let lines = lines
        .into_values()
        .map(|mut line| {
            line.reported_cost = match (line.reported_usd, line.unpriced_calls) {
                (None, _) => Coverage::Absent,
                (Some(_), 0) => Coverage::Complete,
                (Some(_), _) => Coverage::Partial,
            };
            for field in &line.overflowed {
                diagnostics.push(ExportDiagnostic::UsageOverflow {
                    run_id: run.as_str().to_string(),
                    model: line.model.clone(),
                    field,
                });
            }
            line
        })
        .collect();
    (lines, diagnostics)
}

fn add(overflowed: &mut Vec<&'static str>, total: &mut u64, count: u64, field: &'static str) {
    match total.checked_add(count) {
        Some(sum) => *total = sum,
        None => {
            *total = u64::MAX;
            if !overflowed.contains(&field) {
                overflowed.push(field);
            }
        }
    }
}

fn stable_uuid(fields: &[&str]) -> RecordId {
    let mut hasher = blake3::Hasher::new();
    for field in std::iter::once(&ID_DOMAIN).chain(fields) {
        hasher.update(&(field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let uuid = format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    );
    RecordId::parse(&uuid).expect("sixteen hashed bytes always format as a UUID")
}
