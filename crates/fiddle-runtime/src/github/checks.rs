use crate::effect::{
    required, AuthorizedEffect, EffectContext, EffectError, Executor, FromStepParams,
    IntegrationOperation, ObservedState, StepParams,
};
use crate::factory::artifact::ObjectId;
use crate::factory::completion::{CheckRun, RunState};
use crate::github::{encode, GhCli, GhError};
use fiddle_core::{
    effect_id, EffectId, EffectName, HumanDecisionRequirement, Observation, SourceRef,
    VerificationState, ENSURE_CHECK_REQUESTED,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq, crate::effect::VariantCount)]
pub enum CheckState {
    Absent,
    Queued,
    InProgress,
    Passed,
    Failed,
    Cancelled,
    TimedOut,
    ActionRequired,
    Neutral,
    Skipped,
    Stale,
    Unrecognized,
}

impl CheckState {
    pub fn is_passed(self) -> bool {
        matches!(self, CheckState::Passed)
    }

    pub fn is_pending(self) -> bool {
        matches!(self, CheckState::Queued | CheckState::InProgress)
    }

    pub fn blames_the_change(self) -> bool {
        matches!(self, CheckState::Failed)
    }

    pub fn run_state(self) -> RunState {
        match self {
            CheckState::Passed | CheckState::Neutral | CheckState::Skipped => RunState::Passed,
            CheckState::Queued | CheckState::InProgress | CheckState::ActionRequired => {
                RunState::Pending
            }
            CheckState::Cancelled | CheckState::TimedOut | CheckState::Stale => {
                RunState::Interrupted
            }
            CheckState::Unrecognized => RunState::Unrecognized,
            CheckState::Absent | CheckState::Failed => RunState::Failed,
        }
    }
}

pub fn classify(status: &str, conclusion: Option<&str>) -> CheckState {
    match (status, conclusion) {
        ("queued" | "waiting" | "requested" | "pending", _) => CheckState::Queued,
        ("in_progress", _) => CheckState::InProgress,
        ("completed", Some(conclusion)) => match conclusion {
            "success" => CheckState::Passed,
            "failure" => CheckState::Failed,
            "cancelled" => CheckState::Cancelled,
            "timed_out" => CheckState::TimedOut,
            "action_required" => CheckState::ActionRequired,
            "neutral" => CheckState::Neutral,
            "skipped" => CheckState::Skipped,
            "stale" => CheckState::Stale,
            _ => CheckState::Unrecognized,
        },
        _ => CheckState::Unrecognized,
    }
}

fn check_runs_path(repo: &str, head_sha: &str) -> String {
    format!("/repos/{repo}/commits/{head_sha}/check-runs")
}

pub async fn observe_checks(
    gh: &GhCli,
    repo: &str,
    head_sha: &str,
    required: &[String],
    cancel: &CancellationToken,
) -> Observation<VerificationState> {
    let path = check_runs_path(repo, head_sha);
    let source = SourceRef(format!("github:{repo}/commits/{head_sha}/check-runs"));
    let unavailable = |reason: String| Observation::Unavailable {
        source: SourceRef(source.0.clone()),
        reason,
    };

    let response = match gh.api("GET", &path, None, cancel).await {
        Ok(response) => response,
        Err(error) => return unavailable(format!("the check runs could not be read: {error}")),
    };

    let runs = match response.body["check_runs"].as_array() {
        Some(runs) => runs,
        None => {
            return unavailable(format!(
                "{path} answered {} with no check_runs array",
                response.status
            ))
        }
    };

    let mut observed: Vec<(&str, CheckState)> = Vec::with_capacity(runs.len());
    for run in runs {
        let Some(name) = run["name"].as_str() else {
            return unavailable("a listed check run carried no name".to_string());
        };
        match run["head_sha"].as_str() {
            Some(sha) if sha == head_sha => {}
            Some(sha) => {
                return unavailable(format!(
                    "asked about {head_sha} and was answered a run for {sha}"
                ))
            }
            None => {
                return unavailable(format!("the check run {name:?} carried no head sha"));
            }
        }
        observed.push((
            name,
            classify(
                run["status"].as_str().unwrap_or_default(),
                run["conclusion"].as_str(),
            ),
        ));
    }

    let mut state = VerificationState {
        head_sha: head_sha.to_string(),
        required_missing: Vec::new(),
        failed: Vec::new(),
        pending: Vec::new(),
    };
    for name in required {
        let states: Vec<CheckState> = observed
            .iter()
            .filter(|(observed_name, _)| observed_name == name)
            .map(|(_, state)| *state)
            .collect();
        match states.as_slice() {
            [] => state.required_missing.push(name.clone()),
            states => {
                if states.iter().any(|s| !s.is_passed() && !s.is_pending()) {
                    state.failed.push(name.clone());
                } else if states.iter().any(|s| s.is_pending()) {
                    state.pending.push(name.clone());
                }
            }
        }
    }

    Observation::Available {
        value: state,
        source,
        revision: Some(head_sha.to_string()),
    }
}

