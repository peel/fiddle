use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use fiddle_runtime::core::{
    BudgetLimits, DefinitionContract, DefinitionDigest, Digest, FactBinding, GenerationId,
    InvocationRef, NodeId, NodeKey, ProducerDigest, ProducerProfile, RequestKey, Spent, WorkKey,
};
use fiddle_runtime::factory::artifact::{
    artifact_digest, ArtifactError, ArtifactKind, ArtifactRef, ObjectId, ObjectReader,
    RepositoryUnavailable, ResolvedArtifact, MAX_JSON_BYTES,
};
use fiddle_runtime::factory::budget::Reservation;
use fiddle_runtime::factory::claim::ClaimPhase;
use fiddle_runtime::factory::record::{
    AccountEntry, ClaimEntry, GenerationEntry, LeaseEntry, OutputBinding, Purpose, RecordError,
    ReservationEntry, WorkRecord, MAX_RECORD_BYTES, RECORD_SCHEMA,
};
use serde_json::{json, Value};

const JSON_OUTPUT: &str = r#"{"verdict":"accepted","points":["one","two"]}"#;
const EVIDENCE: &[u8] = b"cargo test: 12 passed, 0 failed\n";

#[test]
fn define_versioned_record_and_immutable_artifact_validation() {
    let measured = exercise(
        json!({"valid":["candidate-commit","json-blob","evidence-blob"],"invalid":["wrong-type","wrong-digest","oversize","missing","schema-v99"]}),
    );
    assert_eq!(measured["valid_resolved"], json!(true), "{measured}");
    assert_eq!(measured["all_invalid_refused"], json!(true), "{measured}");
    assert_eq!(measured["local_paths_accepted"], json!(false), "{measured}");
    assert_eq!(
        measured["refusals"],
        json!({
            "wrong-type": "wrong_type",
            "wrong-digest": "digest_mismatch",
            "oversize": "oversize",
            "missing": "missing",
            "schema-v99": "unsupported_schema",
        })
    );
    assert_eq!(
        measured["corrected_twins"],
        json!({
            "wrong-type": "accepted",
            "wrong-digest": "accepted",
            "oversize": "accepted",
            "missing": "accepted",
            "schema-v99": "accepted",
        })
    );
    assert_eq!(measured["object_id_control_accepted"], json!(true));
}

#[test]
fn refuse_malformed_unbounded_duplicated_and_unreadable_records_and_artifacts() {
    let measured = exercise_bounds();
    assert_eq!(
        measured,
        json!({
            "malformed_json": "malformed_json",
            "malformed_json_twin": "accepted",
            "record_over_limit": "record_too_large",
            "record_at_limit": "accepted",
            "duplicate_output_decoded": "duplicate_entry",
            "duplicate_output_encoded": "duplicate_entry",
            "duplicate_claim_decoded": "duplicate_entry",
            "duplicate_generations_decoded": "duplicate_entry",
            "duplicate_leases_decoded": "duplicate_entry",
            "duplicate_reservations_decoded": "duplicate_entry",
            "duplicate_accounts_decoded": "duplicate_entry",
            "encoded_over_limit": "record_too_large",
            "encoded_v99": "unsupported_schema",
            "distinct_claims_decoded": "accepted",
            "output_without_artifacts": "no_artifacts",
            "output_with_artifacts": "accepted",
            "not_a_repository": "unreadable",
            "relative_non_repository": "unreadable",
            "relative_named_repository": "accepted",
            "absent_repository": "repository_unavailable",
            "partial_clone_without_blob": "missing",
            "partial_clone_plain_git_fetches": "accepted",
            "partial_clone_after_fetch": "accepted",
            "unknown_record_field": "malformed_record",
            "generation_id_not_of_request": "generation_mismatch",
            "generation_id_of_request": "accepted",
        })
    );
}

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
    scratch: PathBuf,
    commit: String,
    json: String,
    evidence: String,
}

