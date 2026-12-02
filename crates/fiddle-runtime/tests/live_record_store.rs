use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

const NAMESPACE: &str = "fiddle/live";
const PATIENT: Duration = Duration::from_secs(120);
const HEADER_KEY: &str = "http.https://github.com/.extraHeader";
const PUSH_ROUNDS: usize = 5;

#[test]
#[ignore = "pushes to a real GitHub repository; run through scripts/live-record-store.sh"]
fn a_record_round_trips_races_and_conflicts_on_github() {
    let repository = required("FIDDLE_LIVE_RECORD_REPOSITORY");
    let remote = required("FIDDLE_LIVE_RECORD_REMOTE");
    let token = required("FIDDLE_GITHUB_TOKEN");
    let run = required("FIDDLE_LIVE_RECORD_RUN");
    let secret = Secret::of(&token);
    let repository = PathBuf::from(repository);
    let git = GitCli::new(
        PathBuf::from("git"),
        token.clone(),
        "FIDDLE_GITHUB_TOKEN",
        PATIENT,
    );
    let work = work_key(&format!("jira:LIVE-{run}"));
    let store = open_with(&repository, &remote, work.clone(), git);
    let mut summary = json!({"record_ref": store.record_ref()});
    let created = put(&store, None, &empty_record(&work));
    note(&mut summary, "created", &outcome(&created, &secret));
    if let Ok(CompareResult::Stored(head)) = &created {
        let updated = put(
            &store,
            Some(head.revision()),
            &next_record(&repository, &work, head.record(), "update"),
        );
        note(&mut summary, "updated", &outcome(&updated, &secret));
        let conflict = put(
            &store,
            Some(head.revision()),
            &next_record(&repository, &work, head.record(), "stale"),
        );
        note(&mut summary, "stale_conflict", &outcome(&conflict, &secret));
        if let Ok(CompareResult::Stored(after)) = &updated {
            let (race, race_reasons) = race_two(&store, &repository, &work, after, &secret);
            summary["race"] = json!(race);
            summary["race_reasons"] = json!(race_reasons);
        }
    }
    summary["push_races"] = json!(push_races(
        &repository,
        &remote,
        &format!("{run}-push"),
        &secret
    ));
    let text = summary.to_string();
    assert!(!secret.leaks(&text), "the summary holds the token");
    println!("LIVE RECORD STORE: {text}");
    assert_eq!(summary["created"], "stored", "{text}");
    assert_eq!(summary["updated"], "stored", "{text}");
    assert_eq!(summary["stale_conflict"], "conflict", "{text}");
    assert!(
        summary["race"] == json!(["conflict", "stored"])
            || summary["race"] == json!(["unavailable", "unavailable"]),
        "a race stores one and conflicts one, or both lose the lock and stay retryable: {text}"
    );
}

struct Secret {
    token: String,
    encoded: String,
}

impl Secret {
    fn of(token: &str) -> Secret {
        use base64::Engine;
        Secret {
            token: token.to_string(),
            encoded: base64::engine::general_purpose::STANDARD
                .encode(format!("x-access-token:{token}")),
        }
    }

    fn header(&self) -> String {
        format!("Authorization: Basic {}", self.encoded)
    }

    fn redact(&self, text: &str) -> String {
        text.replace(&self.encoded, "[redacted]")
            .replace(&self.token, "[redacted]")
    }

    fn leaks(&self, text: &str) -> bool {
        text.contains(&self.token) || text.contains(&self.encoded)
    }
}

fn required(name: &str) -> String {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => value,
        _ => {
            panic!("the live record lane needs {name}; run it through scripts/live-record-store.sh")
        }
    }
}

fn race_two(
    store: &RecordAuthority,
    repository: &Path,
    work: &WorkKey,
    after: &RecordHead,
    secret: &Secret,
) -> (Vec<String>, Vec<String>) {
    let records = [
        next_record(repository, work, after.record(), "racer-one"),
        next_record(repository, work, after.record(), "racer-two"),
    ];
    let barrier = std::sync::Barrier::new(2);
    let mut results: Vec<(String, Option<String>)> = std::thread::scope(|scope| {
        let racers: Vec<_> = records
            .iter()
            .map(|record| {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    outcome(&put(store, Some(after.revision()), record), secret)
                })
            })
            .collect();
        racers
            .into_iter()
            .map(|racer| racer.join().unwrap())
            .collect()
    });
    results.sort();
    let reasons = results
        .iter()
        .filter_map(|(_, reason)| reason.clone())
        .collect();
    (results.into_iter().map(|(name, _)| name).collect(), reasons)
}

