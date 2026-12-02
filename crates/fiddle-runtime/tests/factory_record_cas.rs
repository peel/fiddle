use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fiddle_runtime::core::{
    CapabilityId, DefinitionContract, DefinitionDigest, DeploymentRule, Digest, EffectName,
    GenerationId, InvocationRef, NodeId, NodeKey, ProducerDigest, ProducerProfile, RequestKey,
    WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::artifact::{artifact_digest, ArtifactKind, ArtifactRef, ObjectId};
use fiddle_runtime::factory::claim::ClaimPhase;
use fiddle_runtime::factory::git_record::{merge_disjoint, StoreError};
use fiddle_runtime::factory::record::{
    ClaimEntry, CompareResult, GenerationEntry, LeaseEntry, OutputBinding, RecordHead, WorkRecord,
    RECORD_SCHEMA,
};
use fiddle_runtime::factory::record_authority::{RecordAuthority, RecordScope, RecordUpdateError};
use fiddle_runtime::git::GitCli;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const WORKER: &str = "FIDDLE_RECORD_CAS_WORKER";
const NAMESPACE: &str = "fiddle/meta";
const FIRST_STORED: i32 = 0;
const FIRST_CONFLICT: i32 = 3;
const BARRIER_LIMIT: Duration = Duration::from_secs(60);
const PATIENT: Duration = Duration::from_secs(60);

#[test]
fn conditionally_publish_one_git_metadata_ref() {
    let measured =
        exercise(json!({"workers":2,"same_expected_head":true,"also_test_absent_ref":true}));
    assert_eq!(
        measured["rounds"],
        json!(["absent", "existing", "sequenced"]),
        "{measured}"
    );
    assert_eq!(measured["same_expected_head"], json!(true), "{measured}");
    assert_eq!(measured["stored_count"], json!(1), "{measured}");
    assert_eq!(measured["conflict_count"], json!(1), "{measured}");
    assert_eq!(
        measured["unrelated_entries_preserved_on_retry"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["artifact_parents_reachable"],
        json!(true),
        "{measured}"
    );
}

#[test]
fn a_record_lives_outside_the_branches_and_a_plain_clone_does_not_fetch_it() {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );
    let clone = dir.path().join("clone");
    git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
    let work = work_key("jira:ISP-namespace");
    let store = open(&clone, path(&remote), NAMESPACE, work.clone()).unwrap();
    let (first, _) = entry_for(&clone, &work, "first");
    let stored = put(
        &store,
        None,
        &merge_disjoint(&empty_record(&work), &first).unwrap(),
    )
    .unwrap();
    assert!(matches!(stored, CompareResult::Stored(_)), "{stored:?}");

    let expected = format!("refs/fiddle/records/{NAMESPACE}/{}", work.as_str());
    assert_eq!(store.record_ref(), expected);
    let listed = git(&remote, &["for-each-ref", "--format=%(refname)"]);
    assert_eq!(
        listed.lines().collect::<Vec<_>>(),
        vec![expected.as_str()],
        "the remote holds exactly the record ref and no branch: {listed}"
    );
    assert!(remote_head(&remote, &work).is_some(), "{listed}");

    let plain = dir.path().join("plain");
    git(dir.path(), &["clone", "-q", path(&remote), path(&plain)]);
    let fetched = git(&plain, &["for-each-ref", "--format=%(refname)"]);
    assert!(
        !fetched.lines().any(|name| name.ends_with(work.as_str())),
        "a plain clone fetched the record: {fetched}"
    );

    let git_cli = GitCli::new(PathBuf::from("git"), String::new(), "", PATIENT);
    let reached = block(RecordAuthority::reach(
        &clone,
        path(&remote),
        NAMESPACE,
        git_cli,
        &CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(reached, 1, "reach counts the records under the namespace");
}

#[test]
fn a_shallow_record_repository_is_refused_and_its_full_twin_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );
    let seed = dir.path().join("seed");
    git(dir.path(), &["clone", "-q", path(&remote), path(&seed)]);
    for message in ["one", "two"] {
        git(&seed, &["commit", "-q", "--allow-empty", "-m", message]);
    }
    git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let url = format!("file://{}", remote.display());
    let shallow = dir.path().join("shallow");
    git(
        dir.path(),
        &["clone", "-q", "--depth", "1", &url, path(&shallow)],
    );
    let full = dir.path().join("full");
    git(dir.path(), &["clone", "-q", &url, path(&full)]);
    let work = work_key("jira:ISP-shallow");

    let refused = open(&shallow, &url, NAMESPACE, work.clone());
    let text = rendered(&refused);
    assert_eq!(open_outcome(refused), "shallow", "{text}");
    assert!(
        text.contains("fetch-depth: 0"),
        "the refusal names the remedy: {text}"
    );

    let store = open(&full, &url, NAMESPACE, work.clone()).unwrap();
    let (first, _) = entry_for(&full, &work, "first");
    let stored = put(
        &store,
        None,
        &merge_disjoint(&empty_record(&work), &first).unwrap(),
    );
    assert_eq!(outcome(stored), "stored");
}

#[test]
fn a_redirected_repository_is_refused_and_its_corrected_twin_is_retained() {
    let measured = exercise_redirects();
    assert_eq!(
        measured,
        json!({
            "resolves_through_redirect": {"alternates": true, "commondir": true, "gitfile": true},
            "redirected": {
                "alternates": "redirected:object alternates",
                "commondir": "redirected:common directory",
                "gitfile": "redirected:git directory",
            },
            "nothing_published": {"alternates": true, "commondir": true, "gitfile": true},
            "corrected_twin": {"alternates": "stored", "commondir": "stored", "gitfile": "stored"},
            "retained_after_prune": {"alternates": true, "commondir": true, "gitfile": true},
        })
    );
}

#[test]
fn each_refusal_names_its_reason_and_its_corrected_twin_is_stored() {
    let measured = exercise_refusals();
    assert_eq!(
        measured,
        json!({
            "foreign_work_store": ["foreign_record", "stored"],
            "foreign_record_read": ["foreign_record", "read"],
            "predecessor_not_a_record": ["predecessor", "stored"],
            "stale_expectation": ["conflict", "stored"],
            "conflict_names_current": true,
            "identical_retry": ["stored", "conflict"],
            "identical_retry_names_its_own_revision": true,
            "remote_hook_rejection": ["rejected", "stored"],
            "invalid_artifact": ["artifact", "stored"],
            "entry_conflict": ["entry_conflict", "merged"],
            "identical_entry_merged_once": true,
            "predecessor_unreadable": ["unavailable", "stored"],
            "invalid_remote": ["invalid_remote:Malformed", "opened"],
            "invalid_namespace": ["invalid_namespace", "opened"],
            "remote_unchanged_by_refusals": true,
        })
    );
}

#[test]
fn only_an_allowed_remote_form_opens_and_nothing_else_runs_git() {
    let measured = exercise_userinfo();
    let expected_refusals: serde_json::Map<String, Value> = REFUSED_REMOTES
        .iter()
        .map(|(name, _, rule)| (name.to_string(), json!(format!("invalid_remote:{rule}"))))
        .collect();
    let expected_twins: serde_json::Map<String, Value> = ALLOWED_REMOTES
        .iter()
        .map(|(name, _)| (name.to_string(), json!("opened")))
        .collect();
    assert_eq!(
        measured["refused"],
        Value::Object(expected_refusals),
        "{measured}"
    );
    assert_eq!(
        measured["twins"],
        Value::Object(expected_twins),
        "{measured}"
    );
    assert_eq!(
        measured["checks"],
        json!({
            "refused_cases": REFUSED_REMOTES.len(),
            "allowed_cases": ALLOWED_REMOTES.len(),
            "refusal_leaks": false,
            "git_runs_for_refusals": 0,
            "git_runs_for_twins": true,
            "debug_leaks": false,
            "debug_names_host": true,
            "transport_error": "unavailable",
            "transport_error_redacted": true,
            "git_word_kept": true,
            "git_user_redacted_as_token": true,
        })
    );
}

#[test]
fn a_config_rewrite_or_alias_of_the_remote_is_refused() {
    assert_eq!(
        exercise_config_rewrites(),
        json!({
            "insteadof": "invalid_remote:UrlRewrite",
            "pushinsteadof": "invalid_remote:UrlRewrite",
            "configured_remote_url": "invalid_remote:ConfiguredRemote",
            "configured_remote_uploadpack": "invalid_remote:ConfiguredRemote",
            "other_configured_remote": "opened",
            "twin_without_rewrites": "opened",
            "refusal_leaks": false,
        })
    );
}

#[test]
fn a_leftover_ref_lock_is_never_read_as_a_conflict() {
    assert_eq!(
        exercise_locks(),
        json!({
            "remote_lock_on_existing_ref": ["unavailable", "stored"],
            "remote_lock_on_absent_ref": ["unavailable", "stored"],
            "local_lock_on_observed_ref": ["unavailable", "read"],
            "declined_by_a_hook": ["rejected", "stored"],
            "created_during_the_push": ["conflict", "read"],
        })
    );
}

#[test]
fn a_hanging_remote_ends_unavailable_within_the_timeout() {
    let measured = exercise_hanging_remote();
    assert_eq!(measured["read"], json!("unavailable"), "{measured}");
    assert_eq!(measured["store"], json!("unavailable"), "{measured}");
    assert_eq!(measured["bounded"], json!(true), "{measured}");
}

#[test]
fn a_linked_worktree_is_stored_and_a_borrowed_one_is_refused() {
    assert_eq!(
        exercise_worktrees(),
        json!({
            "linked_worktree": "stored",
            "retained_after_prune": true,
            "gitfile_to_another_worktree": "redirected:git directory",
            "nothing_published_by_borrower": true,
            "linked_worktree_with_alternates": "redirected:object alternates",
        })
    );
}

#[test]
#[ignore = "runs only as a worker process that conditionally_publish_one_git_metadata_ref spawns"]
fn record_worker() {
    let order: Value = serde_json::from_str(
        &std::env::var(WORKER).expect("this test runs only as a spawned worker process"),
    )
    .unwrap();
    std::process::exit(work_as_worker(&order));
}

fn exercise(input: Value) -> Value {
    assert_eq!(input["workers"], json!(2), "this driver races two workers");
    assert_eq!(input["same_expected_head"], json!(true));
    assert_eq!(input["also_test_absent_ref"], json!(true));

    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );
    let clones: Vec<PathBuf> = ["a", "b"]
        .iter()
        .map(|name| {
            let clone = dir.path().join(name);
            git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
            clone
        })
        .collect();
    let work = work_key("jira:ISP-42");

    let mut rounds = Vec::new();
    let mut stored = Vec::new();
    let mut conflicts = Vec::new();
    let mut same_head = true;
    let mut preserved = true;
    let mut created = Vec::new();
    for label in ["absent", "existing", "sequenced"] {
        let measured = race(dir.path(), &remote, &clones, label);
        rounds.push(label);
        stored.push(measured.stored);
        conflicts.push(measured.conflicts);
        same_head &= measured.same_head;
        preserved &= measured.preserved;
        created.extend(measured.created);
    }

    for clone in &clones {
        std::fs::remove_dir_all(clone).unwrap();
    }
    let reachable = retained_in_remote(&remote, &work, &created, 7);

    json!({
        "rounds": rounds,
        "same_expected_head": same_head,
        "stored_count": agreed(&stored),
        "conflict_count": agreed(&conflicts),
        "per_round_stored": stored,
        "per_round_conflicts": conflicts,
        "unrelated_entries_preserved_on_retry": preserved,
        "artifact_parents_reachable": reachable,
    })
}