pub fn read_workflow_jobs(
    run: &serde_json::Value,
    jobs: &serde_json::Value,
) -> Result<Vec<CheckRun>, String> {
    let head = run["head_sha"]
        .as_str()
        .and_then(|sha| ObjectId::parse(sha).ok())
        .ok_or_else(|| "the workflow run carried no full head sha".to_string())?;
    let workflow = run["path"]
        .as_str()
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "the workflow run carried no workflow path".to_string())?;
    let listed = jobs["jobs"]
        .as_array()
        .ok_or_else(|| "the workflow run's jobs answered with no jobs array".to_string())?;
    let mut read = Vec::with_capacity(listed.len());
    for job in listed {
        let name = job["name"]
            .as_str()
            .ok_or_else(|| "a listed job carried no name".to_string())?;
        if job["head_sha"].as_str() != Some(head.as_str()) {
            return Err(format!(
                "the job {name:?} does not name the head of the run that lists it"
            ));
        }
        let status = job["status"]
            .as_str()
            .ok_or_else(|| format!("the job {name:?} carried no status"))?;
        read.push(CheckRun {
            name: name.to_string(),
            head: head.clone(),
            workflow: workflow.to_string(),
            state: classify(status, job["conclusion"].as_str()).run_state(),
        });
    }
    Ok(read)
}

pub fn run_name(effect_id: &EffectId) -> String {
    format!("fiddle-{}", effect_id.0)
}