fn push_races(repository: &Path, remote: &str, label: &str, secret: &Secret) -> Vec<Value> {
    let reference = format!("refs/fiddle/records/{NAMESPACE}/{label}");
    let empty_tree = raw_git(repository, &["mktree"], secret).0;
    let base = raw_git(
        repository,
        &["commit-tree", &empty_tree, "-m", &format!("{label} base")],
        secret,
    )
    .0;
    let created = raw_git(
        repository,
        &[
            "push",
            "--porcelain",
            remote,
            &format!("{base}:{reference}"),
        ],
        secret,
    );
    let mut rounds = vec![
        json!({"round": "base", "status": created.2, "lines": porcelain(&created.0, &reference), "stderr": lines_of(&created.1)}),
    ];
    let mut expected = base;
    for round in 0..PUSH_ROUNDS {
        let commits: Vec<String> = ["one", "two"]
            .iter()
            .map(|racer| {
                raw_git(
                    repository,
                    &[
                        "commit-tree",
                        &empty_tree,
                        "-p",
                        &expected,
                        "-m",
                        &format!("{label} round {round} {racer}"),
                    ],
                    secret,
                )
                .0
            })
            .collect();
        let barrier = std::sync::Barrier::new(2);
        let pushed: Vec<(String, String, Option<i32>)> = std::thread::scope(|scope| {
            let racers: Vec<_> = commits
                .iter()
                .map(|commit| {
                    let barrier = &barrier;
                    let expected = &expected;
                    let reference = &reference;
                    scope.spawn(move || {
                        let lease = format!("--force-with-lease={reference}:{expected}");
                        let refspec = format!("{commit}:{reference}");
                        barrier.wait();
                        raw_git(
                            repository,
                            &["push", "--porcelain", &lease, remote, &refspec],
                            secret,
                        )
                    })
                })
                .collect();
            racers
                .into_iter()
                .map(|racer| racer.join().unwrap())
                .collect()
        });
        rounds.push(json!({
            "round": round,
            "pushes": pushed
                .iter()
                .map(|(stdout, stderr, status)| json!({
                    "status": status,
                    "lines": porcelain(stdout, &reference),
                    "stderr": lines_of(stderr),
                }))
                .collect::<Vec<_>>(),
        }));
        let listed = raw_git(
            repository,
            &["ls-remote", "--exit-code", remote, &reference],
            secret,
        )
        .0;
        match listed.split_whitespace().next() {
            Some(head) => expected = head.to_string(),
            None => break,
        }
    }
    rounds
}

fn porcelain(stdout: &str, reference: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|line| line.contains(reference))
        .map(str::to_string)
        .collect()
}

fn lines_of(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .collect()
}

fn raw_git(repository: &Path, args: &[&str], secret: &Secret) -> (String, String, Option<i32>) {
    let mut child = Command::new("git")
        .current_dir(repository)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", HEADER_KEY)
        .env("GIT_CONFIG_VALUE_0", "")
        .env("GIT_CONFIG_KEY_1", HEADER_KEY)
        .env("GIT_CONFIG_VALUE_1", secret.header())
        .env("GIT_AUTHOR_NAME", "fiddle live")
        .env("GIT_AUTHOR_EMAIL", "live@example.invalid")
        .env("GIT_COMMITTER_NAME", "fiddle live")
        .env("GIT_COMMITTER_EMAIL", "live@example.invalid")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + PATIENT;
    loop {
        if child.try_wait().unwrap().is_some() {
            let output = child.wait_with_output().unwrap();
            return (
                secret.redact(String::from_utf8_lossy(&output.stdout).trim()),
                secret.redact(String::from_utf8_lossy(&output.stderr).trim()),
                output.status.code(),
            );
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            return (
                String::new(),
                format!(
                    "git {} timed out after {}s and was killed",
                    args[0],
                    PATIENT.as_secs()
                ),
                None,
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn note(summary: &mut Value, step: &str, (name, reason): &(String, Option<String>)) {
    summary[step] = json!(name);
    if let Some(reason) = reason {
        summary[format!("{step}_reason")] = json!(reason);
    }
}

fn outcome(
    result: &Result<CompareResult, StoreError>,
    secret: &Secret,
) -> (String, Option<String>) {
    match result {
        Ok(CompareResult::Stored(_)) => ("stored".to_string(), None),
        Ok(CompareResult::Conflict { .. }) => ("conflict".to_string(), None),
        Err(error) => (error_name(error), Some(secret.redact(&error.to_string()))),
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

fn open_with(repository: &Path, remote: &str, work: WorkKey, git: GitCli) -> RecordAuthority {
    match block(RecordAuthority::open(
        repository,
        remote,
        NAMESPACE,
        work,
        git,
        &CancellationToken::new(),
    )) {
        Ok(store) => store,
        Err(error) => panic!("the record store did not open: {}", error_name(&error)),
    }
}

fn put(
    store: &RecordAuthority,
    expected: Option<&str>,
    record: &WorkRecord,
) -> Result<CompareResult, StoreError> {
    let cancel = CancellationToken::new();
    let scope = RecordScope {
        capability: CapabilityId("record.live"),
        project: "fiddle",
        invocation_ref: "jira:LIVE-1",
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

fn next_record(repository: &Path, work: &WorkKey, previous: &WorkRecord, name: &str) -> WorkRecord {
    merge_disjoint(previous, &entry_for(repository, work, name)).unwrap()
}

fn local_git(repository: &Path, args: &[&str], input: &[u8]) -> String {
    String::from_utf8(local_git_bytes(repository, args, input))
        .unwrap()
        .trim()
        .to_string()
}

fn local_git_bytes(repository: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new("git")
        .current_dir(repository)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fiddle live")
        .env("GIT_AUTHOR_EMAIL", "live@example.invalid")
        .env("GIT_COMMITTER_NAME", "fiddle live")
        .env("GIT_COMMITTER_EMAIL", "live@example.invalid")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn entry_for(repository: &Path, work: &WorkKey, name: &str) -> WorkRecord {
    let empty_tree = local_git(repository, &["mktree"], b"");
    let candidate = local_git(
        repository,
        &[
            "commit-tree",
            &empty_tree,
            "-m",
            &format!("candidate {name}"),
        ],
        b"",
    );
    let raw = local_git_bytes(repository, &["cat-file", "commit", &candidate], b"");
    let content = json!({"worker": name}).to_string();
    let json_object = local_git(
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
    WorkRecord {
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
    }
}