struct Round {
    stored: usize,
    conflicts: usize,
    same_head: bool,
    preserved: bool,
    created: Vec<Created>,
}

#[derive(Clone, Debug)]
struct Created {
    candidate: String,
    json: String,
    claim: String,
}

fn race(dir: &Path, remote: &Path, clones: &[PathBuf], label: &str) -> Round {
    let barrier = dir.join(format!("barrier-{label}"));
    std::fs::create_dir_all(&barrier).unwrap();
    let names: Vec<String> = ["a", "b"].iter().map(|n| format!("{label}-{n}")).collect();
    let mut children: Vec<Child> = names
        .iter()
        .zip(clones)
        .map(|(name, clone)| spawn_worker(name, clone, remote, &barrier))
        .collect();

    let deadline = Instant::now() + BARRIER_LIMIT;
    while !names
        .iter()
        .all(|name| barrier.join(format!("ready-{name}")).exists())
    {
        if let Some(index) = children
            .iter_mut()
            .position(|child| child.try_wait().unwrap().is_some())
        {
            let output = children.remove(index).wait_with_output().unwrap();
            panic!(
                "worker {} left before the barrier with {}: {}",
                names[index],
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert!(
            Instant::now() < deadline,
            "the workers never reached the barrier"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let outputs: Vec<std::process::Output> = match label {
        "sequenced" => children
            .into_iter()
            .zip(&names)
            .map(|(child, name)| {
                std::fs::write(barrier.join(format!("go-{name}")), b"go").unwrap();
                child.wait_with_output().unwrap()
            })
            .collect(),
        _ => {
            for name in &names {
                std::fs::write(barrier.join(format!("go-{name}")), b"go").unwrap();
            }
            children
                .into_iter()
                .map(|child| child.wait_with_output().unwrap())
                .collect()
        }
    };

    let statuses: Vec<Option<i32>> = outputs.iter().map(|output| output.status.code()).collect();
    let reports: Vec<Value> = names
        .iter()
        .zip(&outputs)
        .map(|(name, output)| {
            let text = std::fs::read_to_string(barrier.join(format!("result-{name}.json")))
                .unwrap_or_else(|_| {
                    panic!(
                        "worker {name} wrote no result; statuses {statuses:?}: {}",
                        String::from_utf8_lossy(&output.stderr)
                    )
                });
            serde_json::from_str(&text).unwrap()
        })
        .collect();

    let stored = statuses
        .iter()
        .filter(|code| **code == Some(FIRST_STORED))
        .count();
    let conflicts = statuses
        .iter()
        .filter(|code| **code == Some(FIRST_CONFLICT))
        .count();
    let same_head = reports[0]["read"] == reports[1]["read"];

    let verify = dir.join(format!("verify-{label}"));
    git(dir, &["init", "-q", "-b", "main", path(&verify)]);
    let record_ref = format!(
        "refs/fiddle/records/{NAMESPACE}/{}",
        work_key("jira:ISP-42").as_str()
    );
    git(
        &verify,
        &["fetch", "-q", "--no-tags", path(remote), &record_ref],
    );
    let head = git(&verify, &["rev-parse", "FETCH_HEAD"]);
    let final_record = record_at(&verify, &head);

    let winner = reports
        .iter()
        .zip(&statuses)
        .find(|(_, code)| **code == Some(FIRST_STORED))
        .map(|(report, _)| report.clone());
    let loser = reports
        .iter()
        .zip(&statuses)
        .find(|(_, code)| **code == Some(FIRST_CONFLICT))
        .map(|(report, _)| report.clone());
    let preserved = match (winner, loser) {
        (Some(winner), Some(loser)) => {
            let winner_revision = winner["revision"].as_str().unwrap().to_string();
            let winner_record = record_at(&verify, &winner_revision);
            let first_parent = git(&verify, &["rev-parse", &format!("{head}^1")]);
            let claims: BTreeSet<String> = final_record
                .claims
                .iter()
                .map(|claim| claim.id.to_string())
                .collect();
            loser["retry"] == json!("stored")
                && loser["conflict_current"] == json!(winner_revision)
                && loser["revision"] == json!(head)
                && first_parent == winner_revision
                && claims.contains(winner["claim"].as_str().unwrap())
                && claims.contains(loser["claim"].as_str().unwrap())
                && winner_record
                    .outputs
                    .iter()
                    .all(|output| final_record.outputs.contains(output))
                && winner_record
                    .claims
                    .iter()
                    .all(|claim| final_record.claims.contains(claim))
        }
        _ => false,
    };
    std::fs::remove_dir_all(&verify).unwrap();

    let created = reports
        .iter()
        .map(|report| Created {
            candidate: report["candidate"].as_str().unwrap().to_string(),
            json: report["json"].as_str().unwrap().to_string(),
            claim: report["claim"].as_str().unwrap().to_string(),
        })
        .collect();
    Round {
        stored,
        conflicts,
        same_head,
        preserved,
        created,
    }
}

fn spawn_worker(name: &str, clone: &Path, remote: &Path, barrier: &Path) -> Child {
    let order = json!({
        "name": name,
        "clone": clone,
        "remote": remote,
        "barrier": barrier,
    });
    Command::new(std::env::current_exe().unwrap())
        .args([
            "record_worker",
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

fn work_as_worker(order: &Value) -> i32 {
    let name = order["name"].as_str().unwrap();
    let clone = PathBuf::from(order["clone"].as_str().unwrap());
    let remote = order["remote"].as_str().unwrap();
    let barrier = PathBuf::from(order["barrier"].as_str().unwrap());
    let work = work_key("jira:ISP-42");
    let store = open(&clone, remote, NAMESPACE, work.clone()).unwrap();

    let head = observe(&store).unwrap();
    let read = head.as_ref().map(|head| head.revision().to_string());
    let base = head
        .map(|head| head.into_record())
        .unwrap_or_else(|| empty_record(&work));
    let (entry, created) = entry_for(&clone, &work, name);
    let ours = merge_disjoint(&base, &entry).unwrap();

    std::fs::write(barrier.join(format!("ready-{name}")), name).unwrap();
    let deadline = Instant::now() + BARRIER_LIMIT;
    while !barrier.join(format!("go-{name}")).exists() {
        if Instant::now() > deadline {
            return 2;
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    let first = put(&store, read.as_deref(), &ours).unwrap();
    let (code, revision, retry, conflict_current) = match first {
        CompareResult::Stored(head) => (
            FIRST_STORED,
            head.revision().to_string(),
            Value::Null,
            Value::Null,
        ),
        CompareResult::Conflict { current } => {
            let current_head = observe(&store).unwrap().expect("a conflict leaves a head");
            assert_eq!(Some(current_head.revision()), current.as_deref());
            let merged = merge_disjoint(current_head.record(), &entry).unwrap();
            match put(&store, Some(current_head.revision()), &merged).unwrap() {
                CompareResult::Stored(head) => (
                    FIRST_CONFLICT,
                    head.revision().to_string(),
                    json!("stored"),
                    json!(current),
                ),
                CompareResult::Conflict { current } => (
                    FIRST_CONFLICT,
                    String::new(),
                    json!(format!("conflict:{current:?}")),
                    json!(current),
                ),
            }
        }
    };
    let report = json!({
        "read": read,
        "revision": revision,
        "retry": retry,
        "conflict_current": conflict_current,
        "candidate": created.candidate,
        "json": created.json,
        "claim": created.claim,
    });
    std::fs::write(
        barrier.join(format!("result-{name}.json")),
        report.to_string(),
    )
    .unwrap();
    code
}

fn exercise_redirects() -> Value {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );

    let mut resolves = BTreeMap::new();
    let mut redirected = BTreeMap::new();
    let mut nothing = BTreeMap::new();
    let mut twins = BTreeMap::new();
    let mut created = Vec::new();
    for kind in ["alternates", "commondir", "gitfile"] {
        let work = work_key(&format!("jira:ISP-{kind}"));
        let other = dir.path().join(format!("other-{kind}"));
        git(dir.path(), &["init", "-q", "-b", "main", path(&other)]);
        let (entry, made) = entry_for(&other, &work, kind);
        git(&other, &["update-ref", "refs/heads/main", &made.candidate]);

        let named = dir.path().join(format!("named-{kind}"));
        git(dir.path(), &["clone", "-q", path(&remote), path(&named)]);
        let other_git = other.join(".git").canonicalize().unwrap();
        match kind {
            "alternates" => std::fs::write(
                named.join(".git/objects/info/alternates"),
                format!("{}\n", other_git.join("objects").display()),
            )
            .unwrap(),
            "commondir" => std::fs::write(
                named.join(".git/commondir"),
                format!("{}\n", other_git.display()),
            )
            .unwrap(),
            "gitfile" => {
                std::fs::remove_dir_all(named.join(".git")).unwrap();
                std::fs::write(
                    named.join(".git"),
                    format!("gitdir: {}\n", other_git.display()),
                )
                .unwrap();
            }
            other => panic!("no redirect is named {other}"),
        }
        let found = plain_git(&named, &["cat-file", "-e", &made.candidate]).success()
            && plain_git(&named, &["cat-file", "-e", &made.json]).success();
        resolves.insert(kind, json!(found));

        let record = merge_disjoint(&empty_record(&work), &entry).unwrap();
        let refused = match open(&named, path(&remote), NAMESPACE, work.clone()) {
            Ok(store) => outcome(put(&store, None, &record)),
            Err(error) => error_name(&error),
        };
        redirected.insert(kind, json!(refused));
        nothing.insert(kind, json!(remote_head(&remote, &work).is_none()));

        let twin = dir.path().join(format!("twin-{kind}"));
        git(dir.path(), &["clone", "-q", path(&remote), path(&twin)]);
        git(&twin, &["fetch", "-q", "--no-tags", path(&other), "main"]);
        let content = git_bytes(&other, &["cat-file", "blob", &made.json], None);
        let rewritten = git_with_input(&twin, &["hash-object", "-w", "--stdin"], &content);
        assert_eq!(rewritten, made.json);
        let store = open(&twin, path(&remote), NAMESPACE, work.clone()).unwrap();
        twins.insert(kind, json!(outcome(put(&store, None, &record))));

        std::fs::remove_dir_all(&other).unwrap();
        std::fs::remove_dir_all(&named).unwrap();
        std::fs::remove_dir_all(&twin).unwrap();
        created.push((kind, work, made));
    }

    let mut retained = BTreeMap::new();
    for (kind, work, made) in &created {
        retained.insert(
            *kind,
            json!(retained_in_remote(
                &remote,
                work,
                std::slice::from_ref(made),
                2
            )),
        );
    }

    json!({
        "resolves_through_redirect": resolves,
        "redirected": redirected,
        "nothing_published": nothing,
        "corrected_twin": twins,
        "retained_after_prune": retained,
    })
}

const HANG: Duration = Duration::from_secs(20);
const TIMEOUT: Duration = Duration::from_secs(2);
const TIMEOUT_SLACK: Duration = Duration::from_secs(3);
const REFUSED_REMOTES: [(&str, &str, &str); 30] = [
    (
        "network_path_userinfo",
        "//user:secret@example.invalid/record.git",
        "NetworkPath",
    ),
    (
        "network_path_extra_slash",
        "///user:secret@example.invalid/record.git",
        "NetworkPath",
    ),
    (
        "network_path",
        "//example.invalid/record.git",
        "NetworkPath",
    ),
    (
        "scp_query_token",
        "git@example.invalid:o/record.git?tk9xq7",
        "QueryOrFragment",
    ),
    (
        "scp_fragment_token",
        "git@example.invalid:o/record.git#tk9xq7",
        "QueryOrFragment",
    ),
    (
        "https_password",
        "https://user:secret@127.0.0.1:1/record.git",
        "HttpsUserInfo",
    ),
    (
        "https_user",
        "https://user@127.0.0.1:1/record.git",
        "HttpsUserInfo",
    ),
    (
        "http_token",
        "HTTP://secret@127.0.0.1:1/record.git",
        "Scheme",
    ),
    (
        "ssh_password",
        "ssh://user:secret@example.invalid/record.git",
        "UserName",
    ),
    (
        "scp_password",
        "user:secret@example.invalid:record.git",
        "ScpPath",
    ),
    (
        "helper_https",
        "https::https://tk9xq7@127.0.0.1:1/record.git",
        "RemoteHelper",
    ),
    (
        "ftps_token",
        "ftps://tk9xq7@127.0.0.1:1/record.git",
        "Scheme",
    ),
    ("ftp_token", "ftp://tk9xq7@127.0.0.1:1/record.git", "Scheme"),
    (
        "ssh_encoded_password",
        "ssh://user%3ASECRET@example.invalid/record.git",
        "PercentEncoding",
    ),
    ("http", "http://127.0.0.1:1/record.git", "Scheme"),
    ("git_protocol", "git://127.0.0.1:1/record.git", "Scheme"),
    (
        "git_plus_ssh",
        "git+ssh://example.invalid/record.git",
        "Scheme",
    ),
    ("ext_helper", "ext::sh -c x", "RemoteHelper"),
    (
        "scp_encoded_password",
        "user%3Asecret@example.invalid:record.git",
        "PercentEncoding",
    ),
    ("relative_path", "record.git", "RelativePath"),
    (
        "relative_with_colon",
        "repos/record.git:old",
        "RelativePath",
    ),
    (
        "file_authority",
        "file://example.invalid/tmp/record.git",
        "FileAuthority",
    ),
    (
        "host_characters",
        "https://exa_mple.invalid/record.git",
        "Host",
    ),
    (
        "https_query_token",
        "https://127.0.0.1:1/record.git?access_token=tk9xq7",
        "QueryOrFragment",
    ),
    (
        "https_fragment_token",
        "https://127.0.0.1:1/record.git#tk9xq7",
        "QueryOrFragment",
    ),
    (
        "ssh_query_token",
        "ssh://example.invalid/record.git?tk9xq7",
        "QueryOrFragment",
    ),
    (
        "scp_remote_name",
        "example.invalid:record.git",
        "ScpPathWithoutSlash",
    ),
    ("ipv6_host", "ssh://[::1]/record.git", "Host"),
    (
        "scp_password_with_slash",
        "user:secret@example.invalid:o/record.git",
        "ScpPath",
    ),
    ("url_without_path", "https://127.0.0.1:1", "MissingPath"),
];
const ALLOWED_REMOTES: [(&str, &str); 8] = [
    ("absolute_path", "/srv/git/record.git"),
    ("file_url", "file:///srv/git/record.git"),
    ("https", "https://127.0.0.1:1/record.git"),
    ("ssh_user", "ssh://user@example.invalid/record.git"),
    ("ssh_port", "ssh://example.invalid:2222/record.git"),
    ("scp_user", "git@example.invalid:o/record.git"),
    ("scp", "example.invalid:o/record.git"),
    (
        "scp_absolute_path",
        "git@example.invalid:/srv/git/record.git",
    ),
];

fn leaks(text: &str) -> bool {
    ["secret", "SECRET", "tk9xq7", "user:", "user@", "user%3A"]
        .iter()
        .any(|word| text.contains(word))
}

fn rendered<T: std::fmt::Debug>(result: &Result<T, StoreError>) -> String {
    match result {
        Ok(value) => format!("{value:?}"),
        Err(error) => format!("{error} {error:?}"),
    }
}

const TOKEN: &str = "ghs_tk9xq7RecordStoreSentinel";
const HEADER_KEY: &str = "http.https://github.com/.extraHeader";
const RECORDING_GIT: &str = r#"#!/bin/sh
op=local
for a in "$@"; do case "$a" in ls-remote|fetch|push) op=$a;; esac; done
got=
n=0
while [ "$n" -lt "${GIT_CONFIG_COUNT:-0}" ]; do
  eval "got=\"\$got\${GIT_CONFIG_KEY_$n-}=\${GIT_CONFIG_VALUE_$n-}|\""
  n=$((n + 1))
done
if [ "$got" = '@WANT@' ]; then h=match; else h=other; fi
printf '%s %s %s\n' "$op" "$h" "$*" >> '@CALLS@'
if [ "$op" = push ] && [ -e '@FAIL@' ]; then echo "fatal: $GIT_CONFIG_VALUE_1 @TOKEN@" >&2; exit 128; fi
exec git "$@"
"#;

fn header_of(token: &str) -> String {
    use base64::Engine;
    format!(
        "Authorization: Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"))
    )
}

fn call_site(line: &str) -> String {
    let mut fields = line.split(' ');
    let op = fields.next().unwrap_or_default();
    let args: Vec<&str> = fields.skip(1).collect();
    let last = args.last().copied().unwrap_or_default();
    match op {
        "push" => "push".to_string(),
        "ls-remote" if args.contains(&"--exit-code") => "ls-remote --exit-code".to_string(),
        "ls-remote" if last.ends_with("/*") => "ls-remote <pattern>".to_string(),
        "fetch" if last.contains(":refs/fiddle/observed/") => "fetch observed".to_string(),
        "fetch" if last.ends_with(":refs/fiddle/peeked") => "fetch peeked".to_string(),
        _ => format!("unknown: {line}"),
    }
}

#[test]
fn every_network_call_of_the_store_offers_the_header_and_no_argv_or_error_holds_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );
    let clone = dir.path().join("clone");
    git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
    let calls = dir.path().join("calls");
    let recorder = dir.path().join("recording-git");
    let want = format!(
        "{HEADER_KEY}=|{HEADER_KEY}={}|credential.helper=|",
        header_of(TOKEN)
    );
    std::fs::write(
        &recorder,
        RECORDING_GIT
            .replace("@WANT@", &want)
            .replace("@CALLS@", path(&calls))
            .replace("@FAIL@", path(&dir.path().join("fail-push")))
            .replace("@TOKEN@", TOKEN),
    )
    .unwrap();
    make_executable(&recorder);
    let git_cli = GitCli::new(
        recorder.clone(),
        TOKEN.to_string(),
        "FIDDLE_GITHUB_TOKEN",
        PATIENT,
    );
    let work = work_key("jira:ISP-header");
    let store = block(RecordAuthority::open(
        &clone,
        path(&remote),
        NAMESPACE,
        work.clone(),
        git_cli.clone(),
        &CancellationToken::new(),
    ))
    .unwrap();
    let (first, _) = entry_for(&clone, &work, "first");
    let head = match put(
        &store,
        None,
        &merge_disjoint(&empty_record(&work), &first).unwrap(),
    )
    .unwrap()
    {
        CompareResult::Stored(head) => head,
        other => panic!("the first record was not stored: {other:?}"),
    };
    assert!(observe(&store).unwrap().is_some());
    let peeked = block(store.peek(&CancellationToken::new()));
    assert!(matches!(peeked, Ok(Some(_))), "{}", rendered(&peeked));
    let reached = block(RecordAuthority::reach(
        &clone,
        path(&remote),
        NAMESPACE,
        git_cli,
        &CancellationToken::new(),
    ));
    assert_eq!(reached, Ok(1));
    std::fs::write(dir.path().join("fail-push"), b"").unwrap();
    let (second, _) = entry_for(&clone, &work, "second");
    let failed = put(
        &store,
        Some(head.revision()),
        &merge_disjoint(head.record(), &second).unwrap(),
    );
    let error = rendered(&failed);

    let log = std::fs::read_to_string(&calls).unwrap();
    let (local, networked): (Vec<&str>, Vec<&str>) =
        log.lines().partition(|line| line.starts_with("local "));
    let mut sites: BTreeMap<String, usize> = BTreeMap::new();
    for line in &networked {
        *sites.entry(call_site(line)).or_default() += 1;
    }
    assert_eq!(
        sites,
        BTreeMap::from([
            ("fetch observed".to_string(), 1),
            ("fetch peeked".to_string(), 1),
            ("ls-remote --exit-code".to_string(), 2),
            ("ls-remote <pattern>".to_string(), 1),
            ("push".to_string(), 2),
        ]),
        "{} networked and {} local calls logged: {log}",
        networked.len(),
        local.len()
    );
    for line in &networked {
        assert!(
            line.split(' ').nth(1) == Some("match"),
            "a networked call had no header: {line}"
        );
    }
    assert!(!local.is_empty(), "{log}");
    for line in &local {
        assert!(
            line.split(' ').nth(1) == Some("other"),
            "a local call carried the header: {line}"
        );
    }
    assert!(!log.contains(TOKEN), "a git argv held the token: {log}");
    assert!(
        !log.contains(&header_of(TOKEN)),
        "a git argv held the header: {log}"
    );
    assert!(failed.is_err(), "{error}");
    assert!(
        !error.contains(TOKEN) && !error.contains(&header_of(TOKEN)),
        "{error}"
    );
    assert!(
        error.contains("[redacted]"),
        "the failure keeps its shape with the token redacted: {error}"
    );
}

fn exercise_userinfo() -> Value {
    let dir = tempfile::tempdir().unwrap();
    let repository = dir.path().join("repository");
    git(dir.path(), &["init", "-q", "-b", "main", path(&repository)]);
    let calls = dir.path().join("git-calls");
    let recorder = dir.path().join("recording-git");
    std::fs::write(
        &recorder,
        format!(
            "#!/bin/sh\necho \"$*\" >> {}\nexec git \"$@\"\n",
            calls.display()
        ),
    )
    .unwrap();
    make_executable(&recorder);
    let echo = dir.path().join("echoing-ssh");
    std::fs::write(
        &echo,
        "#!/bin/sh\necho \"ssh: connect to $* refused\" >&2\nexit 255\n",
    )
    .unwrap();
    make_executable(&echo);
    git(&repository, &["config", "core.sshCommand", path(&echo)]);
    git(
        &repository,
        &[
            "config",
            "remote.example.invalid:record.git.url",
            "https://user:tk9xq7@127.0.0.1:1/record.git",
        ],
    );
    let recorded = || {
        std::fs::read_to_string(&calls)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    };
    let attempt = |remote: &str| {
        open_using(
            &repository,
            remote,
            NAMESPACE,
            work_key("jira:ISP-7"),
            &recorder,
        )
    };

    let mut refused = serde_json::Map::new();
    let mut refusal_text = String::new();
    for (name, remote, _) in REFUSED_REMOTES {
        let result = attempt(remote);
        refusal_text.push_str(&rendered(&result));
        refused.insert(name.into(), json!(open_outcome(result)));
    }
    let runs_for_refusals = recorded();

    let mut twins = serde_json::Map::new();
    let mut debug = String::new();
    for (name, twin) in ALLOWED_REMOTES {
        let result = attempt(twin);
        debug.push_str(&rendered(&result));
        twins.insert(name.into(), json!(open_outcome(result)));
    }
    let runs_for_twins = recorded() > runs_for_refusals;

    let transported = observe(&attempt("ssh://user@example.invalid/record.git").unwrap());
    let transport_text = rendered(&transported);
    let git_user = observe(&attempt("ssh://git@example.invalid/record.git").unwrap());
    let git_user_text = rendered(&git_user);
    json!({
        "refused": refused,
        "twins": twins,
        "checks": {
            "refused_cases": REFUSED_REMOTES.len(),
            "allowed_cases": ALLOWED_REMOTES.len(),
            "refusal_leaks": leaks(&refusal_text),
            "git_runs_for_refusals": runs_for_refusals,
            "git_runs_for_twins": runs_for_twins,
            "debug_leaks": leaks(&debug),
            "debug_names_host": debug.contains("127.0.0.1:1/record.git"),
            "transport_error": read_outcome(transported),
            "transport_error_redacted": transport_text.contains("[redacted]@example.invalid")
                && !leaks(&transport_text),
            "git_word_kept": git_user_text.contains("git-upload-pack"),
            "git_user_redacted_as_token": git_user_text.contains("[redacted]@example.invalid")
                && !git_user_text.contains("git@example.invalid"),
        },
    })
}

fn exercise_config_rewrites() -> Value {
    let dir = tempfile::tempdir().unwrap();
    let repository = dir.path().join("repository");
    git(dir.path(), &["init", "-q", "-b", "main", path(&repository)]);
    let https = "https://127.0.0.1:1/record.git";
    let ssh = "ssh://example.invalid/o/record.git";
    let mut text = String::new();
    let mut attempt = |remote: &str, key: &str, value: &str| {
        git(&repository, &["config", key, value]);
        let result = open(&repository, remote, NAMESPACE, work_key("jira:ISP-11"));
        git(&repository, &["config", "--unset", key]);
        text.push_str(&rendered(&result));
        open_outcome(result)
    };
    let insteadof = attempt(
        https,
        "url.https://user:tk9xq7@127.0.0.1:1/.insteadOf",
        "https://127.0.0.1:1/",
    );
    let pushinsteadof = attempt(
        https,
        "url.https://user:tk9xq7@127.0.0.1:1/.pushInsteadOf",
        "https://127.0.0.1:1/",
    );
    let configured_url = attempt(
        https,
        &format!("remote.{https}.url"),
        "https://user:tk9xq7@127.0.0.1:1/record.git",
    );
    let configured_uploadpack = attempt(
        ssh,
        &format!("remote.{ssh}.uploadpack"),
        "tk9xq7-upload-pack",
    );
    let other = attempt(
        https,
        &format!("remote.{ssh}.url"),
        "https://user:tk9xq7@127.0.0.1:1/record.git",
    );
    let twin = open_outcome(open(&repository, https, NAMESPACE, work_key("jira:ISP-11")));
    json!({
        "insteadof": insteadof,
        "pushinsteadof": pushinsteadof,
        "configured_remote_url": configured_url,
        "configured_remote_uploadpack": configured_uploadpack,
        "other_configured_remote": other,
        "twin_without_rewrites": twin,
        "refusal_leaks": leaks(&text),
    })
}

fn exercise_locks() -> Value {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );
    let clone = dir.path().join("clone");
    git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
    let lock = |root: &Path, reference: &str| {
        let lock = root.join(format!("{reference}.lock"));
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, b"").unwrap();
        lock
    };

    let work = work_key("jira:ISP-locked");
    let store = open(&clone, path(&remote), NAMESPACE, work.clone()).unwrap();
    let (first, _) = entry_for(&clone, &work, "first");
    let head = match put(
        &store,
        None,
        &merge_disjoint(&empty_record(&work), &first).unwrap(),
    )
    .unwrap()
    {
        CompareResult::Stored(head) => head,
        other => panic!("the first record was not stored: {other:?}"),
    };
    let (second, _) = entry_for(&clone, &work, "second");
    let next = merge_disjoint(head.record(), &second).unwrap();
    let held = lock(&remote, &store.record_ref());
    let locked = outcome(put(&store, Some(head.revision()), &next));
    std::fs::remove_file(&held).unwrap();
    let existing = json!([locked, outcome(put(&store, Some(head.revision()), &next))]);

    let absent_work = work_key("jira:ISP-locked-absent");
    let absent = open(&clone, path(&remote), NAMESPACE, absent_work.clone()).unwrap();
    let (entry, _) = entry_for(&clone, &absent_work, "absent");
    let record = merge_disjoint(&empty_record(&absent_work), &entry).unwrap();
    let held = lock(&remote, &absent.record_ref());
    let locked = outcome(put(&absent, None, &record));
    std::fs::remove_file(&held).unwrap();
    let absent_outcome = json!([locked, outcome(put(&absent, None, &record))]);

    let observed = format!("refs/fiddle/observed/{NAMESPACE}/{}", work.as_str());
    let held = lock(&clone.join(".git"), &observed);
    let locked = read_outcome(observe(&store));
    std::fs::remove_file(&held).unwrap();
    let local = json!([locked, read_outcome(observe(&store))]);

    let hooked_work = work_key("jira:ISP-declined");
    let hooked = open(&clone, path(&remote), NAMESPACE, hooked_work.clone()).unwrap();
    let (entry, _) = entry_for(&clone, &hooked_work, "declined");
    let record = merge_disjoint(&empty_record(&hooked_work), &entry).unwrap();
    let hook = remote.join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    make_executable(&hook);
    let declined = outcome(put(&hooked, None, &record));
    std::fs::remove_file(&hook).unwrap();
    let declined = json!([declined, outcome(put(&hooked, None, &record))]);

    let raced_work = work_key("jira:ISP-created");
    let raced = open(&clone, path(&remote), NAMESPACE, raced_work.clone()).unwrap();
    let (rival, _) = entry_for(&clone, &raced_work, "rival");
    let rival = merge_disjoint(&empty_record(&raced_work), &rival).unwrap();
    let rival = match put(&raced, None, &rival).unwrap() {
        CompareResult::Stored(head) => head.revision().to_string(),
        other => panic!("the rival record was not stored: {other:?}"),
    };
    git(&remote, &["update-ref", "-d", &raced.record_ref()]);
    let (entry, _) = entry_for(&clone, &raced_work, "created");
    let record = merge_disjoint(&empty_record(&raced_work), &entry).unwrap();
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nenv -u GIT_QUARANTINE_PATH -u GIT_OBJECT_DIRECTORY \
             -u GIT_ALTERNATE_OBJECT_DIRECTORIES git update-ref {} {rival}\n",
            raced.record_ref()
        ),
    )
    .unwrap();
    make_executable(&hook);
    let created = outcome(put(&raced, None, &record));
    std::fs::remove_file(&hook).unwrap();
    let created = json!([created, read_outcome(observe(&raced))]);

    json!({
        "remote_lock_on_existing_ref": existing,
        "remote_lock_on_absent_ref": absent_outcome,
        "local_lock_on_observed_ref": local,
        "declined_by_a_hook": declined,
        "created_during_the_push": created,
    })
}