fn exercise(input: Value) -> Value {
    let repo = repository();
    let reader = ObjectReader::new(&repo.root).unwrap();
    let record = record_with(&repo, artifacts_named(&repo, &input["valid"]));
    let stored = write_blob(&repo, "record.json", &record.encode().unwrap());
    let decoded = WorkRecord::decode(&read_blob(&repo, &stored)).unwrap();

    let valid_resolved = decoded == record
        && decoded.outputs.len() == 1
        && reader
            .accept(&decoded.outputs[0])
            .map(|resolved| resolved_matches(&repo, &input["valid"], &resolved))
            .unwrap_or(false);

    let mut refusals = BTreeMap::new();
    let mut twins = BTreeMap::new();
    for case in input["invalid"].as_array().unwrap() {
        let case = case.as_str().unwrap();
        let (broken, corrected) = invalid_case(&repo, &reader, &record, case);
        refusals.insert(case.to_string(), broken);
        twins.insert(case.to_string(), corrected);
    }
    let all_invalid_refused = !refusals.is_empty()
        && refusals
            .values()
            .all(|outcome| outcome != "accepted" && outcome != "unreadable")
        && twins.values().all(|outcome| outcome == "accepted");

    let (local_paths_accepted, object_id_control_accepted) = local_references(&repo, &reader);

    json!({
        "valid_resolved": valid_resolved,
        "all_invalid_refused": all_invalid_refused,
        "local_paths_accepted": local_paths_accepted,
        "refusals": refusals,
        "corrected_twins": twins,
        "object_id_control_accepted": object_id_control_accepted,
    })
}

