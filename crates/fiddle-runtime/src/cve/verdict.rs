use crate::agent::FindingDisposition;
use crate::capability::cve::{GroupStatus, MigrationAttempt, NeedsWork};
use crate::cve::project::{Arm, Projection};
use crate::jira::file_verdict::FileVerdict;
use fiddle_core::{effect_id, AdvisoryId, Published, RunOutcome, Severity, JIRA_ISSUE_FILED};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const REPORT_FILE: &str = "verdicts.json";

pub const TICKET_LABEL_PREFIX: &str = "cve-";

pub const TICKET_MARKER_PREFIX: &str = "fiddle-cve-";

pub const FINDINGS_FILE: &str = "findings.json";

pub const FILINGS_FILE: &str = "filings.json";

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompleteFindings {
    Scanned {
        projected: usize,

        libraries: Arm,

        os_packages: Arm,

        findings: Vec<fiddle_core::ProjectedFinding>,

        #[serde(skip_serializing_if = "Option::is_none")]
        checks_unsettled: Option<String>,

        #[serde(skip_serializing_if = "Option::is_none")]
        ignored_citation: Option<String>,

        #[serde(skip_serializing_if = "Option::is_none")]
        stopped_by_this_question: Option<String>,

        #[serde(skip_serializing_if = "Vec::is_empty")]
        changed_with_the_question: Vec<String>,

        #[serde(skip_serializing_if = "Vec::is_empty")]
        question_unposted: Vec<String>,

        #[serde(skip_serializing_if = "Vec::is_empty")]
        checks_already_failing: Vec<String>,

        #[serde(skip_serializing_if = "Vec::is_empty")]
        checks_already_passing: Vec<String>,
    },

    Unusable {
        why: String,
    },
}

impl CompleteFindings {
    pub fn of(run: &Run) -> Self {
        let projection = match &run.scan {
            Ok(projection) => projection,
            Err(why) => return CompleteFindings::Unusable { why: why.clone() },
        };
        let findings: Vec<fiddle_core::ProjectedFinding> = projection.all().cloned().collect();
        CompleteFindings::Scanned {
            projected: findings.len(),
            libraries: projection.library_arm(),
            os_packages: projection.os_arm(),
            findings,
            checks_unsettled: run.checks_unsettled.clone(),
            ignored_citation: run.ignored_citation.clone(),
            stopped_by_this_question: run.stopped_by_this_question.clone(),
            changed_with_the_question: run.changed_with_the_question.clone(),
            question_unposted: run.question_unposted.clone(),
            checks_already_failing: run.checks_already_failing.clone(),
            checks_already_passing: run.checks_already_passing.clone(),
        }
    }

    pub fn projected(&self) -> Option<usize> {
        match self {
            CompleteFindings::Scanned { projected, .. } => Some(*projected),
            CompleteFindings::Unusable { .. } => None,
        }
    }

    pub fn findings(&self) -> Option<&[fiddle_core::ProjectedFinding]> {
        match self {
            CompleteFindings::Scanned { findings, .. } => Some(findings),
            CompleteFindings::Unusable { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, crate::effect::VariantCount)]
pub enum Row {
    NothingToDo,

    AlreadyInProgress,

    AlreadyFixed,

    PullRequest,

    UnsafeWithoutDirection,

    NeedsInput,

    AttemptBoundReached,

    ScanUnusable { why: String },

    ChecksUnreadable { why: String },
}

impl Row {
    pub fn row(&self) -> &'static str {
        match self {
            Row::NothingToDo => "nothing_to_do",
            Row::AlreadyInProgress => "already_in_progress",
            Row::AlreadyFixed => "already_fixed",
            Row::PullRequest => "pull_request",
            Row::UnsafeWithoutDirection => "unsafe_without_direction",
            Row::NeedsInput => "needs_input",
            Row::AttemptBoundReached => "attempt_bound_reached",
            Row::ScanUnusable { .. } => "scan_unusable",
            Row::ChecksUnreadable { .. } => "checks_unreadable",
        }
    }

    pub fn legacy_label(&self) -> Option<&'static str> {
        match self {
            Row::NothingToDo => None,

            Row::AlreadyInProgress => None,

            Row::AlreadyFixed => None,

            Row::PullRequest => Some("needs-work"),

            Row::UnsafeWithoutDirection => Some("upstream-blocked"),

            Row::NeedsInput => None,

            Row::AttemptBoundReached => None,

            Row::ScanUnusable { .. } => None,

            Row::ChecksUnreadable { .. } => None,
        }
    }
}

#[derive(Debug)]
pub struct Run {
    scan: Result<Projection, String>,