fn exercise_hanging_remote() -> Value {
    let dir = tempfile::tempdir().unwrap();
    let repository = dir.path().join("repository");
    git(dir.path(), &["init", "-q", "-b", "main", path(&repository)]);
    let hang = dir.path().join("hanging-ssh");
    std::fs::write(&hang, format!("#!/bin/sh\nsleep {}\n", HANG.as_secs())).unwrap();
    make_executable(&hang);
    git(&repository, &["config", "core.sshCommand", path(&hang)]);
    let work = work_key("jira:ISP-8");
    let store = open_within(
        &repository,
        "ssh://example.invalid/record.git",
        NAMESPACE,
        work.clone(),
        TIMEOUT,
    )
    .unwrap();
    let (entry, _) = entry_for(&repository, &work, "hanging");
    let record = merge_disjoint(&empty_record(&work), &entry).unwrap();

    let started = Instant::now();
    let read = read_outcome(observe(&store));
    let read_took = started.elapsed();
    let started = Instant::now();
    let stored = outcome(put(&store, None, &record));
    let store_took = started.elapsed();
    let within = |took: Duration| took >= TIMEOUT && took < TIMEOUT + TIMEOUT_SLACK;
    json!({
        "read": read,
        "store": stored,
        "read_ms": read_took.as_millis() as u64,
        "store_ms": store_took.as_millis() as u64,
        "bounded": within(read_took) && within(store_took),
    })
}