fn exercise_bounds() -> Value {
    let repo = repository();
    let reader = ObjectReader::new(&repo.root).unwrap();
    let mut measured = BTreeMap::<String, String>::new();

    let malformed = b"{\"verdict\":\"accepted\"".to_vec();
    let mut well_formed = malformed.clone();
    well_formed.push(b'}');
    for (name, bytes) in [
        ("malformed_json", malformed),
        ("malformed_json_twin", well_formed),
    ] {
        let object = write_blob(&repo, name, &bytes);
        let reference = reference(ArtifactKind::Json, &object, &bytes);
        measured.insert(name.into(), artifact_outcome(reader.resolve(&reference)));
    }

    let record = record_with(&repo, artifacts_named(&repo, &json!(["json-blob"])));
    let encoded = record.encode().unwrap();
    for (name, length) in [
        ("record_over_limit", MAX_RECORD_BYTES + 1),
        ("record_at_limit", MAX_RECORD_BYTES),
    ] {
        let mut padded = encoded.clone();
        padded.resize(length, b' ');
        let object = write_blob(&repo, name, &padded);
        let outcome = record_outcome(WorkRecord::decode(&read_blob(&repo, &object)));
        measured.insert(name.into(), outcome);
    }

    let mut duplicated = record.clone();
    duplicated.outputs.push(duplicated.outputs[0].clone());
    let mut wire = serde_json::to_value(&record).unwrap();
    wire["outputs"] = serde_json::to_value(&duplicated.outputs).unwrap();
    measured.insert(
        "duplicate_output_decoded".into(),
        record_outcome(WorkRecord::decode(&serde_json::to_vec(&wire).unwrap())),
    );
    measured.insert(
        "duplicate_output_encoded".into(),
        record_outcome(duplicated.encode()),
    );

    for collection in ["generations", "leases", "reservations", "accounts"] {
        let mut wire = serde_json::to_value(&record).unwrap();
        let entry = wire[collection][0].clone();
        wire[collection] = json!([entry, entry]);
        measured.insert(
            format!("duplicate_{collection}_decoded"),
            record_outcome(WorkRecord::decode(&serde_json::to_vec(&wire).unwrap())),
        );
    }

    let mut oversized = record.clone();
    oversized.outputs[0].evidence = vec!["e".repeat(MAX_RECORD_BYTES)];
    measured.insert(
        "encoded_over_limit".into(),
        record_outcome(oversized.encode()),
    );
    let mut future = record.clone();
    future.schema = "fiddle.record.v99".into();
    measured.insert("encoded_v99".into(), record_outcome(future.encode()));

    let mut claims = serde_json::to_value(&record).unwrap();
    let mut second = record.claims[0].clone();
    second.operation = "tracker.comment_posted".into();
    claims["claims"] = json!([record.claims[0], second]);
    measured.insert(
        "duplicate_claim_decoded".into(),
        record_outcome(WorkRecord::decode(&serde_json::to_vec(&claims).unwrap())),
    );
    second.id = Digest::of_fields("test.claim", &[b"second"]);
    claims["claims"] = json!([record.claims[0], second]);
    measured.insert(
        "distinct_claims_decoded".into(),
        record_outcome(WorkRecord::decode(&serde_json::to_vec(&claims).unwrap())),
    );

    let mut bare = record.outputs[0].clone();
    bare.artifacts.clear();
    measured.insert(
        "output_without_artifacts".into(),
        artifact_outcome(reader.accept(&bare).map(|_| ())),
    );
    measured.insert(
        "output_with_artifacts".into(),
        artifact_outcome(reader.accept(&record.outputs[0]).map(|_| ())),
    );

    let nested = repo.root.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    let elsewhere = ObjectReader::new(&nested).unwrap();
    let reference = reference(ArtifactKind::Json, &repo.json, JSON_OUTPUT.as_bytes());
    measured.insert(
        "not_a_repository".into(),
        artifact_outcome(elsewhere.resolve(&reference)),
    );

    let sub = nested.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    for (name, target) in [
        ("relative_non_repository", &sub),
        ("relative_named_repository", &repo.root),
    ] {
        let relative = relative_to_working_directory(target);
        assert!(relative.is_relative());
        let reader = ObjectReader::new(&relative).unwrap();
        measured.insert(name.into(), artifact_outcome(reader.resolve(&reference)));
    }

    let absent = match ObjectReader::new(&repo.scratch.join("absent")) {
        Ok(_) => "accepted",
        Err(RepositoryUnavailable { .. }) => "repository_unavailable",
    };
    measured.insert("absent_repository".into(), absent.into());

    let (lazy, fetched, after) = partial_clone_outcomes(&repo);
    measured.insert("partial_clone_without_blob".into(), lazy);
    measured.insert("partial_clone_plain_git_fetches".into(), fetched);
    measured.insert("partial_clone_after_fetch".into(), after);

    let request = record.generations[0].request;
    for (name, id) in [
        (
            "generation_id_not_of_request",
            GenerationId(Digest::of_fields("test.generation", &[b"other"])),
        ),
        ("generation_id_of_request", GenerationId::of(&request)),
    ] {
        let mut wire = serde_json::to_value(&record).unwrap();
        wire["generations"][0]["id"] = serde_json::to_value(id).unwrap();
        measured.insert(
            name.into(),
            record_outcome(WorkRecord::decode(&serde_json::to_vec(&wire).unwrap())),
        );
    }

    let mut unknown = serde_json::to_value(&record).unwrap();
    unknown["generations"][0]["extra"] = json!("field");
    measured.insert(
        "unknown_record_field".into(),
        record_outcome(WorkRecord::decode(&serde_json::to_vec(&unknown).unwrap())),
    );

    json!(measured)
}

