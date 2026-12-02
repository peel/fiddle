use std::collections::BTreeSet;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fiddle_runtime::core::{
    CapabilityId, DefinitionContract, DefinitionDigest, DeploymentRule, Digest, EffectName,
    GenerationId, InvocationRef, NodeId, NodeKey, ProducerDigest, ProducerProfile, RequestKey,
    WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::artifact::{
    artifact_digest, ArtifactKind, ArtifactRef, ObjectId, ObjectReader, ResolvedArtifact,
};
use fiddle_runtime::factory::git_record::StoreError;
use fiddle_runtime::factory::record::{OutputBinding, RecordHead, WorkRecord};
use fiddle_runtime::factory::record_authority::{RecordAuthority, RecordScope, RecordUpdateError};
use fiddle_runtime::factory::retain::{retain, ReleaseError, RetainError, Retained, Retention};
use fiddle_runtime::git::GitCli;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const WORKER: &str = "FIDDLE_RETENTION_WORKER";
const NAMESPACE: &str = "fiddle/meta";
const INVOCATION: &str = "jira:ISP-77";
const PATIENT: Duration = Duration::from_secs(60);
const PUBLISHED: i32 = 0;
const SUSPENDED_TOO_LONG: i32 = 2;
const REFUSED: i32 = 3;

#[test]
fn retain_accepted_candidate_and_evidence_before_suspension() {
    let measured =
        exercise(json!({"candidates":2,"kill_after_record_push":true,"remove_local_state":true}));
    assert_eq!(
        measured["both_candidates_retrievable"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["exact_evidence_retrievable"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["selection_published_before_retention"],
        json!(false),
        "{measured}"
    );
    assert_eq!(measured["transcript_required"], json!(false), "{measured}");
    assert_eq!(
        measured["runs"],
        json!({
            "suspended": {"exit": "killed", "selection": false, "worktrees_left": 0, "listed_linked_worktrees": 0},
            "published": {"exit": PUBLISHED, "selection": true, "worktrees_left": 0, "listed_linked_worktrees": 0},
            "refused": {"exit": REFUSED, "selection": false, "worktrees_left": 2, "listed_linked_worktrees": 2},
        }),
        "{measured}"
    );
    assert_eq!(
        measured["remote_held_record_at_kill"],
        json!(true),
        "{measured}"
    );
    assert_eq!(measured["local_state_removed"], json!(true), "{measured}");
}

#[test]
fn retention_refuses_what_it_cannot_retain_and_stores_each_corrected_twin() {
    assert_eq!(
        exercise_refusals(),
        json!({
            "without_evidence": "incomplete",
            "without_candidate": "incomplete",
            "two_candidates": "incomplete",
            "nothing_offered": "nothing_offered",
            "wrong_evidence_digest": "artifact",
            "corrected_twin": "retained",
            "conflicting_reuse": "conflicting_output",
            "conflicting_within_offer": "conflicting_output",
            "stable_slot": "retained",
            "stable_slot_kept_revision": true,
            "stale_head": "conflict",
            "stale_head_reread": "retained",
            "earlier_output_kept": true,
            "remote_dropped_candidate_parents": "not_retained",
            "remote_dropped_evidence_blobs": "not_retained",
            "stripped_record_kept_parents": true,
            "remote_dropped_record": "not_retained",
            "after_remote_recovered": "retained",
            "refusals_left_remote_unchanged": true,
        })
    );
}

#[test]
fn release_removes_only_worktrees_of_retained_candidates() {
    assert_eq!(
        exercise_release(),
        json!({
            "other_candidate_worktree": "refused",
            "base_worktree": "refused",
            "plain_directory": "refused",
            "missing_path": "refused",
            "main_worktree_at_candidate": "refused",
            "mixed_with_retained": "refused",
            "refusal_names_its_path": true,
            "nothing_removed_by_refusals": true,
            "corrected_twin": "released",
            "twin_removed": true,
            "twin_entry_listed_after_release": false,
            "second_released_after_its_retention": "released",
            "listed_linked_worktrees_after_release": 1,
            "listed_worktree_is_the_unretained_base": true,
        })
    );
}

#[test]
fn release_preserves_a_linked_record_repository_and_every_refused_batch_member() {
    let measured: Vec<_> = ["direct", "alias", "mixed"]
        .into_iter()
        .map(|case| {
            let world = World::new(2);
            let own = &world.worktrees[0];
            let other = &world.worktrees[1];
            let authority = open(own, path(&world.remote)).unwrap();
            let Ok(Retention::Retained(retained)) = attempt(&authority, None, &world.outputs) else {
                panic!("both candidates are retained");
            };
            let alias = world.dir.path().join("authority-alias");
            std::os::unix::fs::symlink(own, &alias).unwrap();
            let paths = match case {
                "direct" => vec![own.clone()],
                "alias" => vec![alias.clone()],
                "mixed" => vec![other.clone(), alias.clone()],
                _ => unreachable!(),
            };
            let result = release(&authority, &retained, &paths);
            json!({
                "case": case,
                "refused": matches!(&result, Err(ReleaseError::NotRetainedWorktree { path, .. }) if paths.contains(path)),
                "own_exists": own.exists(),
                "other_exists": other.exists(),
            })
        })
        .collect();
    assert_eq!(
        measured,
        ["direct", "alias", "mixed"].map(|case| json!({
            "case": case, "refused": true, "own_exists": true, "other_exists": true,
        }))
    );

    let world = World::new(2);
    let authority = open(&world.worktrees[0], path(&world.remote)).unwrap();
    let Ok(Retention::Retained(retained)) = attempt(&authority, None, &world.outputs) else {
        panic!("both candidates are retained");
    };
    release(&authority, &retained, &world.worktrees[1..]).unwrap();
    assert!(world.worktrees[0].exists());
    assert!(!world.worktrees[1].exists());
    assert_eq!(observe(&authority).unwrap().record().outputs, world.outputs);
}

#[test]
#[ignore = "runs only as a worker process that retain_accepted_candidate_and_evidence_before_suspension spawns"]
fn retention_worker() {
    let order: Value = serde_json::from_str(
        &std::env::var(WORKER).expect("this test runs only as a spawned worker process"),
    )
    .unwrap();
    std::process::exit(work_as_worker(&order));
}

fn exercise(input: Value) -> Value {
    assert_eq!(
        input["candidates"],
        json!(2),
        "this driver retains two candidates"
    );
    assert_eq!(input["kill_after_record_push"], json!(true));
    assert_eq!(input["remove_local_state"], json!(true));

    let suspended = World::new(2);
    let mut child = spawn_worker(&suspended, "suspend");
    let ready = suspended.scratch.join("ready");
    let deadline = Instant::now() + PATIENT;
    while !ready.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "the suspending worker ended before its barrier with {status}: {}",
                stderr_of(child)
            );
        }
        assert!(
            Instant::now() < deadline,
            "the worker never reached its barrier"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let remote_held_record_at_kill =
        remote_retains(&suspended.remote, &suspended.outputs).unwrap_or(false);
    child.kill().unwrap();
    let status = child.wait().unwrap();
    let suspended_run = suspended.run_summary(status);

    let local = [&suspended.clone, &suspended.scratch, &suspended.reports];
    for directory in local {
        std::fs::remove_dir_all(directory).unwrap();
    }
    let local_state_removed = local.iter().all(|directory| !directory.exists())
        && suspended
            .worktrees
            .iter()
            .all(|worktree| !worktree.exists());

    let fresh = suspended.dir.path().join("fresh");
    git(
        suspended.dir.path(),
        &["clone", "-q", path(&suspended.remote), path(&fresh)],
    );
    let resolved = resolve_fresh(&fresh, &suspended);

    let published = World::new(2);
    let child = spawn_worker(&published, "publish");
    let status = wait_for(child);
    let published_run = published.run_summary(status);

    let refused = World::new(2);
    let hook = refused.remote.join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\necho refused by policy >&2\nexit 1\n").unwrap();
    make_executable(&hook);
    let child = spawn_worker(&refused, "publish");
    let status = wait_for(child);
    let refused_run = refused.run_summary(status);

    let published_before_retention = [&suspended, &published, &refused]
        .iter()
        .filter_map(|world| world.selection())
        .any(|selection| selection["remote_retained_outputs"] != json!(true));

    json!({
        "both_candidates_retrievable": resolved.candidates == suspended.candidates
            && resolved.candidates.len() == 2
            && resolved.candidates_are_record_parents,
        "exact_evidence_retrievable": resolved.evidence == suspended.evidence
            && resolved.evidence.len() == 2,
        "selection_published_before_retention": published_before_retention,
        "transcript_required": !(local_state_removed && resolved.complete),
        "remote_held_record_at_kill": remote_held_record_at_kill,
        "local_state_removed": local_state_removed,
        "runs": {
            "suspended": suspended_run,
            "published": published_run,
            "refused": refused_run,
        },
        "resolution_errors": resolved.errors,
    })
}

struct Resolved {
    candidates: Vec<String>,
    evidence: Vec<Vec<u8>>,
    candidates_are_record_parents: bool,
    complete: bool,
    errors: Vec<String>,
}

fn resolve_fresh(fresh: &Path, world: &World) -> Resolved {
    let store = open(fresh, path(&world.remote)).unwrap();
    let head = block(store.read(&CancellationToken::new()))
        .unwrap()
        .expect("the remote holds the record after the kill");
    let reader = ObjectReader::new(fresh).unwrap();
    let mut candidates = Vec::new();
    let mut evidence = Vec::new();
    let mut errors = Vec::new();
    for offered in &world.outputs {
        let Some(stored) = head
            .record()
            .outputs
            .iter()
            .find(|stored| *stored == offered)
        else {
            errors.push(format!("the record lost output {}", offered.id()));
            continue;
        };
        match reader.accept(stored) {
            Ok(artifacts) => {
                for artifact in artifacts {
                    match artifact {
                        ResolvedArtifact::Candidate { commit } => {
                            candidates.push(commit.to_string())
                        }
                        ResolvedArtifact::Evidence(bytes) => evidence.push(bytes),
                        ResolvedArtifact::Json(_) => {}
                    }
                }
            }
            Err(error) => errors.push(error.to_string()),
        }
    }
    let parents: BTreeSet<String> = git(
        fresh,
        &["rev-list", "--parents", "-n", "1", head.revision()],
    )
    .split_whitespace()
    .skip(1)
    .map(str::to_string)
    .collect();
    let candidates_are_record_parents = !candidates.is_empty()
        && candidates
            .iter()
            .all(|candidate| parents.contains(candidate));
    Resolved {
        complete: errors.is_empty(),
        candidates,
        evidence,
        candidates_are_record_parents,
        errors,
    }
}

struct World {
    dir: tempfile::TempDir,
    remote: PathBuf,
    clone: PathBuf,
    scratch: PathBuf,
    reports: PathBuf,
    worktrees: Vec<PathBuf>,
    outputs: Vec<OutputBinding>,
    candidates: Vec<String>,
    evidence: Vec<Vec<u8>>,
}

impl World {
    fn new(count: usize) -> World {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&remote)],
        );
        let clone = dir.path().join("clone");
        git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let scratch = dir.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let reports = dir.path().join("reports");
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::write(
            reports.join("transcript.log"),
            "the agent drafted two answers\n",
        )
        .unwrap();

        let work = work_key();
        let mut world = World {
            dir,
            remote,
            clone,
            scratch,
            reports,
            worktrees: vec![],
            outputs: vec![],
            candidates: vec![],
            evidence: vec![],
        };
        for index in 0..count {
            let worktree = world.clone.join(format!("worktrees/candidate-{index}"));
            git(
                &world.clone,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &format!("candidate-{index}"),
                    path(&worktree),
                ],
            );
            std::fs::write(worktree.join("answer.txt"), format!("answer {index}\n")).unwrap();
            git(&worktree, &["add", "answer.txt"]);
            git(
                &worktree,
                &["commit", "-q", "-m", &format!("candidate {index}")],
            );
            let candidate = git(&worktree, &["rev-parse", "HEAD"]);
            let evaluation = json!({"candidate": candidate, "score": 7 + index}).to_string();
            let output = output_for(
                &world.clone,
                &work,
                index,
                &candidate,
                evaluation.as_bytes(),
            );
            world.worktrees.push(worktree);
            world.outputs.push(output);
            world.candidates.push(candidate);
            world.evidence.push(evaluation.into_bytes());
        }
        world
    }

    fn selection(&self) -> Option<Value> {
        std::fs::read_to_string(self.selection_file())
            .ok()
            .map(|text| serde_json::from_str(&text).unwrap())
    }

    fn selection_file(&self) -> PathBuf {
        self.dir.path().join("selection.json")
    }

    fn run_summary(&self, status: std::process::ExitStatus) -> Value {
        let exit = match (status.code(), status.signal()) {
            (Some(code), _) => json!(code),
            (None, Some(9)) => json!("killed"),
            (None, signal) => json!(format!("signal {signal:?}")),
        };
        json!({
            "exit": exit,
            "selection": self.selection_file().exists(),
            "worktrees_left": self.worktrees.iter().filter(|worktree| worktree.exists()).count(),
            "listed_linked_worktrees": listed_linked_worktrees(&self.clone),
        })
    }
}