fn exercise_worktrees() -> Value {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );
    let main = dir.path().join("main");
    let linked = dir.path().join("linked");
    git(dir.path(), &["init", "-q", "-b", "main", path(&main)]);
    let empty_tree = git_with_input(&main, &["mktree"], b"");
    let base = git(&main, &["commit-tree", &empty_tree, "-m", "base"]);
    git(&main, &["update-ref", "refs/heads/main", &base]);
    git(
        &main,
        &["worktree", "add", "-q", "--detach", path(&linked), "main"],
    );

    let work = work_key("jira:ISP-worktree");
    let (entry, made) = entry_for(&linked, &work, "linked");
    let record = merge_disjoint(&empty_record(&work), &entry).unwrap();
    let linked_outcome = match open(&linked, path(&remote), NAMESPACE, work.clone()) {
        Ok(store) => outcome(put(&store, None, &record)),
        Err(error) => error_name(&error),
    };

    let borrower = dir.path().join("borrower");
    std::fs::create_dir_all(&borrower).unwrap();
    let admin = main.join(".git/worktrees/linked").canonicalize().unwrap();
    std::fs::write(
        borrower.join(".git"),
        format!("gitdir: {}\n", admin.display()),
    )
    .unwrap();
    let borrowed_work = work_key("jira:ISP-borrowed");
    let (borrowed_entry, _) = entry_for(&linked, &borrowed_work, "borrowed");
    let borrowed_record = merge_disjoint(&empty_record(&borrowed_work), &borrowed_entry).unwrap();
    let borrowed = match open(&borrower, path(&remote), NAMESPACE, borrowed_work.clone()) {
        Ok(store) => outcome(put(&store, None, &borrowed_record)),
        Err(error) => error_name(&error),
    };
    let nothing = remote_head(&remote, &borrowed_work).is_none();

    let elsewhere = dir.path().join("elsewhere");
    git(dir.path(), &["init", "-q", "-b", "main", path(&elsewhere)]);
    std::fs::write(
        main.join(".git/objects/info/alternates"),
        format!(
            "{}\n",
            elsewhere
                .join(".git/objects")
                .canonicalize()
                .unwrap()
                .display()
        ),
    )
    .unwrap();
    let with_alternates = match open(&linked, path(&remote), NAMESPACE, work.clone()) {
        Ok(_) => "opened".to_string(),
        Err(error) => error_name(&error),
    };
    std::fs::remove_file(main.join(".git/objects/info/alternates")).unwrap();

    for checkout in [&linked, &main, &borrower] {
        std::fs::remove_dir_all(checkout).unwrap();
    }
    json!({
        "linked_worktree": linked_outcome,
        "retained_after_prune": retained_in_remote(&remote, &work, std::slice::from_ref(&made), 2),
        "gitfile_to_another_worktree": borrowed,
        "nothing_published_by_borrower": nothing,
        "linked_worktree_with_alternates": with_alternates,
    })
}