fn invalid_case(
    repo: &Repo,
    reader: &ObjectReader,
    record: &WorkRecord,
    case: &str,
) -> (String, String) {
    match case {
        "wrong-type" => {
            let raw = git_stdout(&repo.root, &["cat-file", "commit", &repo.commit]);
            let broken = reference(ArtifactKind::Json, &repo.commit, &raw);
            let corrected = reference(ArtifactKind::Candidate, &repo.commit, &raw);
            (
                artifact_outcome(reader.resolve(&broken)),
                artifact_outcome(reader.resolve(&corrected)),
            )
        }
        "wrong-digest" => {
            let broken = reference(
                ArtifactKind::Json,
                &repo.json,
                b"{\"verdict\":\"rejected\"}",
            );
            let corrected = reference(ArtifactKind::Json, &repo.json, JSON_OUTPUT.as_bytes());
            (
                artifact_outcome(reader.resolve(&broken)),
                artifact_outcome(reader.resolve(&corrected)),
            )
        }
        "oversize" => {
            let over = json_string_of_length(MAX_JSON_BYTES + 1);
            let at = json_string_of_length(MAX_JSON_BYTES);
            let over_object = write_blob(repo, "over.json", &over);
            let at_object = write_blob(repo, "at.json", &at);
            (
                artifact_outcome(reader.resolve(&reference(
                    ArtifactKind::Json,
                    &over_object,
                    &over,
                ))),
                artifact_outcome(reader.resolve(&reference(ArtifactKind::Json, &at_object, &at))),
            )
        }
        "missing" => {
            let content = b"{\"verdict\":\"never stored\"}";
            let path = repo.scratch.join("absent.json");
            std::fs::write(&path, content).unwrap();
            let absent = git_text(&repo.root, &["hash-object", path.to_str().unwrap()]);
            let broken = reference(ArtifactKind::Json, &absent, content);
            let outcome = artifact_outcome(reader.resolve(&broken));
            let stored = write_blob(repo, "absent.json", content);
            assert_eq!(stored, absent);
            (outcome, artifact_outcome(reader.resolve(&broken)))
        }
        "schema-v99" => {
            let mut wire = serde_json::to_value(record).unwrap();
            assert_eq!(wire["schema"], json!(RECORD_SCHEMA));
            wire["schema"] = json!("fiddle.record.v99");
            let broken = write_blob(repo, "v99.json", &serde_json::to_vec(&wire).unwrap());
            wire["schema"] = json!(RECORD_SCHEMA);
            let corrected = write_blob(repo, "v1.json", &serde_json::to_vec(&wire).unwrap());
            (
                record_outcome(WorkRecord::decode(&read_blob(repo, &broken))),
                record_outcome(WorkRecord::decode(&read_blob(repo, &corrected))),
            )
        }
        other => panic!("no invalid case is named {other}"),
    }
}

fn local_references(repo: &Repo, reader: &ObjectReader) -> (bool, bool) {
    let path = repo.scratch.join("output.json");
    std::fs::write(&path, JSON_OUTPUT).unwrap();
    std::fs::write(repo.root.join("output.json"), JSON_OUTPUT).unwrap();
    let digest = artifact_digest(ArtifactKind::Json, JSON_OUTPUT.as_bytes());
    let accepted = |object: &str| {
        let wire = json!({"object": object, "digest": digest, "kind": "json"});
        serde_json::from_value::<ArtifactRef>(wire)
            .map(|reference| reader.resolve(&reference).is_ok())
            .unwrap_or(false)
    };
    let local = [
        path.to_str().unwrap().to_string(),
        "output.json".to_string(),
        "./output.json".to_string(),
        "main".to_string(),
        "refs/heads/main".to_string(),
        "HEAD".to_string(),
        format!("{}:data.json", repo.commit),
        "HEAD:data.json".to_string(),
        repo.json.to_uppercase(),
        format!("{} ", repo.json),
        repo.json[..12].to_string(),
    ];
    let any_local = local.iter().any(|object| accepted(object))
        || local.iter().any(|object| ObjectId::parse(object).is_ok());
    (any_local, accepted(&repo.json))
}

fn resolved_matches(repo: &Repo, names: &Value, resolved: &[ResolvedArtifact]) -> bool {
    let expected: Vec<&str> = names
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    expected.len() == resolved.len()
        && expected
            .iter()
            .zip(resolved)
            .all(|(name, resolved)| match (*name, resolved) {
                ("candidate-commit", ResolvedArtifact::Candidate { commit }) => {
                    commit.as_str() == repo.commit
                }
                ("json-blob", ResolvedArtifact::Json(value)) => {
                    *value == serde_json::from_str::<Value>(JSON_OUTPUT).unwrap()
                }
                ("evidence-blob", ResolvedArtifact::Evidence(bytes)) => bytes == EVIDENCE,
                _ => false,
            })
}

