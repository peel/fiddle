use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use fiddle_runtime::core::{
    AttemptId, CapabilityId, DeploymentRule, EffectName, InvocationRef, ProducerProfile,
    RequestKey, WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::agent_profile::{
    AgentProfile, Approval, DevelopmentFeedback, Profiles, Sensor,
};
use fiddle_runtime::factory::artifact::{ArtifactKind, HarvestError, ObjectId, ObjectWriter};
use fiddle_runtime::factory::docker_worker::HarvestBounds;
use fiddle_runtime::factory::evaluation::{
    Draft, Drafter, Judgment, Oracle, ReviewRequest, ReviewUnavailable, SemanticReview,
    SemanticReviewer, TrustedHost, Validator,
};
use fiddle_runtime::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::record_authority::{RecordAuthority, RecordScope};
use fiddle_runtime::factory::registry::{CapabilityDescriptor, ContractRequirements};
use fiddle_runtime::factory::runner::{
    self, Acceptance, Edit, EditError, EditRefusal, Editing, Editor, Ran, RunError, Work,
};
use fiddle_runtime::factory::scheduler::Pools;
use fiddle_runtime::git::GitCli;
use fiddle_runtime::workspace::{left_on_disk, Workspace, WorkspaceError, WorkspacePath};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const NAMESPACE: &str = "fiddle/meta";
const INVOCATION: &str = "jira:ISP-9";
const CAPABILITY: &str = "fixture.edit";
const ORACLE_ROOT: &str = "tests/acceptance";
const CHECK: &str = "tests/acceptance/check.sh";
const VERSION: &str = "src/version.txt";
const REQUIREMENT: &str = "bump alpine to 3.20";
const BUMPED: &str = "3.20\n";
const WRONG: &str = "3.19-wrong\n";
const PATIENT: Duration = Duration::from_secs(60);

#[test]
fn retain_repository_edits_as_candidates_and_accept_the_exact_commit() {
    let measured = exercise(json!({"cases":["edit","unedited"]}));
    assert_eq!(
        measured["candidate_is_commit_on_base"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["acceptance_reads_candidate_commit"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["edits_stay_in_the_workspace"],
        json!(true),
        "{measured:#}"
    );
}

#[test]
fn a_harvest_refuses_a_workspace_it_cannot_hold_as_a_candidate() {
    let measured = exercise(json!({"cases":[
        "harvested","unbased","under-link","not-a-file","file-over","total-over"
    ]}));
    assert_eq!(
        measured["harvest"],
        json!({
            "harvested": "harvested",
            "unbased": "unbased",
            "under-link": "under_link",
            "not-a-file": "unknown_kind",
            "file-over": "oversize_file",
            "total-over": "oversize_total",
        }),
        "{measured:#}"
    );
}

#[test]
fn a_workspace_that_cannot_be_cleaned_up_is_reported_without_a_local_path() {
    let secret = "/private/secret/attempt";
    let errors = [
        WorkspaceError::Io {
            path: PathBuf::from(secret),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, secret),
        },
        WorkspaceError::Git {
            command: format!("worktree remove --force {secret}"),
            stderr: format!("fatal: '{secret}' is not a working tree"),
        },
        WorkspaceError::Timeout {
            program: format!("{secret}/git"),
            timeout: Duration::from_secs(1),
        },
        WorkspaceError::Escape {
            path: secret.to_string(),
            reason: secret.to_string(),
        },
    ];
    let said: Vec<String> = errors
        .iter()
        .map(|error| left_on_disk(error, "a-1"))
        .collect();
    assert!(
        said.iter().all(|line| !line.contains(secret)
            && line.starts_with("fiddle could not clean up the workspace of the attempt `a-1`")
            && line.contains("`a-1`, `a-1.home` and `a-1.ignore`")),
        "{said:#?}"
    );
    assert!(
        errors
            .iter()
            .all(|error| error.to_string().contains(secret)),
        "every case carries the path it must not print"
    );
}

#[test]
fn an_editing_run_refuses_a_form_it_cannot_develop_before_any_record_or_edit() {
    let measured = exercise(json!({"cases":["shape","ambiguous","sensors"]}));
    assert_eq!(
        measured["refused"],
        json!({
            "shape": {"refusal": "shape", "edits": 0, "record_refs": 0},
            "ambiguous": {"refusal": "ambiguous", "edits": 0, "record_refs": 0},
            "sensors": {"refusal": "sensors", "edits": 0, "record_refs": 0},
        }),
        "{measured:#}"
    );
}

fn exercise(input: Value) -> Value {
    let cases: Vec<String> = input["cases"]
        .as_array()
        .expect("the cases are a list")
        .iter()
        .map(|case| case.as_str().expect("a case is named").to_string())
        .collect();
    let mut measured = serde_json::Map::new();
    let mut refused = serde_json::Map::new();
    let mut harvest = serde_json::Map::new();
    for case in &cases {
        let world = World::new();
        match case.as_str() {
            "edit" => {
                let editor = Bumping::writing(BUMPED);
                let ran = world.run(&editor, Form::Edit);
                let (on_base, detail) = world.on_base(&ran);
                measured.insert("candidate_detail".into(), detail);
                measured.insert("candidate_is_commit_on_base".into(), json!(on_base));
                let (read, detail) = world.accepted(&ran);
                measured.insert("acceptance_detail".into(), detail);
                measured.insert("acceptance_read_the_edit".into(), json!(read));
                let (stayed, detail) = world.stayed(&editor);
                measured.insert("workspace_detail".into(), detail);
                measured.insert("edits_stay_in_the_workspace".into(), json!(stayed));
            }
            "unedited" => {
                let editor = Bumping::writing(WRONG);
                let ran = world.run(&editor, Form::Edit);
                let rejected = matches!(&ran, Err(EditError::Run(RunError::Rejected(..))));
                let evaluated = world.evaluated_candidates();
                let harvested = world.harvested_versions(&evaluated);
                measured.insert(
                    "control_detail".into(),
                    json!({
                        "outcome": outcome(&ran),
                        "evaluated_versions": harvested,
                    }),
                );
                measured.insert(
                    "control_rejected_its_own_commit".into(),
                    json!(rejected && harvested == vec![WRONG.to_string()]),
                );
            }
            "shape" | "ambiguous" | "sensors" => {
                let editor = Bumping::writing(BUMPED);
                let form = match case.as_str() {
                    "shape" => Form::TwoSteps,
                    "ambiguous" => Form::WithDrafter,
                    _ => Form::Sensing,
                };
                let ran = world.run(&editor, form);
                refused.insert(
                    case.clone(),
                    json!({
                        "refusal": outcome(&ran),
                        "edits": editor.edits(),
                        "record_refs": world.record_refs(),
                    }),
                );
            }
            "harvested" | "unbased" | "under-link" | "not-a-file" | "file-over" | "total-over" => {
                harvest.insert(case.clone(), json!(world.harvest(case)));
            }
            other => panic!("no case is named {other}"),
        }
    }
    let read = measured.get("acceptance_read_the_edit") == Some(&json!(true));
    let control = measured.get("control_rejected_its_own_commit") == Some(&json!(true));
    if cases.iter().any(|case| case == "edit") && cases.iter().any(|case| case == "unedited") {
        measured.insert(
            "acceptance_reads_candidate_commit".into(),
            json!(read && control),
        );
    }
    if !refused.is_empty() {
        measured.insert("refused".into(), Value::Object(refused));
    }
    if !harvest.is_empty() {
        measured.insert("harvest".into(), Value::Object(harvest));
    }
    Value::Object(measured)
}

fn outcome(ran: &Result<Ran, EditError>) -> String {
    match ran {
        Ok(_) => "ran".to_string(),
        Err(EditError::Refused(EditRefusal::Shape { .. })) => "shape".to_string(),
        Err(EditError::Refused(EditRefusal::Ambiguous)) => "ambiguous".to_string(),
        Err(EditError::Refused(EditRefusal::Sensors)) => "sensors".to_string(),
        Err(EditError::Run(RunError::Rejected(..))) => "rejected".to_string(),
        Err(other) => format!("error: {other}"),
    }
}

#[derive(Clone, Copy)]
enum Form {
    Edit,
    TwoSteps,
    WithDrafter,
    Sensing,
}

struct Bumping {
    content: &'static str,
    roots: Mutex<Vec<PathBuf>>,
}

impl Bumping {
    fn writing(content: &'static str) -> Bumping {
        Bumping {
            content,
            roots: Mutex::new(Vec::new()),
        }
    }

    fn edits(&self) -> usize {
        self.roots.lock().unwrap().len()
    }
}

#[async_trait]
impl Editor for Bumping {
    async fn edit(&self, edit: &Edit<'_>) -> Result<Value, String> {
        self.roots
            .lock()
            .unwrap()
            .push(edit.workspace.root().to_path_buf());
        edit.workspace
            .write(&WorkspacePath::parse(VERSION).unwrap(), self.content)
            .map_err(|error| error.to_string())?;
        Ok(json!({"terminal": "finished", "payload": {"bumped": self.content.trim()}}))
    }
}

struct Unused;

#[async_trait]
impl Drafter for Unused {
    async fn draft(&self, _draft: &Draft<'_>) -> Result<Value, String> {
        Err("an editing run never drafts".to_string())
    }
}

struct Unreviewed;

#[async_trait]
impl SemanticReviewer for Unreviewed {
    async fn review(&self, _request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        Err(ReviewUnavailable(
            "no semantic review is declared for an edit".to_string(),
        ))
    }
}

struct Bump;

impl PureStep for Bump {
    type Input = String;
    type Output = String;

    fn requirements(&self) -> ContractRequirements {
        requirements("the version file names the bumped release")
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: "model".into(),
            reasoning: "medium".into(),
            prompt: "bump".into(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".into(),
            feedback: "final_gate".into(),
        })
    }

    fn run(&self, _input: String) -> Result<String, StepFailure> {
        Err(StepFailure("an editor produces this step".to_string()))
    }
}

struct Restate;

impl PureStep for Restate {
    type Input = String;
    type Output = String;

    fn requirements(&self) -> ContractRequirements {
        requirements("the bump is restated")
    }

    fn run(&self, input: String) -> Result<String, StepFailure> {
        Ok(input)
    }
}

fn requirements(acceptance: &str) -> ContractRequirements {
    ContractRequirements {
        facts: vec![],
        authority: vec![],
        resources: vec![],
        acceptance: acceptance.to_string(),
    }
}

fn plan(form: Form) -> Result<Plan<Value>, PlanError> {
    Ok(match form {
        Form::TwoSteps => Plan::new(
            REQUIREMENT.to_string(),
            step("bump", Bump)?.then("restate", Restate)?,
        )
        .erase(),
        _ => Plan::new(REQUIREMENT.to_string(), step("bump", Bump)?).erase(),
    })
}

fn descriptor() -> CapabilityDescriptor {
    CapabilityDescriptor {
        id: CapabilityId(CAPABILITY),
        revision: 1,
        input_schema: json!({}),
        output_schema: json!({}),
        requirements: requirements("the repository names the bumped release"),
        compose: |_, _| Err(PlanError::WiringMismatch(CAPABILITY.to_string())),
    }
}

struct Allowed;

impl DeploymentPolicy for Allowed {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        DeploymentRule::Allow
    }
}

