use std::collections::BTreeMap;
use std::io::Write;
use std::num::NonZeroUsize;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use fiddle_core::{AttemptId, DefinitionDigest, Digest, RequestKey};
use tokio_util::sync::CancellationToken;

use super::agent_profile::{ProfileRefusal, Selected, Sensor};
use super::artifact::{ArtifactKind, ArtifactRef, ObjectId, ObjectReader, ResolvedArtifact};
use super::context::AttemptContext;
use super::docker_worker::{DockerWorker, ExecRefusal, WorkerError};
use super::worker::{ConfinedSpec, WorkerPort};
use crate::agent::account::RequestAccount;
use crate::evaluate::{self, Check, Contract, Evaluation, InWorker, InWorkspace, Outcome, Success};
use crate::git::repository_command;
use crate::workspace::command::host_program;
use crate::workspace::{Workspace, WorkspaceError, WorkspacePath};

const BINDING: &str = "acceptance.binding";
const RULES: &str = "acceptance.rules";
const VALIDATOR: &str = "acceptance.validator";
const ENVIRONMENT: &str = "acceptance.environment";
const PROGRAM: &str = "acceptance.program";
const TRUSTED_HOST: &str = "trusted_host";
const CONFINED: &str = "confined";
const HOME: &str = "HOME";
const NO_SCANNER: &str =
    "an image scanner, and the confined evaluation worker runs exit-status checks only";