    pub already_fixed: Vec<AdvisoryId>,

    pub in_progress: Option<InProgress>,

    pub attempted: Vec<Attempted>,

    pub deferred: Vec<Deferred>,

    pub landed: Option<Landed>,

    pub judged: Option<Landed>,

    pub bound_reached: Option<BoundReached>,

    pub checks_unreadable: Option<String>,

    pub checks_unsettled: Option<String>,

    pub ignored_citation: Option<String>,

    pub stopped_by_this_question: Option<String>,

    pub changed_with_the_question: Vec<String>,

    pub question_unposted: Vec<String>,

    pub checks_already_failing: Vec<String>,

    pub checks_already_passing: Vec<String>,
}

impl Run {
    pub fn scanned(projection: Projection) -> Self {
        Run {
            scan: Ok(projection),
            already_fixed: Vec::new(),
            in_progress: None,
            attempted: Vec::new(),
            deferred: Vec::new(),
            landed: None,
            judged: None,
            bound_reached: None,
            checks_unreadable: None,
            checks_unsettled: None,
            ignored_citation: None,
            stopped_by_this_question: None,
            changed_with_the_question: Vec::new(),
            question_unposted: Vec::new(),
            checks_already_failing: Vec::new(),
            checks_already_passing: Vec::new(),
        }
    }

    pub fn unusable(why: impl Into<String>) -> Self {
        Run {
            scan: Err(why.into()),
            already_fixed: Vec::new(),
            in_progress: None,
            attempted: Vec::new(),
            deferred: Vec::new(),
            landed: None,
            judged: None,
            bound_reached: None,
            checks_unreadable: None,
            checks_unsettled: None,
            ignored_citation: None,
            stopped_by_this_question: None,
            changed_with_the_question: Vec::new(),
            question_unposted: Vec::new(),
            checks_already_failing: Vec::new(),
            checks_already_passing: Vec::new(),
        }
    }

    pub fn projection(&self) -> Option<&Projection> {
        self.scan.as_ref().ok()
    }