struct World {
    _dir: tempfile::TempDir,
    remote: PathBuf,
    clone: PathBuf,
    scratch: PathBuf,
    base: String,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&remote)],
        );
        let seed = dir.path().join("seed");
        git(dir.path(), &["clone", "-q", path(&remote), path(&seed)]);
        std::fs::create_dir_all(seed.join(ORACLE_ROOT)).unwrap();
        std::fs::create_dir_all(seed.join("src")).unwrap();
        std::fs::write(
            seed.join(CHECK),
            format!("#!/bin/sh\ngrep -qx '3.20' {VERSION}\n"),
        )
        .unwrap();
        std::fs::write(seed.join(VERSION), "3.19\n").unwrap();
        git(&seed, &["add", CHECK, VERSION]);
        git(&seed, &["commit", "-q", "-m", "base"]);
        git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        let base = git(&seed, &["rev-parse", "HEAD"]);
        std::fs::remove_dir_all(&seed).unwrap();
        let clone = dir.path().join("clone");
        git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
        let scratch = dir.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        World {
            _dir: dir,
            remote,
            clone,
            scratch,
            base,
        }
    }

    fn run(&self, editor: &Bumping, form: Form) -> Result<Ran, EditError> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(self.running(editor, form))
    }

    async fn running(&self, editor: &Bumping, form: Form) -> Result<Ran, EditError> {
        let cancel = CancellationToken::new();
        let authority = RecordAuthority::open(
            &self.clone,
            path(&self.remote),
            NAMESPACE,
            work_key(),
            GitCli::new(PathBuf::from("git"), String::new(), "", PATIENT),
            &cancel,
        )
        .await
        .map_err(RunError::from)?;
        let scope = RecordScope {
            capability: CapabilityId(CAPABILITY),
            project: "fiddle",
            invocation_ref: INVOCATION,
            deployment: &Allowed,
            cancel: &cancel,
        };
        let oracle = Oracle {
            base: ObjectId::parse(&self.base).unwrap(),
            root: WorkspacePath::parse(ORACLE_ROOT).unwrap(),
        };
        let check = Check {
            program: "sh".to_string(),
            args: vec![CHECK.to_string()],
            success: Success::ExitZero,
        };
        let validator = Validator {
            checks: vec![check.clone()],
            review: SemanticReview::NotDeclared,
        };
        let gate = validator.digest().unwrap();
        let (approval, chosen) = match form {
            Form::Sensing => (
                Approval {
                    tools: vec![],
                    sensors: vec![Sensor {
                        name: "version".to_string(),
                        clauses: vec!["the version is bumped".to_string()],
                        check,
                    }],
                    acceptance: gate,
                    repairs: 0,
                },
                AgentProfile {
                    feedback: DevelopmentFeedback::OnDemand,
                    sensors: vec!["version".to_string()],
                    ..AgentProfile::current(gate)
                },
            ),
            _ => (
                Approval {
                    tools: vec![],
                    sensors: vec![],
                    acceptance: gate,
                    repairs: 0,
                },
                AgentProfile::current(gate),
            ),
        };
        let profile = Profiles::register(&approval, chosen.clone(), vec![])
            .unwrap()
            .select(&chosen.id)
            .unwrap();
        let host = TrustedHost::new(&self.scratch, PATIENT, cancel.clone());
        let input = json!(REQUIREMENT);
        let descriptor = descriptor();
        let drafter = Unused;
        runner::run_edited(
            &authority,
            &scope,
            &self.clone,
            Work {
                descriptor: &descriptor,
                plan: plan(form).map_err(RunError::Step)?,
                input: &input,
                request: RequestKey::derive(&work_key(), REQUIREMENT, &[], &[]).unwrap(),
                facts: &[],
                acceptance: Some(Acceptance {
                    subject: None,
                    oracle: &oracle,
                    validator: &validator,
                    worker: &host,
                    reviewer: &Unreviewed,
                    profile: &profile,
                    developer: match form {
                        Form::WithDrafter => Some(&drafter),
                        _ => None,
                    },
                }),
                tail: None,
                budget: None,
                context: None,
                resources: Pools::default(),
            },
            Editing {
                editor,
                scratch: &self.scratch,
                bounds: HarvestBounds {
                    file_bytes: NonZeroU64::new(1024 * 1024).unwrap(),
                    total_bytes: NonZeroU64::new(8 * 1024 * 1024).unwrap(),
                },
            },
        )
        .await
    }

    fn harvest(&self, case: &str) -> String {
        let bounds = |file: u64, total: u64| HarvestBounds {
            file_bytes: NonZeroU64::new(file).unwrap(),
            total_bytes: NonZeroU64::new(total).unwrap(),
        };
        let generous = bounds(1024, 1024 * 1024);
        let scratch = self.scratch.join(format!("harvest-{case}"));
        let mut workspace = Workspace::create_at(
            &self.clone,
            &scratch,
            &AttemptId("probe".to_string()),
            &self.base,
            CancellationToken::new(),
        )
        .unwrap();
        let root = workspace.root().to_path_buf();
        let outside = self.scratch.join(format!("outside-{case}"));
        let base = ObjectId::parse(&self.base).unwrap();
        let (declared, limits) = match case {
            "unbased" => (ObjectId::parse(&"1".repeat(40)).unwrap(), generous),
            "under-link" => {
                std::fs::create_dir_all(&outside).unwrap();
                std::fs::write(outside.join("version.txt"), BUMPED).unwrap();
                std::fs::remove_dir_all(root.join("src")).unwrap();
                std::os::unix::fs::symlink(&outside, root.join("src")).unwrap();
                (base, generous)
            }
            "not-a-file" => {
                std::fs::remove_file(root.join(VERSION)).unwrap();
                std::fs::create_dir_all(root.join(VERSION)).unwrap();
                std::fs::write(root.join(VERSION).join("inner"), BUMPED).unwrap();
                (base, generous)
            }
            "file-over" => {
                std::fs::write(root.join(VERSION), "3.20.3-and-much-more\n").unwrap();
                (base, bounds(12, 1024 * 1024))
            }
            "total-over" => (base, bounds(1024, 16)),
            _ => {
                std::fs::write(root.join(VERSION), BUMPED).unwrap();
                (base, generous)
            }
        };
        let harvested = ObjectWriter::new(&self.clone)
            .unwrap()
            .harvest(&declared, &workspace, limits, "probe");
        workspace.remove().unwrap();
        match harvested {
            Ok(candidate) => {
                let version = shown(&self.clone, &format!("{}:{VERSION}", candidate.object));
                match version == BUMPED.trim() {
                    true => "harvested".to_string(),
                    false => format!("harvested {version}"),
                }
            }
            Err(HarvestError::Unbased { .. }) => "unbased".to_string(),
            Err(HarvestError::UnderLink(_)) => "under_link".to_string(),
            Err(HarvestError::UnknownKind(_)) => "unknown_kind".to_string(),
            Err(HarvestError::Oversize { bound, .. }) => format!("oversize_{bound}"),
            Err(other) => format!("error: {other}"),
        }
    }

    fn record_ref(&self) -> String {
        format!("refs/fiddle/records/{NAMESPACE}/{}", work_key().as_str())
    }

    fn record_refs(&self) -> usize {
        git(&self.remote, &["for-each-ref", "--format=%(refname)"])
            .lines()
            .filter(|line| line.starts_with(&format!("refs/fiddle/records/{NAMESPACE}/")))
            .count()
    }

    fn record(&self) -> Value {
        let text = git(
            &self.remote,
            &["show", &format!("{}:record.json", self.record_ref())],
        );
        serde_json::from_str(&text).unwrap()
    }

    fn candidate_of(&self, ran: &Result<Ran, EditError>) -> Option<String> {
        let ran = ran.as_ref().ok()?;
        ran.outputs
            .iter()
            .find(|output| output.key.node.as_str() == "bump")?
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == ArtifactKind::Candidate)
            .map(|artifact| artifact.object.as_str().to_string())
    }

    fn on_base(&self, ran: &Result<Ran, EditError>) -> (bool, Value) {
        let Some(candidate) = self.candidate_of(ran) else {
            return (false, json!({"outcome": outcome(ran)}));
        };
        let parents: Vec<String> = git(
            &self.remote,
            &["rev-list", "--parents", "-n", "1", &candidate],
        )
        .split_whitespace()
        .skip(1)
        .map(str::to_string)
        .collect();
        let object_type = git(&self.remote, &["cat-file", "-t", &candidate]);
        let version = shown(&self.remote, &format!("{candidate}:{VERSION}"));
        let check_held = shown(&self.remote, &format!("{candidate}:{CHECK}"))
            == shown(&self.remote, &format!("{}:{CHECK}", self.base));
        let record_parents: Vec<String> = git(
            &self.remote,
            &["rev-list", "--parents", "-n", "1", &self.record_ref()],
        )
        .split_whitespace()
        .skip(1)
        .map(str::to_string)
        .collect();
        let retained = record_parents.contains(&candidate);
        let detail = json!({
            "candidate": candidate,
            "type": object_type,
            "parents": parents,
            "base": self.base,
            "version": version,
            "check_held": check_held,
            "retained_by_record_on_remote": retained,
        });
        let on_base = object_type == "commit"
            && parents == vec![self.base.clone()]
            && version == BUMPED.trim()
            && check_held
            && retained;
        (on_base, detail)
    }

    fn evaluated_candidates(&self) -> Vec<String> {
        self.record()["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|output| output["key"]["node"] == json!("bump/acceptance"))
            .flat_map(|output| {
                output["artifacts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|artifact| artifact["kind"] == json!("candidate"))
                    .map(|artifact| artifact["object"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn harvested_versions(&self, candidates: &[String]) -> Vec<String> {
        candidates
            .iter()
            .map(|candidate| {
                format!(
                    "{}\n",
                    shown(&self.remote, &format!("{candidate}:{VERSION}"))
                )
            })
            .collect()
    }

    fn accepted(&self, ran: &Result<Ran, EditError>) -> (bool, Value) {
        let candidate = self.candidate_of(ran);
        let evaluated = self.evaluated_candidates();
        let evidence: Vec<Value> = self.record()["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|output| output["key"]["node"] == json!("bump/acceptance"))
            .flat_map(|output| {
                output["artifacts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|artifact| artifact["kind"] == json!("evidence"))
                    .map(|artifact| {
                        let object = artifact["object"].as_str().unwrap();
                        serde_json::from_str(&git(&self.remote, &["cat-file", "blob", object]))
                            .unwrap()
                    })
                    .collect::<Vec<Value>>()
            })
            .collect();
        let bound = evidence.first().map(|evidence| {
            json!({
                "binding_candidate": evidence["binding"]["candidate"]["object"],
                "observed_candidate": evidence["observed"]["candidate"],
                "verdict": evidence["verdict"],
                "files": evidence["observed"]["files"],
            })
        });
        let stage = ran
            .as_ref()
            .ok()
            .and_then(|ran| ran.evaluation.as_ref())
            .map(|stage| (stage.node.as_str().to_string(), stage.reused));
        let detail = json!({
            "candidate": candidate,
            "evaluated": evaluated,
            "evidence": bound,
            "stage": stage,
        });
        let read = candidate.is_some()
            && evaluated == vec![candidate.clone().unwrap()]
            && detail["evidence"]["binding_candidate"] == json!(candidate)
            && detail["evidence"]["observed_candidate"] == json!(candidate)
            && detail["evidence"]["verdict"] == json!("accepted")
            && stage == Some(("bump/acceptance".to_string(), false));
        (read, detail)
    }

    fn stayed(&self, editor: &Bumping) -> (bool, Value) {
        let roots = editor.roots.lock().unwrap().clone();
        let removed = roots.iter().all(|root| !root.exists());
        let scratch = self.scratch.canonicalize().unwrap();
        let scoped = roots.iter().all(|root| {
            root.parent()
                .and_then(|parent| parent.parent())
                .and_then(|grand| grand.canonicalize().ok())
                == Some(scratch.clone())
        });
        let checkout = std::fs::read_to_string(self.clone.join(VERSION)).unwrap_or_default();
        let status = git(&self.clone, &["status", "--porcelain"]);
        let worktrees = git(&self.clone, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count();
        let detail = json!({
            "edits": roots.len(),
            "workspaces_removed": removed,
            "workspaces_under_scratch": scoped,
            "checkout_version": checkout,
            "checkout_status": status,
            "worktrees": worktrees,
        });
        let stayed = roots.len() == 1
            && removed
            && scoped
            && checkout == "3.19\n"
            && status.is_empty()
            && worktrees == 1;
        (stayed, detail)
    }
}

fn work_key() -> WorkKey {
    WorkKey::derive("fiddle", &INVOCATION.parse::<InvocationRef>().unwrap()).unwrap()
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn shown(dir: &Path, object: &str) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["show", object])
        .output()
        .unwrap();
    match output.status.success() {
        true => String::from_utf8(output.stdout).unwrap().trim().to_string(),
        false => format!("absent: {object}"),
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fiddle test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "fiddle test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}