fn output_for(
    repository: &Path,
    work: &WorkKey,
    index: usize,
    candidate: &str,
    evaluation: &[u8],
) -> OutputBinding {
    let raw = git_bytes(repository, &["cat-file", "commit", candidate], None);
    let blob = git_with_input(repository, &["hash-object", "-w", "--stdin"], evaluation);
    let request = RequestKey::derive(work, "answer the brief", &[], &[]).unwrap();
    OutputBinding {
        key: NodeKey {
            generation: GenerationId::of(&request),
            node: NodeId::parse(&format!("implement/candidate-{index}")).unwrap(),
            definition: definition(),
            input: Digest::of_fields("test.input", &[b"brief"]),
        },
        producer: producer(),
        facts: vec![],
        artifacts: vec![
            ArtifactRef {
                object: ObjectId::parse(candidate).unwrap(),
                digest: artifact_digest(ArtifactKind::Candidate, &raw),
                kind: ArtifactKind::Candidate,
            },
            ArtifactRef {
                object: ObjectId::parse(&blob).unwrap(),
                digest: artifact_digest(ArtifactKind::Evidence, evaluation),
                kind: ArtifactKind::Evidence,
            },
        ],
        evidence: vec![],
    }
}

fn definition() -> DefinitionDigest {
    DefinitionDigest::derive(&DefinitionContract {
        step_kind: "implement".into(),
        input_schema: "brief.v1".into(),
        output_schema: "candidate.v1".into(),
        required_facts: vec![],
        minimum_authority: "Automatic".into(),
        acceptance: "the candidate answers the brief".into(),
    })
    .unwrap()
}