fn artifacts_named(repo: &Repo, names: &Value) -> Vec<ArtifactRef> {
    names
        .as_array()
        .unwrap()
        .iter()
        .map(|name| match name.as_str().unwrap() {
            "candidate-commit" => {
                let raw = git_stdout(&repo.root, &["cat-file", "commit", &repo.commit]);
                reference(ArtifactKind::Candidate, &repo.commit, &raw)
            }
            "json-blob" => reference(ArtifactKind::Json, &repo.json, JSON_OUTPUT.as_bytes()),
            "evidence-blob" => reference(ArtifactKind::Evidence, &repo.evidence, EVIDENCE),
            other => panic!("no valid artifact is named {other}"),
        })
        .collect()
}

fn record_with(repo: &Repo, artifacts: Vec<ArtifactRef>) -> WorkRecord {
    let invocation = "jira:ISP-42".parse::<InvocationRef>().unwrap();
    let work = WorkKey::derive("fiddle", &invocation).unwrap();
    let request = RequestKey::derive(&work, "answer the brief", &[], &[]).unwrap();
    let generation = GenerationId::of(&request);
    let definition = DefinitionDigest::derive(&DefinitionContract {
        step_kind: "draft".into(),
        input_schema: "brief.v1".into(),
        output_schema: "draft.v1".into(),
        required_facts: vec!["tracker.issue".into()],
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
    let fact = FactBinding::observe("tracker.issue", &repo.commit, b"issue body").unwrap();
    WorkRecord {
        schema: RECORD_SCHEMA.to_string(),
        work,
        generations: vec![GenerationEntry {
            id: generation,
            request,
        }],
        outputs: vec![OutputBinding {
            key: NodeKey {
                generation,
                node: NodeId::parse("draft").unwrap(),
                definition,
                input: Digest::of_fields("test.input", &[b"brief"]),
            },
            producer,
            facts: vec![fact],
            artifacts,
            evidence: vec!["cargo-test".into()],
        }],
        leases: vec![LeaseEntry {
            generation,
            owner: "attempt-1".into(),
            epoch: 1,
            expires_at_ms: 1_000,
        }],
        reservations: vec![ReservationEntry {
            id: Digest::of_fields("test.reservation", &[b"first"]),
            generation,
            epoch: 1,
            purpose: Purpose::Implementation,
            allowance: Reservation {
                calls: 4,
                processed_tokens: 1_000,
                cost: None,
            },
            settlement: None,
        }],
        claims: vec![ClaimEntry {
            id: Digest::of_fields("test.claim", &[b"first"]),
            operation: "tracker.issue_commented".into(),
            resource: "issue-42".into(),
            payload: Digest::of_fields("test.payload", &[b"comment"]),
            approval: None,
            epoch: 1,
            phase: ClaimPhase::Prepared,
            receipt: None,
            bar: None,
        }],
        accounts: vec![AccountEntry {
            generation,
            limits: BudgetLimits {
                max_calls: 10,
                max_processed_tokens: 10_000,
                max_cost_micros: None,
                expires_at_unix_ms: 1_000_000,
            },
            verification: Spent {
                calls: 2,
                processed_tokens: 2_000,
                cost_micros: 0,
            },
            amendments: vec![],
        }],
        slots: vec![],
    }
}

fn reference(kind: ArtifactKind, object: &str, content: &[u8]) -> ArtifactRef {
    ArtifactRef {
        object: ObjectId::parse(object).unwrap(),
        digest: artifact_digest(kind, content),
        kind,
    }
}

fn json_string_of_length(length: usize) -> Vec<u8> {
    let mut bytes = vec![b'"'];
    bytes.resize(length - 1, b'a');
    bytes.push(b'"');
    bytes
}

fn artifact_outcome<T>(result: Result<T, ArtifactError>) -> String {
    match result {
        Ok(_) => "accepted",
        Err(ArtifactError::Missing { .. }) => "missing",
        Err(ArtifactError::WrongType { .. }) => "wrong_type",
        Err(ArtifactError::Oversize { .. }) => "oversize",
        Err(ArtifactError::DigestMismatch { .. }) => "digest_mismatch",
        Err(ArtifactError::MalformedJson { .. }) => "malformed_json",
        Err(ArtifactError::NoArtifacts) => "no_artifacts",
        Err(ArtifactError::Unreadable { .. }) => "unreadable",
    }
    .to_string()
}

fn record_outcome<T>(result: Result<T, RecordError>) -> String {
    match result {
        Ok(_) => "accepted",
        Err(RecordError::TooLarge { .. }) => "record_too_large",
        Err(RecordError::UnsupportedSchema(_)) => "unsupported_schema",
        Err(RecordError::Malformed(_)) => "malformed_record",
        Err(RecordError::DuplicateEntry { .. }) => "duplicate_entry",
        Err(RecordError::GenerationMismatch { .. }) => "generation_mismatch",
    }
    .to_string()
}

fn repository() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let scratch = dir.path().join("scratch");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    git_stdout(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("data.json"), JSON_OUTPUT).unwrap();
    git_stdout(&root, &["add", "data.json"]);
    git_stdout(
        &root,
        &[
            "-c",
            "user.name=fiddle",
            "-c",
            "user.email=fiddle@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "candidate",
        ],
    );
    let commit = git_text(&root, &["rev-parse", "HEAD"]);
    let repo = Repo {
        _dir: dir,
        root,
        scratch,
        commit,
        json: String::new(),
        evidence: String::new(),
    };
    let json = write_blob(&repo, "output.json", JSON_OUTPUT.as_bytes());
    let evidence = write_blob(&repo, "evidence.txt", EVIDENCE);
    Repo {
        json,
        evidence,
        ..repo
    }
}

fn write_blob(repo: &Repo, name: &str, content: &[u8]) -> String {
    let path = repo.scratch.join(format!("blob-{name}"));
    std::fs::write(&path, content).unwrap();
    git_text(&repo.root, &["hash-object", "-w", path.to_str().unwrap()])
}

fn read_blob(repo: &Repo, object: &str) -> Vec<u8> {
    git_stdout(&repo.root, &["cat-file", "blob", object])
}

fn git_text(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_stdout(dir, args))
        .unwrap()
        .trim()
        .to_string()
}