fn exercise_refusals() -> Value {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );
    let clone = dir.path().join("clone");
    git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
    let mut measured = serde_json::Map::new();

    let work = work_key("jira:ISP-1");
    let foreign = work_key("jira:ISP-2");
    let store = open(&clone, path(&remote), NAMESPACE, work.clone()).unwrap();
    let (entry, made) = entry_for(&clone, &work, "first");
    let (foreign_entry, _) = entry_for(&clone, &foreign, "foreign");
    let foreign_record = merge_disjoint(&empty_record(&foreign), &foreign_entry).unwrap();
    let record = merge_disjoint(&empty_record(&work), &entry).unwrap();
    let guarded_work = work_key("jira:ISP-5");
    let guarded = open(&clone, path(&remote), NAMESPACE, guarded_work.clone()).unwrap();
    let (guarded_entry, _) = entry_for(&clone, &guarded_work, "guarded");
    let guarded_record = merge_disjoint(&empty_record(&guarded_work), &guarded_entry).unwrap();
    measured.insert(
        "foreign_work_store".into(),
        json!([
            outcome(put(&guarded, None, &foreign_record)),
            outcome(put(&guarded, None, &guarded_record)),
        ]),
    );
    let first = match put(&store, None, &record).unwrap() {
        CompareResult::Stored(head) => head.revision().to_string(),
        other => panic!("the first record was not stored: {other:?}"),
    };

    let foreign_store = open(&clone, path(&remote), NAMESPACE, foreign.clone()).unwrap();
    let stored_foreign = match put(&foreign_store, None, &foreign_record).unwrap() {
        CompareResult::Stored(head) => head.revision().to_string(),
        other => panic!("the foreign work stored nothing: {other:?}"),
    };
    let hijacked = work_key("jira:ISP-3");
    git(
        &clone,
        &[
            "push",
            "-q",
            path(&remote),
            &format!(
                "{stored_foreign}:refs/fiddle/records/{NAMESPACE}/{}",
                hijacked.as_str()
            ),
        ],
    );
    let hijacked_store = open(&clone, path(&remote), NAMESPACE, hijacked.clone()).unwrap();
    measured.insert(
        "foreign_record_read".into(),
        json!([
            read_outcome(observe(&hijacked_store)),
            read_outcome(observe(&foreign_store)),
        ]),
    );

    let (second, _) = entry_for(&clone, &work, "second");
    let next = merge_disjoint(&record, &second).unwrap();
    let not_a_record = outcome(put(&store, Some(&made.candidate), &next));
    let unchanged_after_predecessor = remote_head(&remote, &work) == Some(first.clone());
    measured.insert(
        "predecessor_not_a_record".into(),
        json!([not_a_record, outcome(put(&store, Some(&first), &next))]),
    );
    let after_second = remote_head(&remote, &work).unwrap();

    let (third, _) = entry_for(&clone, &work, "third");
    let current = observe(&store).unwrap().unwrap();
    let stale = put(
        &store,
        Some(&first),
        &merge_disjoint(current.record(), &third).unwrap(),
    );
    let names_current = matches!(
        &stale,
        Ok(CompareResult::Conflict { current: Some(current) }) if *current == after_second
    );
    measured.insert(
        "stale_expectation".into(),
        json!([
            outcome(stale),
            outcome(put(
                &store,
                Some(&after_second),
                &merge_disjoint(current.record(), &third).unwrap()
            )),
        ]),
    );
    measured.insert("conflict_names_current".into(), json!(names_current));

    let (sixth, _) = entry_for(&clone, &work, "sixth");
    let current = observe(&store).unwrap().unwrap();
    let with_sixth = merge_disjoint(current.record(), &sixth).unwrap();
    let first_try = put(&store, Some(current.revision()), &with_sixth);
    let second_try = put(&store, Some(current.revision()), &with_sixth);
    let names_own = match (&first_try, &second_try) {
        (Ok(CompareResult::Stored(head)), Ok(CompareResult::Conflict { current })) => {
            current.as_deref() == Some(head.revision())
        }
        _ => false,
    };
    measured.insert(
        "identical_retry".into(),
        json!([outcome(first_try), outcome(second_try)]),
    );
    measured.insert(
        "identical_retry_names_its_own_revision".into(),
        json!(names_own),
    );

    let hook = remote.join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\necho refused by policy >&2\nexit 1\n").unwrap();
    make_executable(&hook);
    let (fourth, _) = entry_for(&clone, &work, "fourth");
    let current = observe(&store).unwrap().unwrap();
    let with_fourth = merge_disjoint(current.record(), &fourth).unwrap();
    let rejected = outcome(put(&store, Some(current.revision()), &with_fourth));
    let unchanged_by_hook = remote_head(&remote, &work) == Some(current.revision().to_string());
    std::fs::remove_file(&hook).unwrap();
    measured.insert(
        "remote_hook_rejection".into(),
        json!([
            rejected,
            outcome(put(&store, Some(current.revision()), &with_fourth)),
        ]),
    );

    let (fifth, _) = entry_for(&clone, &work, "fifth");
    let current = observe(&store).unwrap().unwrap();
    let mut broken = fifth.clone();
    broken.outputs[0].artifacts[1].digest = artifact_digest(ArtifactKind::Json, b"{}");
    let broken_outcome = outcome(put(
        &store,
        Some(current.revision()),
        &merge_disjoint(current.record(), &broken).unwrap(),
    ));
    let unchanged_by_artifact = remote_head(&remote, &work) == Some(current.revision().to_string());
    measured.insert(
        "invalid_artifact".into(),
        json!([
            broken_outcome,
            outcome(put(
                &store,
                Some(current.revision()),
                &merge_disjoint(current.record(), &fifth).unwrap()
            )),
        ]),
    );

    let current = observe(&store).unwrap().unwrap();
    let mut moved = current.record().clone();
    moved.leases[0].epoch += 1;
    let (disjoint, _) = entry_for(&clone, &work, "disjoint");
    measured.insert(
        "entry_conflict".into(),
        json!([
            merge_outcome(merge_disjoint(current.record(), &moved)),
            merge_outcome(merge_disjoint(current.record(), &disjoint)),
        ]),
    );
    let twice = merge_disjoint(current.record(), current.record()).unwrap();
    measured.insert(
        "identical_entry_merged_once".into(),
        json!(twice == *current.record()),
    );

    let (seventh, _) = entry_for(&clone, &work, "seventh");
    let current = observe(&store).unwrap().unwrap();
    let with_seventh = merge_disjoint(current.record(), &seventh).unwrap();
    let objects = clone.join(".git/objects");
    set_mode(&objects, 0o000);
    let unreadable = outcome(put(&store, Some(current.revision()), &with_seventh));
    set_mode(&objects, 0o755);
    measured.insert(
        "predecessor_unreadable".into(),
        json!([
            unreadable,
            outcome(put(&store, Some(current.revision()), &with_seventh)),
        ]),
    );

    measured.insert(
        "invalid_remote".into(),
        json!([
            open_outcome(open(&clone, "--upload-pack=touch", NAMESPACE, work.clone())),
            open_outcome(open(&clone, path(&remote), NAMESPACE, work.clone())),
        ]),
    );
    measured.insert(
        "invalid_namespace".into(),
        json!([
            open_outcome(open(&clone, path(&remote), "fiddle/../meta", work.clone())),
            open_outcome(open(&clone, path(&remote), "fiddle/meta", work.clone())),
        ]),
    );
    measured.insert(
        "remote_unchanged_by_refusals".into(),
        json!(unchanged_after_predecessor && unchanged_by_hook && unchanged_by_artifact),
    );
    Value::Object(measured)
}