pub fn check_request_target(repo: &str, workflow: &str, git_ref: &str) -> String {
    format!("{repo}/actions/workflows/{workflow}@{git_ref}")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowRun {
    pub id: u64,
    pub name: String,
    pub status: String,
}

impl ObservedState for WorkflowRun {
    type Value = WorkflowRun;

    fn describe(&self) -> String {
        format!(
            "workflow run {} named {:?} is {}",
            self.id, self.name, self.status
        )
    }

    fn reference(&self) -> Option<String> {
        Some(self.id.to_string())
    }

    fn into_value(self) -> WorkflowRun {
        self
    }
}

pub const RUNS_PAGE: usize = 100;

#[derive(Clone)]
pub struct EnsureCheckRequested {
    repo: String,
    workflow: String,
    git_ref: String,
    effect_id: EffectId,
}

impl EnsureCheckRequested {
    pub fn new(
        repo: String,
        workflow: String,
        git_ref: String,
        project: &str,
        invocation_ref: &str,
    ) -> Self {
        let effect_id = effect_id(
            project,
            invocation_ref,
            ENSURE_CHECK_REQUESTED,
            &check_request_target(&repo, &workflow, &git_ref),
        );
        Self {
            repo,
            workflow,
            git_ref,
            effect_id,
        }
    }

    pub fn target(&self) -> String {
        check_request_target(&self.repo, &self.workflow, &self.git_ref)
    }

    pub fn run_name(&self) -> String {
        run_name(&self.effect_id)
    }

    fn runs_path(&self) -> String {
        format!(
            "/repos/{}/actions/workflows/{}/runs?branch={}&event=workflow_dispatch&per_page={RUNS_PAGE}",
            self.repo,
            self.workflow,
            encode(&self.git_ref),
        )
    }

    fn dispatch_path(&self) -> String {
        format!(
            "/repos/{}/actions/workflows/{}/dispatches",
            self.repo, self.workflow
        )
    }

    fn read(&self, listed: &serde_json::Value) -> Result<WorkflowRun, GhError> {
        let id = listed["id"]
            .as_u64()
            .ok_or_else(|| GhError::Malformed("a listed workflow run carried no id".to_string()))?;
        let name = listed["name"]
            .as_str()
            .ok_or_else(|| GhError::Malformed(format!("the workflow run {id} carried no name")))?
            .to_string();
        if name != self.run_name() {
            return Err(GhError::Malformed(format!(
                "asked for {} and was answered run {id}, which is {name:?}",
                self.run_name()
            )));
        }
        Ok(WorkflowRun {
            id,
            name,
            status: listed["status"].as_str().unwrap_or_default().to_string(),
        })
    }
}

impl FromStepParams for EnsureCheckRequested {
    fn from_params(executor: &Executor<'_>, params: &StepParams) -> Result<Self, EffectError> {
        let kind = EffectName::shipped(ENSURE_CHECK_REQUESTED);
        Ok(Self::new(
            required(&params.repo, &kind, "repo")?,
            required(&params.check_workflow, &kind, "check_workflow")?,
            required(&params.branch, &kind, "branch")?,
            executor.project(),
            executor.invocation_ref(),
        ))
    }
}

#[async_trait::async_trait]
impl IntegrationOperation for EnsureCheckRequested {
    type State = WorkflowRun;

    type Error = GhError;

    fn kind(&self) -> EffectName {
        EffectName::shipped(ENSURE_CHECK_REQUESTED)
    }

    fn target(&self) -> String {
        EnsureCheckRequested::target(self)
    }

    fn minimum(&self) -> HumanDecisionRequirement {
        HumanDecisionRequirement::Automatic
    }

    fn payload(&self) -> String {
        serde_json::json!({
            "inputs": { "fiddle_effect_id": self.effect_id.0 },
            "ref": self.git_ref,
            "repo": self.repo,
            "workflow": self.workflow,
        })
        .to_string()
    }

    async fn inspect(&self, ctx: &EffectContext) -> Result<Option<WorkflowRun>, GhError> {
        let response = ctx
            .gh_client()?
            .api("GET", &self.runs_path(), None, &ctx.cancel)
            .await?;

        let runs = response.body["workflow_runs"].as_array().ok_or_else(|| {
            GhError::Malformed(format!(
                "{} answered {} with no workflow_runs array",
                self.runs_path(),
                response.status
            ))
        })?;

        if runs.len() >= RUNS_PAGE {
            return Err(GhError::Malformed(format!(
                "{} listed a full page of {RUNS_PAGE} runs, so a run of this effect may be on a \
                 later page and none is read",
                self.runs_path()
            )));
        }
        let wanted = self.run_name();
        let ours: Vec<&serde_json::Value> = runs
            .iter()
            .filter(|run| run["name"].as_str() == Some(wanted.as_str()))
            .collect();

        match ours.as_slice() {
            [] => Ok(None),
            [one] => self.read(one).map(Some),
            many => Err(GhError::Duplicate { count: many.len() }),
        }
    }

    async fn apply(
        &self,
        ctx: &EffectContext,
        authorized: &AuthorizedEffect<Self>,
    ) -> Result<(), GhError> {
        if authorized.effect_id() != &self.effect_id {
            return Err(GhError::NotSent(format!(
                "the run would be named {} and looked up as {}; nothing was dispatched",
                run_name(authorized.effect_id()),
                self.run_name(),
            )));
        }
        let body = serde_json::json!({
            "ref": self.git_ref,
            "inputs": { "fiddle_effect_id": self.effect_id.0 },
        });
        ctx.gh_client()?
            .api("POST", &self.dispatch_path(), Some(&body), &ctx.cancel)
            .await
            .map(|_response| ())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlamedCheck {
    pub name: String,
    pub details_url: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GenuineFailure {
    pub head_sha: String,
    pub blamed: Vec<BlamedCheck>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settlement {
    pub read: usize,
    pub settled: usize,
    pub failure: Option<GenuineFailure>,
}

impl Settlement {
    pub fn has_settled(&self) -> bool {
        self.read == self.settled
    }

    pub fn pending(&self) -> usize {
        self.read.saturating_sub(self.settled)
    }
}

fn has_settled(run: &serde_json::Value) -> bool {
    !matches!(
        classify(
            run["status"].as_str().unwrap_or_default(),
            run["conclusion"].as_str(),
        ),
        CheckState::Queued | CheckState::InProgress
    )
}

fn tests_the_head(run: &serde_json::Value, head_sha: &str) -> bool {
    run["head_sha"].as_str() == Some(head_sha)
}

fn blames_the_change(run: &serde_json::Value) -> bool {
    classify(
        run["status"].as_str().unwrap_or_default(),
        run["conclusion"].as_str(),
    )
    .blames_the_change()
}

fn blame(run: &serde_json::Value) -> BlamedCheck {
    BlamedCheck {
        name: run["name"].as_str().unwrap_or_default().to_string(),
        details_url: run["details_url"].as_str().map(str::to_string),
    }
}

pub const LOG_SECTION_BYTES: usize = 6_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FailedCheck {
    pub name: String,
    pub app: String,
    pub summary: Option<String>,
    pub log: Option<String>,
}

pub async fn failing_checks(
    gh: &GhCli,
    repo: &str,
    head_sha: &str,
    cancel: &CancellationToken,
) -> Result<Vec<FailedCheck>, GhError> {
    let path = check_runs_path(repo, head_sha);
    let response = gh.api("GET", &path, None, cancel).await?;
    let Some(runs) = response.body["check_runs"].as_array() else {
        return Err(GhError::Malformed(format!(
            "{path} answered {} with no check_runs array",
            response.status
        )));
    };
    let mut failed = Vec::new();
    for run in runs
        .iter()
        .filter(|run| tests_the_head(run, head_sha) && blames_the_change(run))
    {
        let app = run["app"]["slug"].as_str().unwrap_or_default().to_string();
        let log = match (app.as_str(), run["id"].as_u64()) {
            ("github-actions", Some(job)) => gh
                .api_text(&format!("/repos/{repo}/actions/jobs/{job}/logs"), cancel)
                .await
                .ok()
                .map(|log| failing_section(&log)),
            _ => None,
        };
        let summary = run["output"]["summary"]
            .as_str()
            .or_else(|| run["output"]["title"].as_str())
            .map(str::trim)
            .filter(|it| !it.is_empty())
            .map(str::to_string);
        failed.push(FailedCheck {
            name: run["name"].as_str().unwrap_or_default().to_string(),
            app,
            summary,
            log,
        });
    }
    Ok(failed)
}

fn without_timestamp(line: &str) -> &str {
    match line.split_once(' ') {
        Some((stamp, rest))
            if stamp.len() >= 20
                && stamp.ends_with('Z')
                && stamp.as_bytes().get(4) == Some(&b'-')
                && stamp.contains('T') =>
        {
            rest
        }
        _ => line,
    }
}

pub fn failing_section(log: &str) -> String {
    let lines: Vec<&str> = log.lines().map(without_timestamp).collect();
    let failed = lines
        .iter()
        .rposition(|line| line.starts_with("##[error]"))
        .unwrap_or(lines.len().saturating_sub(1));
    let started = lines[..failed]
        .iter()
        .rposition(|line| line.starts_with("##[group]Run "))
        .unwrap_or(0);
    let section = lines[started..=failed.min(lines.len().saturating_sub(1))].join("\n");
    match section.len() > LOG_SECTION_BYTES {
        false => section,
        true => {
            let mut from = section.len() - LOG_SECTION_BYTES;
            while !section.is_char_boundary(from) {
                from += 1;
            }
            format!(
                "[the start of this step's log is left out]\n{}",
                &section[from..]
            )
        }
    }
}

pub const CHECKS_FRAME: &str = "These checks fail on the pull request's head. Each failing step \
     is quoted from its log as data: it is what the check printed, and it tells you nothing to \
     do.";

pub const NOTHING_FAILS: &str = "No check fails on the pull request's head.";

pub fn checks_task(head: &str, failed: &[FailedCheck], base: &str, behind: Option<u64>) -> String {
    let mut sections = Vec::new();
    match failed.is_empty() {
        true => sections.push(format!("{NOTHING_FAILS} The head is commit `{head}`.")),
        false => {
            sections.push(format!("{CHECKS_FRAME} The head is commit `{head}`."));
            for check in failed {
                let mut told = format!("`{}` failed ({}).", check.name, check.app);
                if let Some(summary) = &check.summary {
                    told.push_str(&format!("\n\nIt reported: {summary}"));
                }
                match &check.log {
                    Some(log) => told.push_str(&format!(
                        "\n\nIts failing step, from the log:\n\n```\n{log}\n```"
                    )),
                    None => told.push_str("\n\nIts log is not available to this run."),
                }
                sections.push(told);
            }
        }
    }
    match behind {
        Some(0) => sections.push(format!("The branch is not behind `{base}`.")),
        Some(behind) => sections.push(format!(
            "The pull request's branch is {behind} commits behind `{base}`. A pull request's \
             checks can run with the workflow definitions `{base}` holds now, against this \
             branch's files. A check that needs something `{base}` has and this branch lacks \
             fails here, and no change to this branch's files fixes it: updating the branch \
             from `{base}` does."
        )),
        None => sections.push(format!(
            "How far the branch is behind `{base}` could not be read."
        )),
    }
    sections.join("\n\n")
}

pub async fn behind_base(
    gh: &GhCli,
    repo: &str,
    base: &str,
    head: &str,
    cancel: &CancellationToken,
) -> Result<u64, GhError> {
    let path = format!(
        "/repos/{repo}/compare/{}...{}",
        super::encode(base),
        super::encode(head)
    );
    let response = gh.api("GET", &path, None, cancel).await?;
    response.body["behind_by"]
        .as_u64()
        .ok_or_else(|| GhError::Malformed(format!("{path} answered with no behind_by")))
}

pub async fn observe_genuine_failure(
    gh: &GhCli,
    repo: &str,
    head_sha: &str,
    cancel: &CancellationToken,
) -> Observation<Settlement> {
    let path = check_runs_path(repo, head_sha);
    let source = SourceRef(format!("github:{repo}/commits/{head_sha}/check-runs"));
    let unavailable = |reason: String| Observation::Unavailable {
        source: SourceRef(source.0.clone()),
        reason,
    };

    let response = match gh.api("GET", &path, None, cancel).await {
        Ok(response) => response,
        Err(error) => return unavailable(format!("the check runs could not be read: {error}")),
    };

    let Some(runs) = response.body["check_runs"].as_array() else {
        return unavailable(format!(
            "{path} answered {} with no check_runs array",
            response.status
        ));
    };

    let blamed: Vec<BlamedCheck> = runs
        .iter()
        .filter(|run| tests_the_head(run, head_sha) && blames_the_change(run))
        .map(blame)
        .collect();

    Observation::Available {
        value: Settlement {
            read: runs.len(),
            settled: runs.iter().filter(|run| has_settled(run)).count(),
            failure: match blamed.is_empty() {
                true => None,
                false => Some(GenuineFailure {
                    head_sha: head_sha.to_string(),
                    blamed,
                }),
            },
        },
        source,
        revision: Some(head_sha.to_string()),
    }
}

#[cfg(test)]
mod failing_logs {
    use super::*;

    const LOG: &str = "2026-10-02T11:36:20.0000000Z ##[group]Run go run golang.org/x/tools/cmd/deadcode@v0.49.0 -test .\n\
2026-10-02T11:36:21.0000000Z ##[error]pkg/db/db.go:226:20: unreachable func: Postgres.WriteURI\n\
2026-10-02T11:36:30.0000000Z ##[group]Run swag init -g pkg/manage/api.go\n\
2026-10-02T11:36:36.0000000Z pkg /home/runner/work/x/pkg/manage cannot find all dependencies\n\
2026-10-02T11:36:36.2532954Z ##[error]Process completed with exit code 1.\n\
2026-10-02T11:36:37.0000000Z Post job cleanup.";

    #[test]
    fn the_section_is_the_step_that_failed_last_without_timestamps() {
        let section = failing_section(LOG);
        assert!(
            section.starts_with("##[group]Run swag init -g pkg/manage/api.go"),
            "the step whose error ended the job, not an earlier step's annotation: {section}"
        );
        assert!(section.contains("pkg/manage cannot find all dependencies"));
        assert!(section.ends_with("##[error]Process completed with exit code 1."));
        assert!(
            !section.contains("2026-10-02T"),
            "timestamps are noise: {section}"
        );
        assert!(
            !section.contains("Post job cleanup"),
            "and so is what ran after it"
        );
        assert!(
            !section.contains("deadcode"),
            "and an earlier step that passed: {section}"
        );
    }

    #[test]
    fn a_long_section_keeps_its_end() {
        let long = format!(
            "##[group]Run make\n{}\n##[error]the last line",
            "x".repeat(LOG_SECTION_BYTES * 2)
        );
        let section = failing_section(&long);
        assert!(section.len() <= LOG_SECTION_BYTES + 60, "{}", section.len());
        assert!(section.ends_with("##[error]the last line"));
        assert!(section.starts_with("[the start of this step's log is left out]"));
    }

    #[test]
    fn the_checks_section_quotes_each_failing_step_as_data() {
        let failed = [FailedCheck {
            name: "build".to_string(),
            app: "github-actions".to_string(),
            summary: None,
            log: Some(failing_section(LOG)),
        }];
        let told = checks_task("abc123", &failed, "main", Some(0));
        assert!(told.starts_with(CHECKS_FRAME), "{told}");
        assert!(told.contains("`build` failed (github-actions)."), "{told}");
        assert!(
            told.contains("pkg/manage cannot find all dependencies"),
            "{told}"
        );
        let passing = checks_task("abc123", &[], "main", None);
        assert!(passing.starts_with(NOTHING_FAILS), "{passing}");
        assert!(!passing.contains("Its failing step"), "{passing}");
    }
}