fn git_stdout(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn relative_to_working_directory(target: &Path) -> PathBuf {
    let here = std::env::current_dir().unwrap().canonicalize().unwrap();
    let target = target.canonicalize().unwrap();
    let mut relative = PathBuf::new();
    for _ in here.components().skip(1) {
        relative.push("..");
    }
    relative.join(target.strip_prefix("/").unwrap())
}

fn partial_clone_outcomes(repo: &Repo) -> (String, String, String) {
    let content = b"{\"verdict\":\"held by the promisor remote\"}";
    let source = repo.scratch.join("promisor");
    let clone = repo.scratch.join("partial");
    std::fs::create_dir_all(&source).unwrap();
    git_stdout(&source, &["init", "-q", "-b", "main"]);
    git_stdout(&source, &["config", "uploadpack.allowFilter", "true"]);
    git_stdout(
        &source,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    std::fs::write(source.join("lazy.json"), content).unwrap();
    git_stdout(&source, &["add", "lazy.json"]);
    git_stdout(
        &source,
        &[
            "-c",
            "user.name=fiddle",
            "-c",
            "user.email=fiddle@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "promisor",
        ],
    );
    let blob = git_text(&source, &["rev-parse", "HEAD:lazy.json"]);
    let url = format!("file://{}", source.canonicalize().unwrap().display());
    git_stdout(
        &repo.scratch,
        &[
            "clone",
            "-q",
            "--no-checkout",
            "--filter=blob:none",
            &url,
            clone.to_str().unwrap(),
        ],
    );
    let reader = ObjectReader::new(&clone).unwrap();
    let reference = reference(ArtifactKind::Json, &blob, content);
    let lazy = artifact_outcome(reader.resolve(&reference));
    let fetched = Command::new("git")
        .args(["cat-file", "-e", &blob])
        .current_dir(&clone)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap()
        .success();
    let fetched = match fetched {
        true => "accepted",
        false => "missing",
    };
    let after = artifact_outcome(reader.resolve(&reference));
    (lazy, fetched.to_string(), after)
}