fn retained_in_remote(remote: &Path, work: &WorkKey, created: &[Created], chain: usize) -> bool {
    git(remote, &["gc", "-q", "--prune=now"]);
    let Some(head) = remote_head(remote, work) else {
        return false;
    };
    let revisions: Vec<String> = git(remote, &["rev-list", "--first-parent", &head])
        .lines()
        .map(str::to_string)
        .collect();
    let records_decode = revisions
        .iter()
        .all(|revision| record_at(remote, revision).work == *work);
    let rooted = revisions.last().is_some_and(|root| {
        git(remote, &["rev-list", "--parents", "--no-walk", root])
            .split_whitespace()
            .count()
            == 1
    });
    let parents: BTreeSet<String> = git(remote, &["rev-list", "--parents", "--no-walk", &head])
        .split_whitespace()
        .skip(2)
        .map(str::to_string)
        .collect();
    let tree: BTreeSet<String> = git(remote, &["ls-tree", &format!("{head}:artifacts")])
        .lines()
        .filter_map(|line| line.split('\t').nth(1))
        .map(str::to_string)
        .collect();
    let claims: BTreeSet<String> = record_at(remote, &head)
        .claims
        .iter()
        .map(|claim| claim.id.to_string())
        .collect();
    revisions.len() == chain
        && records_decode
        && rooted
        && created.iter().all(|made| {
            parents.contains(&made.candidate)
                && tree.contains(&made.json)
                && claims.contains(&made.claim)
                && git(remote, &["cat-file", "-t", &made.candidate]) == "commit"
                && git(remote, &["cat-file", "-t", &made.json]) == "blob"
        })
}