fn producer() -> ProducerDigest {
    ProducerDigest::derive(&ProducerProfile {
        model: "model".into(),
        reasoning: "medium".into(),
        prompt: "implement".into(),
        tools: vec![],
        guides: vec![],
        context_policy: "bounded".into(),
        feedback: "none".into(),
    })
    .unwrap()
}

fn spawn_worker(world: &World, mode: &str) -> Child {
    let order = json!({
        "mode": mode,
        "clone": world.clone,
        "remote": world.remote,
        "scratch": world.scratch,
        "selection": world.selection_file(),
        "worktrees": world.worktrees,
        "outputs": world.outputs,
    });
    Command::new(std::env::current_exe().unwrap())
        .args([
            "retention_worker",
            "--exact",
            "--ignored",
            "--nocapture",
            "--quiet",
            "--test-threads=1",
        ])
        .env(WORKER, order.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn wait_for(mut child: Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + PATIENT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("the worker did not finish: {}", stderr_of(child));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn stderr_of(child: Child) -> String {
    String::from_utf8_lossy(&child.wait_with_output().unwrap().stderr).into_owned()
}

fn work_as_worker(order: &Value) -> i32 {
    let text = |key: &str| PathBuf::from(order[key].as_str().unwrap());
    let clone = text("clone");
    let remote = text("remote");
    let scratch = text("scratch");
    let worktrees: Vec<PathBuf> = serde_json::from_value(order["worktrees"].clone()).unwrap();
    let outputs: Vec<OutputBinding> = serde_json::from_value(order["outputs"].clone()).unwrap();
    let store = open(&clone, path(&remote)).unwrap();
    let observed = block(store.read(&CancellationToken::new())).unwrap();

    let retained = match attempt(&store, observed.as_ref(), &outputs) {
        Ok(Retention::Retained(retained)) => retained,
        Ok(Retention::Conflict { current }) => {
            eprintln!("the record moved to {current:?} under this worker");
            return REFUSED;
        }
        Err(error) => {
            eprintln!("{error}");
            return REFUSED;
        }
    };
    release(&store, &retained, &worktrees).unwrap();

    match order["mode"].as_str().unwrap() {
        "suspend" => {
            std::fs::write(scratch.join("ready"), retained.revision()).unwrap();
            std::thread::sleep(PATIENT);
            SUSPENDED_TOO_LONG
        }
        "publish" => {
            publish_selection(&retained, &remote, &text("selection"));
            PUBLISHED
        }
        mode => panic!("unknown worker mode {mode}"),
    }
}

fn publish_selection(retained: &Retained, remote: &Path, selection: &Path) {
    let candidates: Vec<String> = retained
        .outputs()
        .iter()
        .flat_map(|output| &output.artifacts)
        .filter(|artifact| artifact.kind == ArtifactKind::Candidate)
        .map(|artifact| artifact.object.to_string())
        .collect();
    let question = json!({
        "record": retained.revision(),
        "candidates": candidates,
        "remote_retained_outputs": remote_retains(remote, retained.outputs()).unwrap_or(false),
    });
    std::fs::write(selection, question.to_string()).unwrap();
}

fn remote_retains(remote: &Path, outputs: &[OutputBinding]) -> Option<bool> {
    let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work_key().as_str());
    let head = test_git(remote)
        .args(["rev-parse", "--verify", "--quiet", &record_ref])
        .output()
        .unwrap();
    if !head.status.success() {
        return Some(false);
    }
    let head = String::from_utf8(head.stdout).unwrap().trim().to_string();
    let record = WorkRecord::decode(&git_bytes(
        remote,
        &["cat-file", "blob", &format!("{head}:record.json")],
        None,
    ))
    .ok()?;
    let parents: BTreeSet<String> = git(remote, &["rev-list", "--parents", "-n", "1", &head])
        .split_whitespace()
        .skip(1)
        .map(str::to_string)
        .collect();
    let held = outputs.iter().all(|output| {
        record.outputs.contains(output)
            && output.artifacts.iter().all(|artifact| match artifact.kind {
                ArtifactKind::Candidate => parents.contains(artifact.object.as_str()),
                ArtifactKind::Json | ArtifactKind::Evidence => plain_git(
                    remote,
                    &[
                        "cat-file",
                        "-e",
                        &format!("{head}:artifacts/{}", artifact.object),
                    ],
                )
                .success(),
            })
    });
    Some(held)
}

fn exercise_release() -> Value {
    let world = World::new(2);
    let store = open(&world.clone, path(&world.remote)).unwrap();
    let [first, second] = <[OutputBinding; 2]>::try_from(world.outputs.clone()).unwrap();
    let [first_worktree, second_worktree] =
        <[PathBuf; 2]>::try_from(world.worktrees.clone()).unwrap();
    let base_worktree = world.clone.join("worktrees/base");
    git(
        &world.clone,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            path(&base_worktree),
            "main",
        ],
    );
    let plain = world.dir.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let missing = world.dir.path().join("missing");
    git(
        &world.clone,
        &["checkout", "-q", "--detach", &world.candidates[0]],
    );

    let Ok(Retention::Retained(retained_first)) =
        attempt(&store, None, std::slice::from_ref(&first))
    else {
        panic!("the first candidate is retained");
    };
    let everything = [
        &world.clone,
        &first_worktree,
        &second_worktree,
        &base_worktree,
        &plain,
    ];
    let mut measured = serde_json::Map::new();
    let mut names_path = true;
    let cases: [(&str, Vec<PathBuf>); 6] = [
        ("other_candidate_worktree", vec![second_worktree.clone()]),
        ("base_worktree", vec![base_worktree.clone()]),
        ("plain_directory", vec![plain.clone()]),
        ("missing_path", vec![missing.clone()]),
        ("main_worktree_at_candidate", vec![world.clone.clone()]),
        (
            "mixed_with_retained",
            vec![first_worktree.clone(), second_worktree.clone()],
        ),
    ];
    for (name, paths) in &cases {
        let outcome = release(&store, &retained_first, paths);
        if let Err(ReleaseError::NotRetainedWorktree { path: named, .. }) = &outcome {
            names_path &= paths.contains(named);
        }
        measured.insert((*name).into(), json!(release_name(&outcome)));
    }
    measured.insert("refusal_names_its_path".into(), json!(names_path));
    measured.insert(
        "nothing_removed_by_refusals".into(),
        json!(everything.iter().all(|kept| kept.exists())),
    );

    let twin = release(
        &store,
        &retained_first,
        std::slice::from_ref(&first_worktree),
    );
    measured.insert("corrected_twin".into(), json!(release_name(&twin)));
    measured.insert("twin_removed".into(), json!(!first_worktree.exists()));
    let listed = worktree_listing(&world.clone);
    measured.insert(
        "twin_entry_listed_after_release".into(),
        json!(listed.contains(path(&first_worktree))),
    );

    let current = observe(&store);
    let Ok(Retention::Retained(retained_second)) =
        attempt(&store, current.as_ref(), std::slice::from_ref(&second))
    else {
        panic!("the second candidate is retained");
    };
    let second_release = release(
        &store,
        &retained_second,
        std::slice::from_ref(&second_worktree),
    );
    measured.insert(
        "second_released_after_its_retention".into(),
        json!(release_name(&second_release)),
    );
    measured.insert(
        "listed_linked_worktrees_after_release".into(),
        json!(listed_linked_worktrees(&world.clone)),
    );
    measured.insert(
        "listed_worktree_is_the_unretained_base".into(),
        json!(worktree_listing(&world.clone).contains("worktrees/base")),
    );
    Value::Object(measured)
}

fn release_name(outcome: &Result<(), ReleaseError>) -> String {
    match outcome {
        Ok(()) => "released".into(),
        Err(ReleaseError::NotRetainedWorktree { .. }) => "refused".into(),
        Err(ReleaseError::Store(error)) => format!("store: {error}"),
    }
}

fn worktree_listing(clone: &Path) -> String {
    git(clone, &["worktree", "list", "--porcelain"])
}

fn listed_linked_worktrees(clone: &Path) -> usize {
    worktree_listing(clone)
        .lines()
        .filter(|line| line.starts_with("worktree "))
        .count()
        .saturating_sub(1)
}

fn release(
    store: &RecordAuthority,
    retained: &Retained,
    worktrees: &[PathBuf],
) -> Result<(), ReleaseError> {
    block(retained.release(store, worktrees, &CancellationToken::new()))
}

fn exercise_refusals() -> Value {
    let world = World::new(5);
    let store = open(&world.clone, path(&world.remote)).unwrap();
    let [first, second, third, fourth, fifth] =
        <[OutputBinding; 5]>::try_from(world.outputs.clone()).unwrap();
    let mut measured = serde_json::Map::new();
    let mut unchanged = true;
    let mut refused = |name: &str,
                       measured: &mut serde_json::Map<String, Value>,
                       observed: Option<&RecordHead>,
                       outputs: &[OutputBinding]| {
        let before = remote_head(&world.remote);
        let outcome = attempt(&store, observed, outputs);
        unchanged &= remote_head(&world.remote) == before;
        measured.insert(name.into(), json!(outcome_name(&outcome)));
    };

    let without_evidence = OutputBinding {
        artifacts: first
            .artifacts
            .iter()
            .filter(|artifact| artifact.kind != ArtifactKind::Evidence)
            .cloned()
            .collect(),
        ..first.clone()
    };
    refused("without_evidence", &mut measured, None, &[without_evidence]);
    let without_candidate = OutputBinding {
        artifacts: first
            .artifacts
            .iter()
            .filter(|artifact| artifact.kind != ArtifactKind::Candidate)
            .cloned()
            .collect(),
        ..first.clone()
    };
    refused(
        "without_candidate",
        &mut measured,
        None,
        &[without_candidate],
    );
    let two_candidates = OutputBinding {
        artifacts: first
            .artifacts
            .iter()
            .chain(
                second
                    .artifacts
                    .iter()
                    .filter(|a| a.kind == ArtifactKind::Candidate),
            )
            .cloned()
            .collect(),
        ..first.clone()
    };
    refused("two_candidates", &mut measured, None, &[two_candidates]);
    refused("nothing_offered", &mut measured, None, &[]);
    let mut wrong_digest = first.clone();
    for artifact in &mut wrong_digest.artifacts {
        if artifact.kind == ArtifactKind::Evidence {
            artifact.digest = artifact_digest(ArtifactKind::Evidence, b"another evaluation");
        }
    }
    refused(
        "wrong_evidence_digest",
        &mut measured,
        None,
        &[wrong_digest],
    );

    let corrected = attempt(&store, None, std::slice::from_ref(&first));
    measured.insert("corrected_twin".into(), json!(outcome_name(&corrected)));
    let head = observe(&store);

    let reused = OutputBinding {
        artifacts: second.artifacts.clone(),
        ..first.clone()
    };
    refused(
        "conflicting_reuse",
        &mut measured,
        head.as_ref(),
        std::slice::from_ref(&reused),
    );
    refused(
        "conflicting_within_offer",
        &mut measured,
        None,
        &[
            second.clone(),
            OutputBinding {
                producer: ProducerDigest(Digest::of_fields("test.other", &[b"producer"])),
                ..second.clone()
            },
        ],
    );

    let again = attempt(&store, head.as_ref(), std::slice::from_ref(&first));
    measured.insert("stable_slot".into(), json!(outcome_name(&again)));
    measured.insert(
        "stable_slot_kept_revision".into(),
        json!(remote_head(&world.remote) == head.as_ref().map(|head| head.revision().to_string())),
    );

    refused(
        "stale_head",
        &mut measured,
        None,
        std::slice::from_ref(&second),
    );
    let reread = observe(&store);
    let retried = attempt(&store, reread.as_ref(), std::slice::from_ref(&second));
    measured.insert("stale_head_reread".into(), json!(outcome_name(&retried)));
    measured.insert(
        "earlier_output_kept".into(),
        json!(
            observe(&store).is_some_and(|head| head.record().outputs.contains(&first)
                && head.record().outputs.contains(&second))
        ),
    );

    let hook = world.remote.join("hooks/post-receive");
    std::fs::write(
        &hook,
        "#!/bin/sh\nwhile read old new name; do\n  tree=$(git rev-parse \"$new^{tree}\")\n  \
         orphan=$(echo orphan | GIT_AUTHOR_NAME=x GIT_AUTHOR_EMAIL=x@x GIT_COMMITTER_NAME=x \
         GIT_COMMITTER_EMAIL=x@x git commit-tree \"$tree\")\n  git update-ref \"$name\" \"$orphan\"\ndone\n",
    )
    .unwrap();
    make_executable(&hook);
    let current = observe(&store);
    let dropped = attempt(&store, current.as_ref(), std::slice::from_ref(&third));
    measured.insert(
        "remote_dropped_candidate_parents".into(),
        json!(outcome_name(&dropped)),
    );

    std::fs::write(
        &hook,
        "#!/bin/sh\nwhile read old new name; do\n  \
         record=$(git rev-parse \"$new:record.json\")\n  \
         tree=$(printf '100644 blob %s\\trecord.json\\n' \"$record\" | git mktree)\n  \
         parents=$(git rev-list --parents -n 1 \"$new\" | cut -d ' ' -f 2- | sed 's/[^ ]*/-p &/g')\n  \
         stripped=$(echo stripped | GIT_AUTHOR_NAME=x GIT_AUTHOR_EMAIL=x@x GIT_COMMITTER_NAME=x \
         GIT_COMMITTER_EMAIL=x@x git commit-tree \"$tree\" $parents)\n  \
         git update-ref \"$name\" \"$stripped\"\ndone\n",
    )
    .unwrap();
    let current = observe(&store);
    let dropped = attempt(&store, current.as_ref(), std::slice::from_ref(&fourth));
    measured.insert(
        "remote_dropped_evidence_blobs".into(),
        json!(outcome_name(&dropped)),
    );
    let stripped = remote_head(&world.remote).unwrap();
    let parents_kept = git(
        &world.remote,
        &["rev-list", "--parents", "-n", "1", &stripped],
    )
    .split_whitespace()
    .skip(1)
    .any(|parent| fourth.artifacts.iter().any(|a| a.object.as_str() == parent));
    measured.insert("stripped_record_kept_parents".into(), json!(parents_kept));

    std::fs::write(
        &hook,
        "#!/bin/sh\nwhile read old new name; do git update-ref -d \"$name\"; done\n",
    )
    .unwrap();
    let current = observe(&store);
    let dropped = attempt(&store, current.as_ref(), std::slice::from_ref(&fifth));
    measured.insert(
        "remote_dropped_record".into(),
        json!(outcome_name(&dropped)),
    );

    std::fs::remove_file(&hook).unwrap();
    let recovered = attempt(&store, None, &[third, fourth, fifth]);
    measured.insert(
        "after_remote_recovered".into(),
        json!(outcome_name(&recovered)),
    );

    measured.insert("refusals_left_remote_unchanged".into(), json!(unchanged));
    Value::Object(measured)
}

fn attempt(
    store: &RecordAuthority,
    observed: Option<&RecordHead>,
    outputs: &[OutputBinding],
) -> Result<Retention, RetainError> {
    let cancel = CancellationToken::new();
    let scope = RecordScope {
        capability: CapabilityId("record.retain"),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: &Allowed,
        cancel: &cancel,
    };
    block(retain(store, &scope, observed, outputs))
}

fn outcome_name(outcome: &Result<Retention, RetainError>) -> String {
    match outcome {
        Ok(Retention::Retained(_)) => "retained".into(),
        Ok(Retention::Conflict { .. }) => "conflict".into(),
        Err(RetainError::NothingOffered) => "nothing_offered".into(),
        Err(RetainError::Incomplete { .. }) => "incomplete".into(),
        Err(RetainError::ConflictingOutput { .. }) => "conflicting_output".into(),
        Err(RetainError::NotRetained { .. }) => "not_retained".into(),
        Err(RetainError::NotSuperseded { .. }) => "not_superseded".into(),
        Err(RetainError::Leased { .. }) => "leased".into(),
        Err(RetainError::OutsideLease { .. }) => "outside_lease".into(),
        Err(RetainError::Lease(error)) => format!("lease: {error}"),
        Err(RetainError::Update(RecordUpdateError::Store(StoreError::Artifact(_)))) => {
            "artifact".into()
        }
        Err(RetainError::Update(error)) => format!("update: {error}"),
        Err(RetainError::Store(error)) => format!("store: {error}"),
        Err(RetainError::Settlement(error)) => format!("settlement: {error}"),
    }
}

fn observe(store: &RecordAuthority) -> Option<RecordHead> {
    block(store.read(&CancellationToken::new())).unwrap()
}

fn block<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn open(repository: &Path, remote: &str) -> Result<RecordAuthority, StoreError> {
    let git = GitCli::new(
        PathBuf::from("git"),
        String::new(),
        "FIDDLE_GITHUB_TOKEN",
        PATIENT,
    );
    block(RecordAuthority::open(
        repository,
        remote,
        NAMESPACE,
        work_key(),
        git,
        &CancellationToken::new(),
    ))
}

struct Allowed;

impl DeploymentPolicy for Allowed {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        DeploymentRule::Allow
    }
}

fn work_key() -> WorkKey {
    let invocation = INVOCATION.parse::<InvocationRef>().unwrap();
    WorkKey::derive("fiddle", &invocation).unwrap()
}

fn remote_head(remote: &Path) -> Option<String> {
    let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work_key().as_str());
    let output = test_git(remote)
        .args(["rev-parse", "--verify", "--quiet", &record_ref])
        .output()
        .unwrap();
    match output.status.success() {
        true => Some(String::from_utf8(output.stdout).unwrap().trim().to_string()),
        false => None,
    }
}

fn make_executable(file: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn test_git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fiddle test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "fiddle test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
    command
}

fn plain_git(dir: &Path, args: &[&str]) -> std::process::ExitStatus {
    test_git(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_bytes(dir, args, None))
        .unwrap()
        .trim()
        .to_string()
}

fn git_with_input(dir: &Path, args: &[&str], input: &[u8]) -> String {
    String::from_utf8(git_bytes(dir, args, Some(input)))
        .unwrap()
        .trim()
        .to_string()
}

fn git_bytes(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Vec<u8> {
    let mut child = test_git(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.unwrap_or_default()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}