const EVALUATION: &str = "evaluation";
const REGULAR: &str = "100644";
const EXECUTABLE: &str = "100755";

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationBinding {
    pub candidate: ArtifactRef,
    pub requirements: Digest,
    pub rules: Digest,
    pub validator: DefinitionDigest,
    pub environment: Digest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundField {
    Candidate,
    Requirements,
    Rules,
    Validator,
    Environment,
}

impl EvaluationBinding {
    pub fn digest(&self) -> Digest {
        let EvaluationBinding {
            candidate,
            requirements,
            rules,
            validator,
            environment,
        } = self;
        Digest::of_fields(
            BINDING,
            &[
                candidate.kind.as_str().as_bytes(),
                candidate.object.as_str().as_bytes(),
                &candidate.digest.0,
                &requirements.0,
                &rules.0,
                &validator.0 .0,
                &environment.0,
            ],
        )
    }

    pub fn changed(&self, current: &EvaluationBinding) -> Vec<BoundField> {
        let EvaluationBinding {
            candidate,
            requirements,
            rules,
            validator,
            environment,
        } = self;
        [
            (BoundField::Candidate, *candidate != current.candidate),
            (
                BoundField::Requirements,
                *requirements != current.requirements,
            ),
            (BoundField::Rules, *rules != current.rules),
            (BoundField::Validator, *validator != current.validator),
            (BoundField::Environment, *environment != current.environment),
        ]
        .into_iter()
        .filter(|(_, moved)| *moved)
        .map(|(field, _)| field)
        .collect()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Oracle {
    pub base: ObjectId,
    pub root: WorkspacePath,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OracleFile {
    pub path: String,
    pub executable: bool,
    pub content: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SemanticReview {
    NotDeclared,
    Required { clauses: Vec<String> },
}

#[derive(Clone, Debug)]
pub struct Validator {
    pub checks: Vec<Check>,
    pub review: SemanticReview,
}

impl Validator {
    pub fn digest(&self) -> Result<DefinitionDigest, AcceptanceError> {
        if self.checks.is_empty() {
            return Err(AcceptanceError::NoChecks);
        }
        let mut fields: Vec<Vec<u8>> = vec![self.checks.len().to_string().into_bytes()];
        for check in &self.checks {
            fields.push(check.program.clone().into_bytes());
            fields.push(check.success.as_str().as_bytes().to_vec());
            fields.push(check.args.len().to_string().into_bytes());
            fields.extend(check.args.iter().map(|arg| arg.clone().into_bytes()));
        }
        match &self.review {
            SemanticReview::NotDeclared => fields.push(b"not_declared".to_vec()),
            SemanticReview::Required { clauses } => {
                fields.push(b"required".to_vec());
                fields.push(clauses.len().to_string().into_bytes());
                fields.extend(clauses.iter().map(|clause| clause.clone().into_bytes()));
            }
        }
        let fields: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
        Ok(DefinitionDigest(Digest::of_fields(VALIDATOR, &fields)))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct FileChange {
    pub path: String,
    pub added: Option<u64>,
    pub deleted: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct CheckFact {
    pub name: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub outcome: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct RuntimeFacts {
    pub base: ObjectId,
    pub candidate: ObjectId,
    pub files: Vec<FileChange>,
    pub oracle_edits: Vec<String>,
    pub checks: Vec<CheckFact>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Conclusion {
    Satisfied,
    Unsatisfied,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Judgment {
    pub conclusion: Conclusion,
    pub rationale: String,
    pub uncertainty: String,
    pub dispositions: Vec<String>,
}

pub struct ReviewRequest<'a> {
    pub binding: &'a EvaluationBinding,
    pub subject: Option<&'a str>,
    pub clauses: &'a [String],
    pub facts: &'a RuntimeFacts,
    pub diff: &'a str,
    pub account: Option<&'a RequestAccount>,
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
#[error("{0}")]
pub struct ReviewUnavailable(pub String);

#[async_trait]
pub trait SemanticReviewer: Sync {
    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable>;

    fn debits_account(&self) -> bool {
        false
    }
}

pub async fn review_within(
    reviewer: &dyn SemanticReviewer,
    request: &ReviewRequest<'_>,
) -> Result<Judgment, ReviewUnavailable> {
    match (request.account, reviewer.debits_account()) {
        (Some(account), false) => Err(ReviewUnavailable(format!(
            "the semantic reviewer does not debit its model requests, so it does not run under \
             the attempt envelope {}",
            account.envelope()
        ))),
        _ => reviewer.review(request).await,
    }
}

pub struct Job<'a> {
    pub repository: &'a Path,
    pub candidate: &'a ObjectId,
    pub root: &'a WorkspacePath,
    pub oracle: &'a [OracleFile],
    pub checks: &'a [Check],
}

pub struct WorkerRun {
    pub environment: Digest,
    pub checks: Vec<CheckFact>,
}

#[async_trait]
pub trait AcceptanceWorker: Sync {
    fn environment(&self, checks: &[Check]) -> Digest;

    async fn run(&self, job: &Job<'_>) -> Result<WorkerRun, AcceptanceError>;
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Accepted,
    Rejected { failed: Vec<String> },
    Unsatisfied,
}

#[derive(Clone, Debug)]
pub struct Evaluated {
    pub binding: EvaluationBinding,
    pub facts: RuntimeFacts,
    pub judgment: Option<Judgment>,
    pub verdict: Verdict,
}

impl Evaluated {
    pub fn evidence(&self) -> Result<Vec<u8>, AcceptanceError> {
        serde_json::to_vec(&serde_json::json!({
            "binding": self.binding,
            "observed": self.facts,
            "judged": self.judgment,
            "verdict": self.verdict,
        }))
        .map_err(|error| AcceptanceError::Evidence(error.to_string()))
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum AcceptanceError {
    #[error(
        "the candidate reference names a {0} artifact; an evaluation binds a candidate commit"
    )]
    NotACandidate(&'static str),

    #[error("the candidate {object} cannot be evaluated: it is {state}")]
    Candidate {
        object: ObjectId,
        state: &'static str,
    },

    #[error("the approved base {0} is not a commit of the repository")]
    Base(ObjectId),

    #[error("the approved base holds no acceptance file under `{0}`")]
    EmptyOracle(String),

    #[error(
        "the acceptance entry `{path}` has Git mode {mode}; the oracle holds only regular files"
    )]
    OracleEntry { path: String, mode: String },

    #[error(
        "the candidate replaces a parent directory of `{0}`, so the approved oracle cannot be \
         installed in its evaluation workspace"
    )]
    Shadowed(String),

    #[error("the validator declares no check, so nothing independent accepts the candidate")]
    NoChecks,

    #[error(
        "the check program `{0}` is a path in the candidate tree outside the oracle root; \
         a check runs a host program or a program of the approved oracle"
    )]
    CandidateProgram(String),

    #[error("a check changed the installed acceptance file `{0}` while the gate ran")]
    OracleChanged(String),

    #[error("git {operation} did not answer for the repository (exit {status:?})")]
    Git {
        operation: &'static str,
        status: Option<i32>,
    },

    #[error("the evaluation workspace cannot be prepared: {0}")]
    Workspace(String),

    #[error("the evaluation was cancelled, so the candidate was neither accepted nor rejected")]
    Cancelled,

    #[error("the declared semantic review gave no judgment: {0}")]
    Review(String),

    #[error("the evaluation evidence does not serialize: {0}")]
    Evidence(String),

    #[error(
        "the check `{check}` needs {input}, so the candidate was neither accepted nor rejected; \
         the evaluation worker keeps its mounts and its network as declared, so provision the \
         dependency in the pinned image before the run"
    )]
    Unavailable { check: String, input: &'static str },
}

impl AcceptanceError {
    pub fn kind(&self) -> &'static str {
        match self {
            AcceptanceError::NotACandidate(_) => "not_a_candidate",
            AcceptanceError::Candidate { .. } => "candidate",
            AcceptanceError::Base(_) => "base",
            AcceptanceError::EmptyOracle(_) => "empty_oracle",
            AcceptanceError::OracleEntry { .. } => "oracle_entry",
            AcceptanceError::Shadowed(_) => "shadowed",
            AcceptanceError::NoChecks => "no_checks",
            AcceptanceError::CandidateProgram(_) => "candidate_program",
            AcceptanceError::OracleChanged(_) => "oracle_changed",
            AcceptanceError::Git { .. } => "git",
            AcceptanceError::Workspace(_) => "workspace",
            AcceptanceError::Cancelled => "cancelled",
            AcceptanceError::Review(_) => "review",
            AcceptanceError::Evidence(_) => "evidence",
            AcceptanceError::Unavailable { .. } => "unavailable_input",
        }
    }
}

pub struct Request<'a> {
    pub repository: &'a Path,
    pub candidate: &'a ArtifactRef,
    pub requirements: &'a RequestKey,
    pub subject: Option<&'a str>,
    pub oracle: &'a Oracle,
    pub validator: &'a Validator,
    pub account: Option<&'a RequestAccount>,
}

pub async fn accept(
    request: &Request<'_>,
    worker: &dyn AcceptanceWorker,
    reviewer: &dyn SemanticReviewer,
) -> Result<Evaluated, AcceptanceError> {
    let validator = request.validator.digest()?;
    for check in &request.validator.checks {
        approved_program(&check.program, &request.oracle.root)?;
    }
    let candidate = resolved_candidate(request.repository, request.candidate)?;
    let oracle = read_oracle(request.repository, request.oracle)?;
    let rules = rules_digest(&request.oracle.root, &oracle);
    let files = changed_files(request.repository, &request.oracle.base, &candidate)?;
    let oracle_edits = files
        .iter()
        .filter(|file| beneath(&file.path, &request.oracle.root))
        .map(|file| file.path.clone())
        .collect();
    let ran = worker
        .run(&Job {
            repository: request.repository,
            candidate: &candidate,
            root: &request.oracle.root,
            oracle: &oracle,
            checks: &request.validator.checks,
        })
        .await?;
    let binding = EvaluationBinding {
        candidate: request.candidate.clone(),
        requirements: request.requirements.0,
        rules,
        validator,
        environment: ran.environment,
    };
    let facts = RuntimeFacts {
        base: request.oracle.base.clone(),
        candidate,
        files,
        oracle_edits,
        checks: ran.checks,
    };
    let failed: Vec<String> = facts
        .checks
        .iter()
        .filter(|check| !check.passed)
        .map(|check| check.name.clone())
        .collect();
    let (judgment, verdict) = match (&request.validator.review, failed.is_empty()) {
        (_, false) => (None, Verdict::Rejected { failed }),
        (SemanticReview::NotDeclared, true) => (None, Verdict::Accepted),
        (SemanticReview::Required { clauses }, true) => {
            let diff = candidate_diff(request.repository, &facts.base, &facts.candidate)?;
            let judgment = review_within(
                reviewer,
                &ReviewRequest {
                    binding: &binding,
                    subject: request.subject,
                    clauses,
                    facts: &facts,
                    diff: &diff,
                    account: request.account,
                },
            )
            .await
            .map_err(|unavailable| AcceptanceError::Review(unavailable.0))?;
            let verdict = match judgment.conclusion {
                Conclusion::Satisfied => Verdict::Accepted,
                Conclusion::Unsatisfied => Verdict::Unsatisfied,
            };
            (Some(judgment), verdict)
        }
    };
    Ok(Evaluated {
        binding,
        facts,
        judgment,
        verdict,
    })
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct GateFailure {
    pub verdict: Verdict,
    pub failed: Vec<CheckFact>,
    pub unproved: Vec<String>,
}

impl GateFailure {
    pub fn read(value: &serde_json::Value) -> Option<GateFailure> {
        let strings = |value: &serde_json::Value| -> Option<Vec<String>> {
            value
                .as_array()?
                .iter()
                .map(|entry| entry.as_str().map(str::to_string))
                .collect()
        };
        let verdict = match &value["verdict"] {
            serde_json::Value::String(name) if name == "accepted" => Verdict::Accepted,
            serde_json::Value::String(name) if name == "unsatisfied" => Verdict::Unsatisfied,
            rejected => Verdict::Rejected {
                failed: strings(&rejected.get("rejected")?["failed"])?,
            },
        };
        let failed = value["failed"]
            .as_array()?
            .iter()
            .map(|check| {
                Some(CheckFact {
                    name: check["name"].as_str()?.to_string(),
                    passed: check["passed"].as_bool()?,
                    exit_code: match &check["exit_code"] {
                        serde_json::Value::Null => None,
                        code => Some(i32::try_from(code.as_i64()?).ok()?),
                    },
                    outcome: ["finished", "scanned", "no_artefact", "not_run"]
                        .into_iter()
                        .find(|outcome| check["outcome"] == *outcome)?,
                })
            })
            .collect::<Option<Vec<CheckFact>>>()?;
        Some(GateFailure {
            verdict,
            failed,
            unproved: strings(&value["unproved"])?,
        })
    }

    pub fn of(evaluated: &Evaluated, review: &SemanticReview) -> GateFailure {
        let unproved = match (&evaluated.verdict, review) {
            (Verdict::Unsatisfied, SemanticReview::Required { clauses }) => clauses.clone(),
            _ => Vec::new(),
        };
        GateFailure {
            verdict: evaluated.verdict.clone(),
            unproved,
            failed: evaluated
                .facts
                .checks
                .iter()
                .filter(|check| !check.passed)
                .cloned()
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Reading {
    pub sensor: String,
    pub clauses: Vec<String>,
    pub check: CheckFact,
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum SensorRefused {
    #[error("the selected agent profile does not offer the requested sensor")]
    NotOffered,

    #[error(transparent)]
    Acceptance(#[from] AcceptanceError),
}

pub struct Sensors<'a> {
    repository: &'a Path,
    oracle: &'a Oracle,
    offered: &'a [Sensor],
    worker: &'a dyn AcceptanceWorker,
}

impl Sensors<'_> {
    pub fn offered(&self) -> Vec<&str> {
        self.offered
            .iter()
            .map(|sensor| sensor.name.as_str())
            .collect()
    }

    pub async fn sense(
        &self,
        name: &str,
        candidate: &ArtifactRef,
    ) -> Result<Reading, SensorRefused> {
        let sensor = self
            .offered
            .iter()
            .find(|sensor| sensor.name == name)
            .ok_or(SensorRefused::NotOffered)?;
        approved_program(&sensor.check.program, &self.oracle.root)?;
        let candidate = resolved_candidate(self.repository, candidate)?;
        let oracle = read_oracle(self.repository, self.oracle)?;
        let ran = self
            .worker
            .run(&Job {
                repository: self.repository,
                candidate: &candidate,
                root: &self.oracle.root,
                oracle: &oracle,
                checks: std::slice::from_ref(&sensor.check),
            })
            .await?;
        let check = ran
            .checks
            .into_iter()
            .next()
            .ok_or(AcceptanceError::NoChecks)?;
        Ok(Reading {
            sensor: sensor.name.clone(),
            clauses: sensor.clauses.clone(),
            check,
        })
    }
}

pub struct Turn<'a> {
    pub attempt: u32,
    pub sensors: &'a Sensors<'a>,
    pub failure: Option<&'a GateFailure>,
    pub account: Option<&'a RequestAccount>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NoCandidate;

#[async_trait]
pub trait Developer: Sync {
    async fn attempt(&self, turn: &Turn<'_>) -> Result<ArtifactRef, NoCandidate>;

    fn debits_account(&self) -> bool {
        false
    }
}

#[async_trait]
pub trait DraftSensors: Sync {
    fn offered(&self) -> Vec<&str>;

    async fn sense(&self, name: &str, draft: &serde_json::Value) -> Result<Reading, SensorRefused>;
}

pub struct Draft<'a> {
    pub input: &'a serde_json::Value,
    pub attempt: u32,
    pub failure: Option<&'a GateFailure>,
    pub account: Option<&'a RequestAccount>,
    pub sensors: &'a dyn DraftSensors,
    pub context: Option<&'a AttemptContext>,
}

#[async_trait]
pub trait Drafter: Sync {
    async fn draft(&self, draft: &Draft<'_>) -> Result<serde_json::Value, String>;

    fn debits_account(&self) -> bool {
        false
    }
}

pub struct Development<'a> {
    pub repository: &'a Path,
    pub requirements: &'a RequestKey,
    pub subject: Option<&'a str>,
    pub oracle: &'a Oracle,
    pub validator: &'a Validator,
    pub profile: &'a Selected,
    pub account: Option<&'a RequestAccount>,
}

#[derive(Clone, Debug)]
pub struct Developed {
    pub attempts: Vec<Evaluated>,
}

impl Developed {
    pub fn accepted(&self) -> Option<&Evaluated> {
        self.attempts
            .last()
            .filter(|evaluated| evaluated.verdict == Verdict::Accepted)
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum DevelopmentError {
    #[error(transparent)]
    Profile(#[from] ProfileRefusal),

    #[error(
        "the producer does not debit its model requests, so it does not run under the attempt \
         envelope {0}"
    )]
    Undebited(Digest),

    #[error("development attempt {0} produced no candidate")]
    NoCandidate(u32),

    #[error(transparent)]
    Acceptance(#[from] AcceptanceError),
}

#[derive(Debug, thiserror::Error)]
#[error("{error}; {} attempts were evaluated before it", .attempts.len())]
pub struct Abandoned {
    pub attempts: Vec<Evaluated>,
    pub error: DevelopmentError,
}

pub struct Resumed {
    pub attempt: u32,
    pub failure: GateFailure,
}

pub async fn develop(
    development: &Development<'_>,
    developer: &dyn Developer,
    worker: &dyn AcceptanceWorker,
    reviewer: &dyn SemanticReviewer,
) -> Result<Developed, Abandoned> {
    develop_from(development, None, developer, worker, reviewer).await
}

pub async fn develop_from(
    development: &Development<'_>,
    resumed: Option<Resumed>,
    developer: &dyn Developer,
    worker: &dyn AcceptanceWorker,
    reviewer: &dyn SemanticReviewer,
) -> Result<Developed, Abandoned> {
    let mut attempts: Vec<Evaluated> = Vec::new();
    match attempted(
        development,
        resumed,
        developer,
        worker,
        reviewer,
        &mut attempts,
    )
    .await
    {
        Ok(()) => Ok(Developed { attempts }),
        Err(error) => Err(Abandoned { attempts, error }),
    }
}

async fn attempted(
    development: &Development<'_>,
    resumed: Option<Resumed>,
    developer: &dyn Developer,
    worker: &dyn AcceptanceWorker,
    reviewer: &dyn SemanticReviewer,
    attempts: &mut Vec<Evaluated>,
) -> Result<(), DevelopmentError> {
    let profile = development.profile;
    profile.admit(development.validator.digest()?)?;
    if let (Some(account), false) = (development.account, developer.debits_account()) {
        return Err(DevelopmentError::Undebited(account.envelope()));
    }
    let sensors = Sensors {
        repository: development.repository,
        oracle: development.oracle,
        offered: profile.sensors(),
        worker,
    };
    let (first, mut failure) = match resumed {
        Some(resumed) => (resumed.attempt, Some(resumed.failure)),
        None => (0, None),
    };
    for attempt in first..=profile.repairs() {
        let candidate = developer
            .attempt(&Turn {
                attempt,
                sensors: &sensors,
                failure: failure.as_ref(),
                account: development.account,
            })
            .await
            .map_err(|NoCandidate| DevelopmentError::NoCandidate(attempt))?;
        let evaluated = accept(
            &Request {
                repository: development.repository,
                candidate: &candidate,
                requirements: development.requirements,
                subject: development.subject,
                oracle: development.oracle,
                validator: development.validator,
                account: development.account,
            },
            worker,
            reviewer,
        )
        .await?;
        let accepted = evaluated.verdict == Verdict::Accepted;
        failure = (!accepted).then(|| GateFailure::of(&evaluated, &development.validator.review));
        attempts.push(evaluated);
        if accepted {
            break;
        }
    }
    Ok(())
}

pub fn rules(repository: &Path, oracle: &Oracle) -> Result<Digest, AcceptanceError> {
    Ok(rules_digest(
        &oracle.root,
        &read_oracle(repository, oracle)?,
    ))
}

fn resolved_candidate(
    repository: &Path,
    candidate: &ArtifactRef,
) -> Result<ObjectId, AcceptanceError> {
    if candidate.kind != ArtifactKind::Candidate {
        return Err(AcceptanceError::NotACandidate(candidate.kind.as_str()));
    }
    let refused = |state| AcceptanceError::Candidate {
        object: candidate.object.clone(),
        state,
    };
    let reader = ObjectReader::new(repository).map_err(|_| refused("unreadable"))?;
    match reader.resolve(candidate) {
        Ok(ResolvedArtifact::Candidate { commit }) => Ok(commit),
        Ok(_) => Err(refused("wrong_type")),
        Err(error) => Err(refused(error.state())),
    }
}

fn read_oracle(repository: &Path, oracle: &Oracle) -> Result<Vec<OracleFile>, AcceptanceError> {
    let base = oracle.base.as_str();
    let kind = git(repository, "cat-file", &["cat-file", "-t", base])?;
    if String::from_utf8_lossy(&kind).trim() != "commit" {
        return Err(AcceptanceError::Base(oracle.base.clone()));
    }
    let root = oracle.root.as_str();
    let listed = git(
        repository,
        "ls-tree",
        &[
            "--literal-pathspecs",
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            base,
            "--",
            root,
        ],
    )?;
    let mut files = Vec::new();
    for entry in listed
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let entry = String::from_utf8_lossy(entry);
        let (head, path) = entry.split_once('\t').ok_or(AcceptanceError::Git {
            operation: "ls-tree",
            status: Some(0),
        })?;
        let fields: Vec<&str> = head.split(' ').collect();
        let [mode, "blob", object] = fields[..] else {
            return Err(AcceptanceError::OracleEntry {
                path: path.to_string(),
                mode: fields.first().unwrap_or(&"").to_string(),
            });
        };
        if mode != REGULAR && mode != EXECUTABLE {
            return Err(AcceptanceError::OracleEntry {
                path: path.to_string(),
                mode: mode.to_string(),
            });
        }
        let content = git(repository, "cat-file", &["cat-file", "blob", object])?;
        files.push(OracleFile {
            path: path.to_string(),
            executable: mode == EXECUTABLE,
            content,
        });
    }
    if files.is_empty() {
        return Err(AcceptanceError::EmptyOracle(root.to_string()));
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

fn rules_digest(root: &WorkspacePath, oracle: &[OracleFile]) -> Digest {
    let mut fields: Vec<&[u8]> = vec![root.as_str().as_bytes()];
    for file in oracle {
        fields.push(file.path.as_bytes());
        fields.push(match file.executable {
            true => EXECUTABLE.as_bytes(),
            false => REGULAR.as_bytes(),
        });
        fields.push(&file.content);
    }
    Digest::of_fields(RULES, &fields)
}

fn candidate_diff(
    repository: &Path,
    base: &ObjectId,
    candidate: &ObjectId,
) -> Result<String, AcceptanceError> {
    let patch = git(
        repository,
        "diff",
        &[
            "diff",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            base.as_str(),
            candidate.as_str(),
        ],
    )?;
    Ok(String::from_utf8_lossy(&patch).into_owned())
}

fn changed_files(
    repository: &Path,
    base: &ObjectId,
    candidate: &ObjectId,
) -> Result<Vec<FileChange>, AcceptanceError> {
    let listed = git(
        repository,
        "diff",
        &[
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            base.as_str(),
            candidate.as_str(),
        ],
    )?;
    let mut files = Vec::new();
    for entry in listed
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let entry = String::from_utf8_lossy(entry);
        let parts: Vec<&str> = entry.splitn(3, '\t').collect();
        let [added, deleted, path] = parts[..] else {
            return Err(AcceptanceError::Git {
                operation: "diff",
                status: Some(0),
            });
        };
        files.push(FileChange {
            path: path.to_string(),
            added: added.parse().ok(),
            deleted: deleted.parse().ok(),
        });
    }
    Ok(files)
}

enum ProgramLocation {
    Host,
    Relative,
    Refused,
}

fn program_location(program: &str) -> ProgramLocation {
    if program.contains('\\') {
        ProgramLocation::Refused
    } else if program.starts_with('/') || !program.contains('/') {
        ProgramLocation::Host
    } else {
        ProgramLocation::Relative
    }
}

fn approved_program(program: &str, root: &WorkspacePath) -> Result<(), AcceptanceError> {
    match program_location(program) {
        ProgramLocation::Host => return Ok(()),
        ProgramLocation::Refused => {
            return Err(AcceptanceError::CandidateProgram(program.to_string()));
        }
        ProgramLocation::Relative => {}
    }
    match WorkspacePath::parse(program) {
        Ok(path) if beneath(path.as_str(), root) => Ok(()),
        _ => Err(AcceptanceError::CandidateProgram(program.to_string())),
    }
}

fn beneath(path: &str, root: &WorkspacePath) -> bool {
    let root = root.as_str();
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn git(
    repository: &Path,
    operation: &'static str,
    args: &[&str],
) -> Result<Vec<u8>, AcceptanceError> {
    let output = repository_command(repository)
        .args(args)
        .output()
        .map_err(|_| AcceptanceError::Git {
            operation,
            status: None,
        })?;
    match output.status.success() {
        true => Ok(output.stdout),
        false => Err(AcceptanceError::Git {
            operation,
            status: output.status.code(),
        }),
    }
}

pub struct TrustedHost {
    scratch: PathBuf,
    timeout: Duration,
    cancel: CancellationToken,
}

impl TrustedHost {
    pub fn new(scratch: &Path, timeout: Duration, cancel: CancellationToken) -> TrustedHost {
        TrustedHost {
            scratch: scratch.to_path_buf(),
            timeout,
            cancel,
        }
    }

    fn digest(&self, checks: &[Check]) -> Digest {
        let mut programs = BTreeMap::new();
        for check in checks {
            let resolved = match program_location(&check.program) {
                ProgramLocation::Refused => "refused".to_string(),
                ProgramLocation::Relative => "oracle".to_string(),
                ProgramLocation::Host => match host_program(&check.program) {
                    Some(path) => match std::fs::read(&path) {
                        Ok(bytes) => {
                            Digest::of_fields(PROGRAM, &[check.program.as_bytes(), &bytes])
                                .to_string()
                        }
                        Err(_) => "unreadable".to_string(),
                    },
                    None => "absent".to_string(),
                },
            };
            programs.insert(check.program.as_str(), resolved);
        }
        let timeout = self.timeout.as_millis().to_string();
        let mut fields: Vec<&[u8]> = vec![TRUSTED_HOST.as_bytes(), timeout.as_bytes()];
        for (program, resolved) in &programs {
            fields.push(program.as_bytes());
            fields.push(resolved.as_bytes());
        }
        Digest::of_fields(ENVIRONMENT, &fields)
    }
}

#[async_trait]
impl AcceptanceWorker for TrustedHost {
    fn environment(&self, checks: &[Check]) -> Digest {
        self.digest(checks)
    }

    async fn run(&self, job: &Job<'_>) -> Result<WorkerRun, AcceptanceError> {
        let scratch = tempfile::Builder::new()
            .prefix("acceptance-")
            .tempdir_in(&self.scratch)
            .map_err(|error| AcceptanceError::Workspace(format!("scratch: {}", error.kind())))?;
        let workspace = Workspace::create_at(
            job.repository,
            scratch.path(),
            &AttemptId(EVALUATION.to_string()),
            job.candidate.as_str(),
            self.cancel.clone(),
        )
        .map_err(unprepared)?;
        let installed = install(workspace.root(), job.root, job.oracle)?;
        let environment = self.digest(job.checks);
        let tree = InWorkspace::checks_only(&workspace, self.timeout);
        let evaluation = evaluate::evaluate(&Contract::of(job.checks.to_vec()), &tree)
            .await
            .map_err(|_| AcceptanceError::Cancelled)?;
        unchanged(&installed, job.oracle)?;
        Ok(WorkerRun {
            environment,
            checks: facts(&evaluation),
        })
    }
}

fn facts(evaluation: &Evaluation) -> Vec<CheckFact> {
    evaluation
        .checks()
        .iter()
        .map(|check| {
            let (outcome, exit_code) = match &check.outcome {
                Outcome::Finished(answered) => ("finished", Some(answered.exit_code)),
                Outcome::Scanned(_) => ("scanned", None),
                Outcome::NoArtefact(_) => ("no_artefact", None),
                Outcome::NotRun(_) => ("not_run", None),
            };
            CheckFact {
                name: check.name.clone(),
                passed: check.passed,
                exit_code,
                outcome,
            }
        })
        .collect()
}

pub struct Confined {
    pub port: Arc<dyn WorkerPort>,
    pub spec: ConfinedSpec,
    pub scratch: PathBuf,
    pub home: PathBuf,
    pub timeout: Duration,
    pub output_bytes: NonZeroUsize,
    pub build_scratch: bool,
    pub cancel: CancellationToken,
}

impl Confined {
    fn digest(&self, checks: &[Check]) -> Digest {
        let spec = &self.spec;
        let bounds = spec.bounds();
        let numbers = [
            bounds.cpus.get(),
            bounds.memory_bytes.get(),
            bounds.pids.get(),
            bounds.tmp_bytes.get(),
            u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
            u64::from(self.build_scratch),
        ]
        .map(|number| number.to_string());
        let programs: std::collections::BTreeSet<&str> =
            checks.iter().map(|check| check.program.as_str()).collect();
        let mut fields: Vec<&[u8]> = vec![
            CONFINED.as_bytes(),
            spec.image().digest().as_bytes(),
            spec.image().id().as_bytes(),
        ];
        fields.extend(numbers.iter().map(|number| number.as_bytes()));
        fields.extend(spec.caches().iter().map(|cache| cache.name.as_bytes()));
        fields.extend(programs.iter().map(|program| program.as_bytes()));
        Digest::of_fields(ENVIRONMENT, &fields)
    }
}

#[async_trait]
impl AcceptanceWorker for Confined {
    fn environment(&self, checks: &[Check]) -> Digest {
        self.digest(checks)
    }

    async fn run(&self, job: &Job<'_>) -> Result<WorkerRun, AcceptanceError> {
        if let Some(scan) = job
            .checks
            .iter()
            .find(|check| check.success == Success::ArtefactWritten)
        {
            return Err(AcceptanceError::Unavailable {
                check: scan.name(),
                input: NO_SCANNER,
            });
        }
        let scratch = tempfile::Builder::new()
            .prefix("acceptance-")
            .tempdir_in(&self.scratch)
            .map_err(|error| AcceptanceError::Workspace(format!("scratch: {}", error.kind())))?;
        let workspace = Workspace::create_at(
            job.repository,
            scratch.path(),
            &AttemptId(EVALUATION.to_string()),
            job.candidate.as_str(),
            self.cancel.clone(),
        )
        .map_err(unprepared)?;
        let home = self.home.display().to_string();
        let env = move |name: &str| (name == HOME).then(|| home.clone());
        let worker = DockerWorker::evaluating(
            self.port.clone(),
            &self.spec,
            workspace,
            job.root,
            job.oracle,
            self.build_scratch,
            self.output_bytes,
            &env,
        )
        .await
        .map_err(unlaunched)?;
        let tree = InWorker::new(worker, self.timeout);
        let evaluated = evaluate::evaluate(&Contract::of(job.checks.to_vec()), &tree).await;
        let (mut worker, refused) = tree.into_parts();
        let held = worker.fixed_held();
        let ended = worker.end().await;
        let evaluation = match (refused, evaluated) {
            (Some((check, refused)), _) => return Err(unanswered(check, refused)),
            (None, Err(_)) => return Err(AcceptanceError::Cancelled),
            (None, Ok(evaluation)) => evaluation,
        };
        held?;
        ended.map_err(unlaunched)?;
        Ok(WorkerRun {
            environment: self.digest(job.checks),
            checks: facts(&evaluation),
        })
    }
}

fn unanswered(check: String, refused: WorkerError) -> AcceptanceError {
    let input = match &refused {
        WorkerError::Unrun {
            refusal: ExecRefusal::NotFound,
            ..
        } => "a program the pinned worker image does not hold",
        WorkerError::Unrun {
            refusal: ExecRefusal::NotInvocable,
            ..
        } => "a program the pinned worker image cannot invoke",
        WorkerError::Undeclared => "a program the confined worker does not declare",
        WorkerError::Cancelled { .. } => return AcceptanceError::Cancelled,
        other => return unlaunched_kind(other.kind()),
    };
    AcceptanceError::Unavailable { check, input }
}

fn unlaunched(error: WorkerError) -> AcceptanceError {
    match error {
        WorkerError::Fixed(refused) => refused,
        WorkerError::Cancelled { .. } => AcceptanceError::Cancelled,
        other => unlaunched_kind(other.kind()),
    }
}

fn unlaunched_kind(kind: &'static str) -> AcceptanceError {
    AcceptanceError::Workspace(format!("the confined evaluation worker failed: {kind}"))
}

fn unprepared(error: WorkspaceError) -> AcceptanceError {
    AcceptanceError::Workspace(
        match error {
            WorkspaceError::Escape { .. } => "a path escapes the workspace",
            WorkspaceError::NotProject { .. } => "a path is not part of the project",
            WorkspaceError::Io { .. } => "a file operation failed",
            WorkspaceError::Git { .. } => "git could not check the candidate out",
            WorkspaceError::Timeout { .. } => "a command timed out",
            WorkspaceError::Unstartable { .. } => "a program cannot be started",
            WorkspaceError::Cancelled => "the evaluation was cancelled",
        }
        .to_string(),
    )
}

pub(crate) fn install(
    workspace: &Path,
    root: &WorkspacePath,
    oracle: &[OracleFile],
) -> Result<Vec<PathBuf>, AcceptanceError> {
    let failed =
        |error: std::io::Error| AcceptanceError::Workspace(format!("oracle: {}", error.kind()));
    let shadowed = || AcceptanceError::Shadowed(root.as_str().to_string());
    let segments: Vec<&str> = root.as_str().split('/').collect();
    let (leaf, parents) = segments.split_last().ok_or_else(shadowed)?;
    let mut directory = workspace.to_path_buf();
    for parent in parents {
        directory.push(parent);
        match directory.symlink_metadata() {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Err(shadowed()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&directory).map_err(failed)?
            }
            Err(error) => return Err(failed(error)),
        }
    }
    let target = directory.join(leaf);
    match target.symlink_metadata() {
        Ok(meta) if meta.file_type().is_dir() => {
            std::fs::remove_dir_all(&target).map_err(failed)?
        }
        Ok(_) => std::fs::remove_file(&target).map_err(failed)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    let mut installed = Vec::with_capacity(oracle.len());
    for file in oracle {
        let within = file
            .path
            .strip_prefix(root.as_str())
            .unwrap_or_default()
            .trim_start_matches('/');
        let path = match within.is_empty() {
            true => target.clone(),
            false => target.join(within),
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(failed)?;
        }
        let mode = match file.executable {
            true => 0o755,
            false => 0o644,
        };
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&path)
            .and_then(|mut handle| handle.write_all(&file.content))
            .map_err(failed)?;
        installed.push(path);
    }
    Ok(installed)
}

pub(crate) fn unchanged(
    installed: &[PathBuf],
    oracle: &[OracleFile],
) -> Result<(), AcceptanceError> {
    for (path, file) in installed.iter().zip(oracle) {
        let regular = path
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_file());
        let held = regular && std::fs::read(path).is_ok_and(|bytes| bytes == file.content);
        if !held {
            return Err(AcceptanceError::OracleChanged(file.path.clone()));
        }
    }
    Ok(())
}