fn agreed(counts: &[usize]) -> Value {
    match counts.windows(2).all(|pair| pair[0] == pair[1]) {
        true => json!(counts[0]),
        false => json!(counts),
    }
}

fn outcome(result: Result<CompareResult, StoreError>) -> String {
    match result {
        Ok(CompareResult::Stored(_)) => "stored".to_string(),
        Ok(CompareResult::Conflict { .. }) => "conflict".to_string(),
        Err(error) => error_name(&error),
    }
}

fn read_outcome(result: Result<Option<impl Sized>, StoreError>) -> String {
    match result {
        Ok(Some(_)) => "read".to_string(),
        Ok(None) => "absent".to_string(),
        Err(error) => error_name(&error),
    }
}

fn merge_outcome(result: Result<WorkRecord, StoreError>) -> String {
    match result {
        Ok(_) => "merged".to_string(),
        Err(error) => error_name(&error),
    }
}

fn open_outcome(result: Result<RecordAuthority, StoreError>) -> String {
    match result {
        Ok(_) => "opened".to_string(),
        Err(error) => error_name(&error),
    }
}

fn error_name(error: &StoreError) -> String {
    match error {
        StoreError::RepositoryUnavailable { .. } => "repository_unavailable".to_string(),
        StoreError::Redirected { through, .. } => format!("redirected:{through}"),
        StoreError::InvalidNamespace { .. } => "invalid_namespace".to_string(),
        StoreError::InvalidRemote { rule, .. } => format!("invalid_remote:{rule:?}"),
        StoreError::ForeignRecord { .. } => "foreign_record".to_string(),
        StoreError::Predecessor { .. } => "predecessor".to_string(),
        StoreError::Record(_) => "record".to_string(),
        StoreError::Artifact(_) => "artifact".to_string(),
        StoreError::EntryConflict { .. } => "entry_conflict".to_string(),
        StoreError::Rejected { .. } => "rejected".to_string(),
        StoreError::Unavailable { .. } => "unavailable".to_string(),
        StoreError::Shallow => "shallow".to_string(),
    }
}

fn block<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn open(
    repository: &Path,
    remote: &str,
    namespace: &str,
    work: WorkKey,
) -> Result<RecordAuthority, StoreError> {
    open_within(repository, remote, namespace, work, PATIENT)
}

fn open_within(
    repository: &Path,
    remote: &str,
    namespace: &str,
    work: WorkKey,
    timeout: Duration,
) -> Result<RecordAuthority, StoreError> {
    open_with(
        repository,
        remote,
        namespace,
        work,
        Path::new("git"),
        timeout,
    )
}

fn open_using(
    repository: &Path,
    remote: &str,
    namespace: &str,
    work: WorkKey,
    program: &Path,
) -> Result<RecordAuthority, StoreError> {
    open_with(repository, remote, namespace, work, program, PATIENT)
}

fn open_with(
    repository: &Path,
    remote: &str,
    namespace: &str,
    work: WorkKey,
    program: &Path,
    timeout: Duration,
) -> Result<RecordAuthority, StoreError> {
    let git = GitCli::new(
        program.to_path_buf(),
        String::new(),
        "FIDDLE_GITHUB_TOKEN",
        timeout,
    );
    block(RecordAuthority::open(
        repository,
        remote,
        namespace,
        work,
        git,
        &CancellationToken::new(),
    ))
}