    pub fn stopped(&self) -> Option<String> {
        self.stopped_by_this_question.as_deref().map(|question| {
            crate::capability::stopped_by_the_direction(question, &self.changed_with_the_question)
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BoundReached {
    pub number: u64,

    pub spent: u32,

    pub bound: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InProgress {
    pub number: u64,

    pub covers: Vec<AdvisoryId>,
}

#[derive(Debug)]
pub struct Attempted {
    pub findings: Vec<fiddle_core::ProjectedFinding>,

    pub status: GroupStatus,

    pub attempt: MigrationAttempt,
}

impl Attempted {
    pub fn settled(&self) -> bool {
        self.status == GroupStatus::Clean && self.attempt.changed.is_empty()
    }

    pub fn committed(&self) -> bool {
        let stands = matches!(
            self.status,
            GroupStatus::Clean
                | GroupStatus::Directed { .. }
                | GroupStatus::NeedsWork {
                    reason: NeedsWork::Declined(_)
                }
        );
        stands && !self.attempt.changed.is_empty()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Landed {
    pub branch: String,
    pub pull_request: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Deferred {
    pub cve: AdvisoryId,
    pub bound: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Budget {
    max_findings: usize,
}

impl Budget {
    pub const DEFAULT_MAX_FINDINGS: usize = 5;

    pub fn of(max_findings: usize) -> Self {
        Budget { max_findings }
    }

    pub fn max_findings(&self) -> usize {
        self.max_findings
    }

    pub fn apply(
        &self,
        projected: Vec<fiddle_core::ProjectedFinding>,
    ) -> (Vec<fiddle_core::ProjectedFinding>, Vec<Deferred>) {
        let mut taken = projected;
        let overflow = taken.split_off(taken.len().min(self.max_findings));
        let deferred = overflow
            .into_iter()
            .map(|finding| Deferred {
                cve: finding.cve,
                bound: self.max_findings,
            })
            .collect();
        (taken, deferred)
    }
}

impl Default for Budget {
    fn default() -> Self {
        Budget::of(Budget::DEFAULT_MAX_FINDINGS)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Verdict {
    pub cve: AdvisoryId,

    pub package: String,

    pub rationale: String,

    pub severity: Severity,

    pub verdict: Judgement,

    pub legacy_label: Option<&'static str>,

    #[serde(flatten)]
    pub disposed: Option<Disposed>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Disposed {
    pub attempted: bool,

    pub note: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Judgement {
    NeedsWork,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttemptRecord {
    pub cves: Vec<AdvisoryId>,

    pub status: GroupStatus,

    pub claimed_complete: bool,

    pub settled: bool,

    pub dispositions: Vec<fiddle_core::DisposedFinding>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Disposition {
    outcome: RunOutcome,
    reason: Row,
    findings: CompleteFindings,
    deferred: Vec<Deferred>,
    verdicts: Vec<Verdict>,
    already_fixed: Vec<AdvisoryId>,
    attempts: Vec<AttemptRecord>,
    branch: Option<String>,
    pull_request: Option<u64>,
    attempt_bound: Option<fiddle_core::AttemptBound>,
}

impl Disposition {
    pub fn outcome(&self) -> &RunOutcome {
        &self.outcome
    }

    pub fn reason(&self) -> &Row {
        &self.reason
    }

    pub fn findings(&self) -> &CompleteFindings {
        &self.findings
    }

    pub fn projected(&self) -> Option<usize> {
        self.findings.projected()
    }

    pub fn deferred(&self) -> &[Deferred] {
        &self.deferred
    }

    pub fn verdicts(&self) -> &[Verdict] {
        &self.verdicts
    }

    pub fn already_fixed(&self) -> &[AdvisoryId] {
        &self.already_fixed
    }

    pub fn attempts(&self) -> &[AttemptRecord] {
        &self.attempts
    }

    pub fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }

    pub fn pull_request(&self) -> Option<u64> {
        self.pull_request
    }

    pub fn attempt_bound(&self) -> Option<fiddle_core::AttemptBound> {
        self.attempt_bound
    }

    pub fn report(&self) -> serde_json::Value {
        serde_json::to_value(&self.verdicts).expect("a verdict holds no value serde can refuse")
    }

    pub fn published(&self) -> fiddle_core::RunDisposition {
        fiddle_core::RunDisposition {
            reason: self.reason.row().to_string(),
            verdicts: self.verdicts.len(),
            projected: self.projected(),
            already_fixed: self.already_fixed.clone(),
            deferred: self
                .deferred
                .iter()
                .map(|deferred| fiddle_core::DeferredFinding {
                    cve: deferred.cve.clone(),
                    bound: deferred.bound,
                })
                .collect(),
            attempts: self
                .attempts
                .iter()
                .map(|attempt| fiddle_core::AttemptOutcome {
                    cves: attempt.cves.clone(),
                    status: match (attempt.settled, &attempt.status) {
                        (true, _) => "settled",
                        (false, GroupStatus::Clean) => "clean",
                        (false, GroupStatus::Directed { .. }) => "directed",
                        (false, GroupStatus::NeedsWork { .. }) => "needs_work",
                    }
                    .to_string(),
                    claimed_complete: attempt.claimed_complete,
                    dispositions: attempt.dispositions.clone(),
                })
                .collect(),
            branch: self.branch.clone(),
            pull_request: self.pull_request,
            attempt_bound: self.attempt_bound,
        }
    }

    pub fn write_report(&self, dir: &Path) -> Result<PathBuf, std::io::Error> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(REPORT_FILE);
        let mut document = serde_json::to_vec_pretty(&self.verdicts)
            .expect("a verdict holds no value serde can refuse");
        document.push(b'\n');
        std::fs::write(&path, document)?;
        Ok(path)
    }

    pub fn write_findings(&self, dir: &Path) -> Result<PathBuf, std::io::Error> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(FINDINGS_FILE);
        let mut document = serde_json::to_vec_pretty(&self.findings)
            .expect("a projected finding holds no value serde can refuse");
        document.push(b'\n');
        std::fs::write(&path, document)?;
        Ok(path)
    }
}

pub fn disposition(run: &Run) -> Disposition {
    let findings = CompleteFindings::of(run);

    if let Some(reached) = run.bound_reached {
        return Disposition {
            outcome: RunOutcome::Completed,
            reason: Row::AttemptBoundReached,
            findings,
            deferred: Vec::new(),
            verdicts: Vec::new(),
            already_fixed: Vec::new(),
            attempts: Vec::new(),
            branch: None,
            pull_request: Some(reached.number),
            attempt_bound: Some(fiddle_core::AttemptBound {
                spent: reached.spent,
                bound: reached.bound,
            }),
        };
    }

    if let Some(why) = &run.checks_unreadable {
        return Disposition {
            outcome: RunOutcome::Retryable {
                reason: Published::of(why),
            },
            reason: Row::ChecksUnreadable { why: why.clone() },
            findings,
            deferred: Vec::new(),
            verdicts: Vec::new(),
            already_fixed: Vec::new(),
            attempts: Vec::new(),
            branch: None,
            pull_request: None,
            attempt_bound: None,
        };
    }

    if let Err(why) = &run.scan {
        return Disposition {
            outcome: RunOutcome::Retryable {
                reason: Published::of(why),
            },
            reason: Row::ScanUnusable { why: why.clone() },
            findings,
            deferred: Vec::new(),
            verdicts: Vec::new(),
            already_fixed: Vec::new(),
            attempts: Vec::new(),
            branch: None,
            pull_request: None,
            attempt_bound: None,
        };
    }

    let verdicts = verdicts_of(run);
    let attempts = attempts_of(run);
    let landed = |reason: Row| Disposition {
        outcome: RunOutcome::Completed,
        findings: findings.clone(),
        deferred: run.deferred.clone(),
        verdicts: labelled(verdicts.clone(), &reason),
        already_fixed: run.already_fixed.clone(),
        attempts: attempts.clone(),
        branch: None,
        pull_request: None,
        attempt_bound: None,
        reason,
    };

    if let Some(stopped) = run.stopped() {
        return Disposition {
            outcome: RunOutcome::Rejected {
                findings: vec![Published::of(stopped)],
            },
            ..landed(Row::NeedsInput)
        };
    }

    if run.attempted.iter().any(Attempted::committed) {
        return Disposition {
            branch: run.landed.as_ref().map(|it| it.branch.clone()),
            pull_request: run.landed.as_ref().map(|it| it.pull_request),
            ..landed(Row::PullRequest)
        };
    }

    if run.attempted.iter().any(|group| !group.settled()) {
        return Disposition {
            branch: run.judged.as_ref().map(|it| it.branch.clone()),
            pull_request: run.judged.as_ref().map(|it| it.pull_request),
            ..landed(Row::UnsafeWithoutDirection)
        };
    }

    if let Some(in_progress) = &run.in_progress {
        if !in_progress.covers.is_empty() {
            return Disposition {
                pull_request: Some(in_progress.number),
                ..landed(Row::AlreadyInProgress)
            };
        }
    }

    if !run.already_fixed.is_empty() {
        return landed(Row::AlreadyFixed);
    }

    landed(Row::NothingToDo)
}

pub fn report_of(run: &Run) -> serde_json::Value {
    disposition(run).report()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Filing<'a> {
    pub project_key: &'a str,

    pub issue_type: &'a str,

    pub ledger_issue: &'a str,

    pub project: &'a str,

    pub invocation_ref: &'a str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TicketProposal {
    pub cve: AdvisoryId,

    pub severity: Severity,

    pub package: String,

    pub rationale: String,

    pub label: String,

    project_key: String,

    issue_type: String,

    ledger_issue: String,

    marker: String,
}

impl TicketProposal {
    pub fn marker(&self) -> &str {
        &self.marker
    }

    pub fn project_key(&self) -> &str {
        &self.project_key
    }

    pub fn ledger_issue(&self) -> &str {
        &self.ledger_issue
    }

    pub fn operation(&self) -> FileVerdict {
        FileVerdict::new(
            self.cve.as_str().to_string(),
            self.severity.as_str().to_string(),
            self.package.clone(),
            self.rationale.clone(),
            self.label.clone(),
            self.project_key.clone(),
            self.issue_type.clone(),
            self.ledger_issue.clone(),
            self.marker.clone(),
        )
    }
}

pub fn ticket_proposals(verdicts: &[Verdict], filing: &Filing<'_>) -> Vec<TicketProposal> {
    let mut filed: Vec<TicketProposal> = Vec::new();
    let mut named: HashSet<&str> = HashSet::new();

    for verdict in verdicts {
        let Some(legacy_label) = verdict.legacy_label else {
            continue;
        };
        if !named.insert(verdict.cve.as_str()) {
            continue;
        }
        filed.push(TicketProposal {
            cve: verdict.cve.clone(),
            severity: verdict.severity,
            package: verdict.package.clone(),
            rationale: verdict.rationale.clone(),
            label: format!("{TICKET_LABEL_PREFIX}{legacy_label}"),
            project_key: filing.project_key.to_string(),
            issue_type: filing.issue_type.to_string(),
            ledger_issue: filing.ledger_issue.to_string(),
            marker: ticket_marker(filing, &verdict.cve),
        });
    }

    filed
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TicketFiling {
    pub project_key: String,

    pub issue_type: String,

    pub ledger_issue: String,
}

impl TicketFiling {
    pub fn over<'a>(&'a self, project: &'a str, invocation_ref: &'a str) -> Filing<'a> {
        Filing {
            project_key: &self.project_key,
            issue_type: &self.issue_type,
            ledger_issue: &self.ledger_issue,
            project,
            invocation_ref,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, crate::effect::VariantCount)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum TicketFiled {
    Filed {
        cve: AdvisoryId,
        marker: String,
        issue: String,
    },

    Refused {
        cve: AdvisoryId,
        marker: String,
        why: String,
    },
}

impl TicketFiled {
    pub fn cve(&self) -> &AdvisoryId {
        match self {
            TicketFiled::Filed { cve, .. } | TicketFiled::Refused { cve, .. } => cve,
        }
    }

    pub fn marker(&self) -> &str {
        match self {
            TicketFiled::Filed { marker, .. } | TicketFiled::Refused { marker, .. } => marker,
        }
    }

    pub fn issue(&self) -> Option<&str> {
        match self {
            TicketFiled::Filed { issue, .. } => Some(issue),
            TicketFiled::Refused { .. } => None,
        }
    }

    pub fn refusal(&self) -> Option<&str> {
        match self {
            TicketFiled::Filed { .. } => None,
            TicketFiled::Refused { why, .. } => Some(why),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, crate::effect::VariantCount)]
#[serde(rename_all = "snake_case", tag = "filing")]
pub enum FiledTickets {
    NotConfigured,

    Attempted { tickets: Vec<TicketFiled> },
}

impl FiledTickets {
    pub fn attempted(&self) -> Option<&[TicketFiled]> {
        match self {
            FiledTickets::NotConfigured => None,
            FiledTickets::Attempted { tickets } => Some(tickets),
        }
    }

    pub fn write(&self, dir: &Path) -> Result<PathBuf, std::io::Error> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(FILINGS_FILE);
        let mut document =
            serde_json::to_vec_pretty(self).expect("a filing holds no value serde can refuse");
        document.push(b'\n');
        std::fs::write(&path, document)?;
        Ok(path)
    }
}

fn ticket_marker(filing: &Filing<'_>, cve: &AdvisoryId) -> String {
    let identity = effect_id(
        filing.project,
        filing.invocation_ref,
        JIRA_ISSUE_FILED,
        &format!("{}/{}", filing.project_key, cve.as_str()),
    );
    format!("{TICKET_MARKER_PREFIX}{}", identity.0)
}

fn verdicts_of(run: &Run) -> Vec<Verdict> {
    let mut verdicts = Vec::new();

    for group in &run.attempted {
        let rationale = match &group.status {
            GroupStatus::Clean | GroupStatus::Directed { .. } => continue,
            GroupStatus::NeedsWork { reason } => reason.to_string(),
        };
        for finding in &group.findings {
            verdicts.push(Verdict {
                disposed: disposed_of(&group.attempt.report.findings, &finding.cve),
                ..verdict(finding, rationale.clone())
            });
        }
    }

    verdicts
}

fn verdict(finding: &fiddle_core::ProjectedFinding, rationale: String) -> Verdict {
    Verdict {
        cve: finding.cve.clone(),
        package: finding.package.clone(),
        rationale,
        severity: finding.severity,
        verdict: Judgement::NeedsWork,
        legacy_label: None,
        disposed: None,
    }
}

fn labelled(verdicts: Vec<Verdict>, row: &Row) -> Vec<Verdict> {
    let legacy_label = row.legacy_label();
    verdicts
        .into_iter()
        .map(|verdict| Verdict {
            legacy_label,
            ..verdict
        })
        .collect()
}

fn disposed_of(reported: &[FindingDisposition], cve: &AdvisoryId) -> Option<Disposed> {
    reported
        .iter()
        .find(|disposition| disposition.cve == cve.as_str())
        .map(|disposition| Disposed {
            attempted: disposition.attempted,
            note: disposition.note.clone(),
        })
}

fn attempts_of(run: &Run) -> Vec<AttemptRecord> {
    run.attempted
        .iter()
        .map(|group| {
            let report = &group.attempt.report;
            AttemptRecord {
                cves: group
                    .findings
                    .iter()
                    .map(|finding| finding.cve.clone())
                    .collect(),
                status: group.status.clone(),
                claimed_complete: report.claimed_complete,
                settled: group.settled(),
                dispositions: dispositions_of(group),
            }
        })
        .collect()
}

fn dispositions_of(group: &Attempted) -> Vec<fiddle_core::DisposedFinding> {
    group
        .findings
        .iter()
        .filter_map(|finding| {
            disposed_of(&group.attempt.report.findings, &finding.cve).map(|disposed| {
                fiddle_core::DisposedFinding {
                    cve: finding.cve.clone(),
                    attempted: disposed.attempted,
                    note: disposed.note,
                }
            })
        })
        .collect()
}