fn observe(store: &RecordAuthority) -> Result<Option<RecordHead>, StoreError> {
    block(store.read(&CancellationToken::new()))
}

fn put(
    store: &RecordAuthority,
    expected: Option<&str>,
    record: &WorkRecord,
) -> Result<CompareResult, StoreError> {
    let cancel = CancellationToken::new();
    let scope = RecordScope {
        capability: CapabilityId("record.cas"),
        project: "fiddle",
        invocation_ref: "jira:ISP-42",
        deployment: &Allowed,
        cancel: &cancel,
    };
    match block(store.update(&scope, expected, record)) {
        Ok(result) => Ok(result),
        Err(RecordUpdateError::Store(error)) => Err(error),
        Err(RecordUpdateError::Record(error)) => Err(StoreError::Record(error)),
        Err(other) => panic!("an Allow policy grants every update this test asks for: {other}"),
    }
}

struct Allowed;

impl DeploymentPolicy for Allowed {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        DeploymentRule::Allow
    }
}

fn work_key(invocation: &str) -> WorkKey {
    let invocation = invocation.parse::<InvocationRef>().unwrap();
    WorkKey::derive("fiddle", &invocation).unwrap()
}

fn empty_record(work: &WorkKey) -> WorkRecord {
    WorkRecord::empty(work.clone())
}

fn entry_for(repository: &Path, work: &WorkKey, name: &str) -> (WorkRecord, Created) {
    let empty_tree = git_with_input(repository, &["mktree"], b"");
    let candidate = git(
        repository,
        &[
            "commit-tree",
            &empty_tree,
            "-m",
            &format!("candidate {name}"),
        ],
    );
    let raw = git_bytes(repository, &["cat-file", "commit", &candidate], None);
    let content = json!({"worker": name}).to_string();
    let json_object = git_with_input(
        repository,
        &["hash-object", "-w", "--stdin"],
        content.as_bytes(),
    );

    let request = RequestKey::derive(work, &format!("brief {name}"), &[], &[]).unwrap();
    let generation = GenerationId::of(&request);
    let definition = DefinitionDigest::derive(&DefinitionContract {
        step_kind: "draft".into(),
        input_schema: "brief.v1".into(),
        output_schema: "draft.v1".into(),
        required_facts: vec![],
        minimum_authority: "Automatic".into(),
        acceptance: "the draft answers every point".into(),
    })
    .unwrap();
    let producer = ProducerDigest::derive(&ProducerProfile {
        model: "model".into(),
        reasoning: "medium".into(),
        prompt: "draft".into(),
        tools: vec![],
        guides: vec![],
        context_policy: "bounded".into(),
        feedback: "none".into(),
    })
    .unwrap();
    let claim = Digest::of_fields("test.claim", &[name.as_bytes()]);
    let record = WorkRecord {
        schema: RECORD_SCHEMA.to_string(),
        work: work.clone(),
        generations: vec![GenerationEntry {
            id: generation,
            request,
        }],
        outputs: vec![OutputBinding {
            key: NodeKey {
                generation,
                node: NodeId::parse("draft").unwrap(),
                definition,
                input: Digest::of_fields("test.input", &[name.as_bytes()]),
            },
            producer,
            facts: vec![],
            artifacts: vec![
                ArtifactRef {
                    object: ObjectId::parse(&candidate).unwrap(),
                    digest: artifact_digest(ArtifactKind::Candidate, &raw),
                    kind: ArtifactKind::Candidate,
                },
                ArtifactRef {
                    object: ObjectId::parse(&json_object).unwrap(),
                    digest: artifact_digest(ArtifactKind::Json, content.as_bytes()),
                    kind: ArtifactKind::Json,
                },
            ],
            evidence: vec![],
        }],
        leases: vec![LeaseEntry {
            generation,
            owner: name.to_string(),
            epoch: 1,
            expires_at_ms: 60_000,
        }],
        reservations: vec![],
        claims: vec![ClaimEntry {
            id: claim,
            operation: "tracker.issue_commented".into(),
            resource: format!("issue-{name}"),
            payload: Digest::of_fields("test.payload", &[name.as_bytes()]),
            approval: None,
            epoch: 1,
            phase: ClaimPhase::Prepared,
            receipt: None,
            bar: None,
        }],
        accounts: vec![],
        slots: vec![],
    };
    (
        record,
        Created {
            candidate,
            json: json_object,
            claim: claim.to_string(),
        },
    )
}

fn record_at(repository: &Path, revision: &str) -> WorkRecord {
    let bytes = git_bytes(
        repository,
        &["cat-file", "blob", &format!("{revision}:record.json")],
        None,
    );
    WorkRecord::decode(&bytes).unwrap()
}

fn remote_head(remote: &Path, work: &WorkKey) -> Option<String> {
    let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work.as_str());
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
    set_mode(file, 0o755);
}

fn set_mode(file: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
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

const RACED_ROUNDS: usize = 200;

#[test]
fn two_record_writes_at_once_in_one_repository_never_lose_an_object() {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );
    let checkout = dir.path().join("checkout");
    git(dir.path(), &["init", "-q", "-b", "main", path(&checkout)]);
    let mut outcomes: BTreeMap<String, usize> = BTreeMap::new();
    let mut unavailable = Vec::new();
    for round in 0..RACED_ROUNDS {
        let work = work_key(&format!("jira:ISP-{}", 1000 + round));
        let (entry, _) = entry_for(&checkout, &work, &format!("raced-{round}"));
        let record = merge_disjoint(&empty_record(&work), &entry).unwrap();
        let store = open(&checkout, path(&remote), NAMESPACE, work).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let results: Vec<String> = std::thread::scope(|scope| {
            let writers: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        match put(&store, None, &record) {
                            Ok(stored) => outcome(Ok(stored)),
                            Err(error) => format!("error: {error}"),
                        }
                    })
                })
                .collect();
            writers
                .into_iter()
                .map(|writer| writer.join().unwrap())
                .collect()
        });
        for result in results {
            if result.contains("is unavailable") {
                unavailable.push(format!("round {round}: {result}"));
            }
            *outcomes.entry(result).or_default() += 1;
        }
    }
    println!(
        "{RACED_ROUNDS} rounds, {} writes: {outcomes:?}",
        RACED_ROUNDS * 2
    );
    assert_eq!(
        outcomes.values().sum::<usize>(),
        RACED_ROUNDS * 2,
        "{outcomes:?}"
    );
    assert!(unavailable.is_empty(), "{unavailable:#?}");
}

fn objects_writable(objects: &Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if writable { 0o755 } else { 0o555 };
    let mut directories = vec![objects.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                directories.push(entry.path());
            }
        }
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[test]
fn a_failed_write_in_a_linked_worktree_names_no_path_of_the_main_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );
    let main = dir.path().join("main-checkout-mark-7c2e");
    let linked = dir.path().join("linked");
    git(dir.path(), &["init", "-q", "-b", "main", path(&main)]);
    let empty_tree = git_with_input(&main, &["mktree"], b"");
    let base = git(&main, &["commit-tree", &empty_tree, "-m", "base"]);
    git(&main, &["update-ref", "refs/heads/main", &base]);
    git(
        &main,
        &["worktree", "add", "-q", "--detach", path(&linked), "main"],
    );
    let work = work_key("jira:ISP-linked-write");
    let store = open(&linked, path(&remote), NAMESPACE, work.clone()).unwrap();
    let objects = main.join(".git/objects");
    objects_writable(&objects, false);
    let refused = put(&store, None, &empty_record(&work));
    objects_writable(&objects, true);
    let spelled = match &refused {
        Ok(stored) => format!("stored: {stored:?}"),
        Err(error) => error.to_string(),
    };
    assert_eq!(
        json!({
            "unavailable": matches!(refused, Err(StoreError::Unavailable { .. })),
            "keeps_git_message": spelled.contains("insufficient permission"),
            "names_the_objects_directory": spelled.contains("<local path>/objects"),
            "names_the_main_checkout": spelled.contains("main-checkout-mark-7c2e"),
        }),
        json!({
            "unavailable": true,
            "keeps_git_message": true,
            "names_the_objects_directory": true,
            "names_the_main_checkout": false,
        }),
        "{spelled}"
    );
}
