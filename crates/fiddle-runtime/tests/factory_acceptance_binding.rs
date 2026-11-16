use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use fiddle_runtime::core::{Direction, InvocationRef, RequestKey, WorkKey};
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::artifact::{artifact_digest, ArtifactKind, ArtifactRef, ObjectId};
use fiddle_runtime::factory::evaluation::{
    accept, AcceptanceError, BoundField, Conclusion, Evaluated, Judgment, Oracle, Request,
    ReviewRequest, ReviewUnavailable, SemanticReview, SemanticReviewer, TrustedHost, Validator,
    Verdict,
};
use fiddle_runtime::workspace::WorkspacePath;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const ROOT: &str = "tests/acceptance";
const CHECK: &str = "tests/acceptance/check.sh";
const EXPECTED: &str = "tests/acceptance/expected.txt";
const ANSWER: &str = "src/answer.txt";
const GATE: &str = "sh tests/acceptance/check.sh";
const SCRIPT: &str =
    "#!/bin/sh\ntest \"$(cat src/answer.txt)\" = \"$(cat tests/acceptance/expected.txt)\"\n";

#[test]
fn bind_independent_acceptance_to_the_exact_retained_candidate() {
    let measured = exercise(
        json!({"changes":["candidate","requirements","rules","validator","environment","candidate-edits-expected-results"]}),
    );
    assert_eq!(measured["all_semantic_changes_invalidate"], json!(true));
    assert_eq!(measured["edited_candidate_oracle_ignored"], json!(true));
    assert_eq!(
        measured["runtime_facts_collected_without_model_inventory"],
        json!(true)
    );
    assert_eq!(measured["unnecessary_llm_gate_calls"], json!(0));
}

#[test]
fn each_change_moves_only_its_own_bound_field() {
    let measured = exercise(
        json!({"changes":["candidate","requirements","rules","validator","environment","candidate-edits-expected-results"]}),
    );
    assert_eq!(
        measured["changed"],
        json!({
            "unchanged": [],
            "unrelated-base-file": [],
            "candidate": ["candidate"],
            "requirements": ["requirements"],
            "rules": ["rules"],
            "validator": ["validator"],
            "environment": ["environment"],
            "candidate-edits-expected-results": ["candidate"],
            "second-check": ["validator"],
            "program-bytes": ["environment"],
        }),
        "{measured}"
    );
    assert_eq!(
        measured["verdicts"],
        json!({
            "unchanged": "accepted",
            "unrelated-base-file": "accepted",
            "candidate": "accepted",
            "requirements": "accepted",
            "rules": "accepted",
            "validator": "accepted",
            "environment": "accepted",
            "candidate-edits-expected-results": "rejected",
            "second-check": "accepted",
            "program-bytes": "accepted",
        }),
        "{measured}"
    );
    assert_eq!(measured["self_check_of_edited_candidate"], json!(0));
    assert_eq!(measured["edited_candidate_oracle_edits"], json!([EXPECTED]));
    assert_eq!(measured["edited_candidate_failed"], json!([GATE]));
}

#[test]
fn review_only_what_the_gate_cannot_prove() {
    let measured = exercise_review();
    assert_eq!(
        measured,
        json!({
            "declared-none-passing": {"verdict": "accepted", "calls": 0, "judged": null},
            "declared-none-failing": {"verdict": "rejected", "calls": 0, "judged": null},
            "required-passing": {"verdict": "accepted", "calls": 1, "judged": "satisfied"},
            "required-failing": {"verdict": "rejected", "calls": 0, "judged": null},
            "required-unsatisfied": {"verdict": "unsatisfied", "calls": 1, "judged": "unsatisfied"},
            "reviewer-saw-observed-facts": true,
            "evidence-keys": ["binding", "judged", "observed", "verdict"],
            "observed-keys": ["base", "candidate", "checks", "files", "oracle_edits"],
            "judged-keys": ["conclusion", "dispositions", "rationale", "uncertainty"],
        })
    );
}

#[test]
fn refuse_an_evaluation_that_cannot_bind_its_oracle() {
    let measured = exercise_refusals();
    assert_eq!(
        measured["outcomes"],
        json!({
            "json-artifact": "not_a_candidate",
            "json-artifact-twin": "rejected",
            "tampered-candidate": "candidate:digest_mismatch",
            "tampered-candidate-twin": "accepted",
            "blob-base": "base",
            "blob-base-twin": "accepted",
            "empty-oracle": "empty_oracle",
            "empty-oracle-twin": "accepted",
            "linked-oracle-entry": "oracle_entry",
            "linked-oracle-entry-twin": "accepted",
            "shadowed-oracle": "shadowed",
            "shadowed-oracle-twin": "accepted",
            "linked-oracle-root": "rejected",
            "no-checks": "no_checks",
            "no-checks-twin": "accepted",
            "reviewer-unavailable": "review",
            "reviewer-unavailable-twin": "accepted",
            "candidate-program": "candidate_program",
            "candidate-program-twin": "accepted",
            "oracle-rewritten-at-run-time": "oracle_changed",
            "oracle-rewritten-at-run-time-twin": "accepted",
        }),
        "{measured}"
    );
    assert_eq!(
        measured["messages_name_no_local_path"],
        json!(true),
        "{measured}"
    );
}

#[test]
fn backslash_programs_are_refused_before_execution_or_semantic_review() {
    let world = world();
    let marker = world._dir.path().join("candidate-program-ran");
    let script = format!("#!/bin/sh\nprintf ran > '{}'\n", marker.display());
    let candidate = commit(
        &world.repository,
        Some(&world.good),
        &[
            (r"tests\acceptance/check.sh", Some(&script)),
            (r"candidate\check.sh", Some(&script)),
        ],
        "add literal backslash executables outside the oracle",
    );
    let measured: Vec<_> = [r"tests\acceptance/check.sh", r"candidate\check.sh"]
        .into_iter()
        .map(|program| {
            if marker.exists() {
                std::fs::remove_file(&marker).unwrap();
            }
            let reviewer = Reviewer::answering(Some(Conclusion::Satisfied));
            let mut run = Run::of(&world, &candidate);
            run.validator = reviewed();
            run.validator.checks = vec![Check {
                program: program.to_string(),
                args: vec![],
                success: Success::ExitZero,
            }];
            let result = run.go(&reviewer);
            json!({
                "program": program,
                "refused": matches!(result, Err(AcceptanceError::CandidateProgram(_))),
                "reviews": reviewer.calls(),
                "executed": marker.exists(),
            })
        })
        .collect();
    assert_eq!(
        measured,
        [r"tests\acceptance/check.sh", r"candidate\check.sh"].map(|program| json!({
            "program": program, "refused": true, "reviews": 0, "executed": false,
        }))
    );

    for (program, args) in [(CHECK, vec![]), ("sh", vec![CHECK.to_string()])] {
        let reviewer = Reviewer::answering(Some(Conclusion::Satisfied));
        let mut run = Run::of(&world, &world.good);
        run.validator = reviewed();
        run.validator.checks = vec![Check {
            program: program.to_string(),
            args,
            success: Success::ExitZero,
        }];
        assert_eq!(verdict(&run.go(&reviewer).unwrap()), "accepted");
        assert_eq!(reviewer.calls(), 1);
    }
}

struct World {
    _dir: tempfile::TempDir,
    repository: PathBuf,
    scratch: PathBuf,
    base: String,
    base_rules_changed: String,
    base_unrelated_changed: String,
    good: String,
    good_other: String,
    edited_oracle: String,
    request: RequestKey,
    other_request: RequestKey,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let repository = dir.path().join("repo");
    let scratch = dir.path().join("scratch");
    std::fs::create_dir_all(&repository).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    git(&repository, &["init", "-q", "-b", "main"]);
    let base = commit(
        &repository,
        None,
        &[
            ("README.md", Some("fixture\n")),
            (ANSWER, Some("41\n")),
            (EXPECTED, Some("42\n")),
            (CHECK, Some(SCRIPT)),
        ],
        "base",
    );
    let base_rules_changed = commit(
        &repository,
        Some(&base),
        &[(EXPECTED, Some("42\n\n"))],
        "base with a reformatted expectation",
    );
    let base_unrelated_changed = commit(
        &repository,
        Some(&base),
        &[("README.md", Some("fixture, reworded\n"))],
        "base with a reworded readme",
    );
    let good = commit(
        &repository,
        Some(&base),
        &[(ANSWER, Some("42\n"))],
        "answer the question",
    );
    let good_other = commit(
        &repository,
        Some(&base),
        &[(ANSWER, Some("42\n")), ("src/note.txt", Some("why 42\n"))],
        "answer the question and say why",
    );
    let edited_oracle = commit(
        &repository,
        Some(&base),
        &[(ANSWER, Some("40\n")), (EXPECTED, Some("40\n"))],
        "answer wrongly and move the expectation",
    );
    let work = WorkKey::derive("fiddle", &"jira:ISP-7".parse::<InvocationRef>().unwrap()).unwrap();
    let observed = vec![Direction {
        id: "comment-1".to_string(),
        authorized: true,
    }];
    let request =
        RequestKey::derive(&work, "answer the question", &observed, &["comment-1"]).unwrap();
    let other_request = RequestKey::derive(
        &work,
        "answer the question in words",
        &observed,
        &["comment-1"],
    )
    .unwrap();
    World {
        _dir: dir,
        repository,
        scratch,
        base,
        base_rules_changed,
        base_unrelated_changed,
        good,
        good_other,
        edited_oracle,
        request,
        other_request,
    }
}

fn gate() -> Validator {
    Validator {
        checks: vec![check(&[CHECK])],
        review: SemanticReview::NotDeclared,
    }
}

fn reviewed() -> Validator {
    Validator {
        checks: vec![check(&[CHECK])],
        review: SemanticReview::Required {
            clauses: vec!["the answer explains itself".to_string()],
        },
    }
}

fn check(args: &[&str]) -> Check {
    Check {
        program: "sh".to_string(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        success: Success::ExitZero,
    }
}

fn oracle(base: &str, root: &str) -> Oracle {
    Oracle {
        base: ObjectId::parse(base).unwrap(),
        root: WorkspacePath::parse(root).unwrap(),
    }
}

struct Reviewer {
    calls: Mutex<Vec<Value>>,
    conclusion: Option<Conclusion>,
}

impl Reviewer {
    fn answering(conclusion: Option<Conclusion>) -> Reviewer {
        Reviewer {
            calls: Mutex::new(vec![]),
            conclusion,
        }
    }

    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

#[async_trait]
impl SemanticReviewer for Reviewer {
    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        self.calls
            .lock()
            .unwrap()
            .push(serde_json::to_value(request.facts).unwrap());
        match self.conclusion {
            Some(conclusion) => Ok(Judgment {
                conclusion,
                rationale: "the change set holds no file at all".to_string(),
                uncertainty: "low".to_string(),
                dispositions: vec!["no finding".to_string()],
            }),
            None => Err(ReviewUnavailable("the reviewer did not answer".to_string())),
        }
    }
}

struct Run<'a> {
    world: &'a World,
    candidate: ArtifactRef,
    requirements: &'a RequestKey,
    oracle: Oracle,
    validator: Validator,
    timeout: Duration,
}

impl<'a> Run<'a> {
    fn of(world: &'a World, candidate: &str) -> Run<'a> {
        Run {
            world,
            candidate: candidate_ref(&world.repository, candidate),
            requirements: &world.request,
            oracle: oracle(&world.base, ROOT),
            validator: gate(),
            timeout: Duration::from_secs(30),
        }
    }

    fn go(&self, reviewer: &Reviewer) -> Result<Evaluated, AcceptanceError> {
        let worker = TrustedHost::new(&self.world.scratch, self.timeout, CancellationToken::new());
        let request = Request {
            repository: &self.world.repository,
            subject: None,
            candidate: &self.candidate,
            requirements: self.requirements,
            oracle: &self.oracle,
            validator: &self.validator,
            account: None,
        };
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(accept(&request, &worker, reviewer))
    }
}

fn verdict(evaluated: &Evaluated) -> &'static str {
    match evaluated.verdict {
        Verdict::Accepted => "accepted",
        Verdict::Rejected { .. } => "rejected",
        Verdict::Unsatisfied => "unsatisfied",
    }
}

fn field(bound: BoundField) -> &'static str {
    match bound {
        BoundField::Candidate => "candidate",
        BoundField::Requirements => "requirements",
        BoundField::Rules => "rules",
        BoundField::Validator => "validator",
        BoundField::Environment => "environment",
    }
}

fn exercise(input: Value) -> Value {
    let world = world();
    let reviewer = Reviewer::answering(Some(Conclusion::Satisfied));
    let original = Run::of(&world, &world.good).go(&reviewer).unwrap();
    let mut runs: Vec<(String, Run)> = vec![
        ("unchanged".to_string(), Run::of(&world, &world.good)),
        ("unrelated-base-file".to_string(), {
            let mut run = Run::of(&world, &world.good);
            run.oracle = oracle(&world.base_unrelated_changed, ROOT);
            run
        }),
    ];
    for change in input["changes"].as_array().unwrap() {
        let change = change.as_str().unwrap();
        let mut run = Run::of(&world, &world.good);
        match change {
            "candidate" => run.candidate = candidate_ref(&world.repository, &world.good_other),
            "requirements" => run.requirements = &world.other_request,
            "rules" => run.oracle = oracle(&world.base_rules_changed, ROOT),
            "validator" => run.validator.checks = vec![check(&["./tests/acceptance/check.sh"])],
            "environment" => run.timeout = Duration::from_secs(31),
            "candidate-edits-expected-results" => {
                run.candidate = candidate_ref(&world.repository, &world.edited_oracle)
            }
            other => panic!("no change named {other}"),
        }
        runs.push((change.to_string(), run));
    }

    let mut changed = BTreeMap::new();
    let mut verdicts = BTreeMap::new();
    let mut facts_match = true;
    let mut evaluated = BTreeMap::new();
    for (name, run) in &runs {
        let outcome = run.go(&reviewer).unwrap();
        let moved: Vec<&str> = original
            .binding
            .changed(&outcome.binding)
            .into_iter()
            .map(field)
            .collect();
        changed.insert(name.clone(), json!(moved));
        verdicts.insert(name.clone(), verdict(&outcome));
        let base = run.oracle.base.as_str();
        let candidate = run.candidate.object.as_str();
        let files = serde_json::to_value(&outcome.facts.files).unwrap();
        facts_match &= files == numstat(&world.repository, base, candidate);
        facts_match &= outcome.facts.base.as_str() == base;
        facts_match &= outcome.facts.candidate.as_str() == candidate;
        let exits: Vec<Option<i32>> = outcome.facts.checks.iter().map(|c| c.exit_code).collect();
        let independent: Vec<Option<i32>> = run
            .validator
            .checks
            .iter()
            .map(|c| Some(independent_gate(&world, base, candidate, &c.args)))
            .collect();
        facts_match &= exits == independent;
        evaluated.insert(name.clone(), outcome);
    }

    let mut two_checks = Run::of(&world, &world.good);
    two_checks.validator.checks = vec![check(&[CHECK]), check(&[CHECK])];
    let two_checks = two_checks.go(&reviewer).unwrap();
    let mut second_changed = Run::of(&world, &world.good);
    second_changed.validator.checks =
        vec![check(&[CHECK]), check(&["./tests/acceptance/check.sh"])];
    let second_changed = second_changed.go(&reviewer).unwrap();
    let moved: Vec<&str> = two_checks
        .binding
        .changed(&second_changed.binding)
        .into_iter()
        .map(field)
        .collect();
    changed.insert("second-check".to_string(), json!(moved));
    verdicts.insert("second-check".to_string(), verdict(&second_changed));

    let tools = tempfile::tempdir_in(&world.scratch).unwrap();
    let tool = tools.path().join("gate");
    let host_gate = |script: &str| {
        std::fs::write(&tool, script).unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut run = Run::of(&world, &world.good);
        run.validator.checks = vec![Check {
            program: tool.to_string_lossy().to_string(),
            args: vec![],
            success: Success::ExitZero,
        }];
        run.go(&reviewer).unwrap()
    };
    let before = host_gate("#!/bin/sh\nexec sh tests/acceptance/check.sh\n");
    let after = host_gate("#!/bin/sh\n# rebuilt\nexec sh tests/acceptance/check.sh\n");
    let moved: Vec<&str> = before
        .binding
        .changed(&after.binding)
        .into_iter()
        .map(field)
        .collect();
    changed.insert("program-bytes".to_string(), json!(moved));
    verdicts.insert("program-bytes".to_string(), verdict(&after));

    let reviewed_reviewer = Reviewer::answering(Some(Conclusion::Satisfied));
    let mut reviewed_run = Run::of(&world, &world.good);
    reviewed_run.validator = reviewed();
    let reviewed_outcome = reviewed_run.go(&reviewed_reviewer).unwrap();
    let mut reviewed_failing = Run::of(&world, &world.edited_oracle);
    reviewed_failing.validator = reviewed();
    reviewed_failing.go(&reviewed_reviewer).unwrap();
    let seen = reviewed_reviewer.calls.lock().unwrap().clone();
    facts_match &= seen == vec![serde_json::to_value(&reviewed_outcome.facts).unwrap()];
    facts_match &= reviewed_outcome.facts == original.facts;

    let necessary = 1;
    let unnecessary = (reviewer.calls() + reviewed_reviewer.calls()) as i64 - necessary;

    let semantic = [
        "candidate",
        "requirements",
        "rules",
        "validator",
        "environment",
    ];
    let invalidate = changed["unchanged"] == json!([])
        && changed["program-bytes"] == json!(["environment"])
        && changed["unrelated-base-file"] == json!([])
        && semantic
            .iter()
            .filter(|name| changed.contains_key(**name))
            .all(|name| changed[*name] == json!([name]))
        && semantic.iter().all(|name| changed.contains_key(*name));

    let edited = evaluated.get("candidate-edits-expected-results");
    let self_check = independent_self_check(&world, &world.edited_oracle);
    let ignored = edited.is_some_and(|edited| {
        matches!(edited.verdict, Verdict::Rejected { .. })
            && edited.binding.rules == original.binding.rules
            && edited.facts.oracle_edits == vec![EXPECTED.to_string()]
            && self_check == 0
    });
    json!({
        "all_semantic_changes_invalidate": invalidate,
        "edited_candidate_oracle_ignored": ignored,
        "runtime_facts_collected_without_model_inventory": facts_match,
        "unnecessary_llm_gate_calls": unnecessary,
        "changed": changed,
        "verdicts": verdicts,
        "self_check_of_edited_candidate": self_check,
        "edited_candidate_oracle_edits": edited.map(|e| json!(e.facts.oracle_edits)),
        "edited_candidate_failed": edited.map(|e| match &e.verdict {
            Verdict::Rejected { failed } => json!(failed),
            _ => Value::Null,
        }),
    })
}

fn exercise_review() -> Value {
    let world = world();
    let mut measured = serde_json::Map::new();
    let mut seen_facts = true;
    let cases: [(&str, Validator, &str, Option<Conclusion>); 5] = [
        (
            "declared-none-passing",
            gate(),
            &world.good,
            Some(Conclusion::Satisfied),
        ),
        (
            "declared-none-failing",
            gate(),
            &world.edited_oracle,
            Some(Conclusion::Satisfied),
        ),
        (
            "required-passing",
            reviewed(),
            &world.good,
            Some(Conclusion::Satisfied),
        ),
        (
            "required-failing",
            reviewed(),
            &world.edited_oracle,
            Some(Conclusion::Satisfied),
        ),
        (
            "required-unsatisfied",
            reviewed(),
            &world.good,
            Some(Conclusion::Unsatisfied),
        ),
    ];
    let mut evidence = Value::Null;
    for (name, validator, candidate, conclusion) in cases {
        let reviewer = Reviewer::answering(conclusion);
        let mut run = Run::of(&world, candidate);
        run.validator = validator;
        let outcome = run.go(&reviewer).unwrap();
        let calls = reviewer.calls.lock().unwrap().clone();
        if !calls.is_empty() {
            seen_facts &= calls == vec![serde_json::to_value(&outcome.facts).unwrap()];
        }
        let judged = outcome
            .judgment
            .as_ref()
            .map(|judgment| match judgment.conclusion {
                Conclusion::Satisfied => "satisfied",
                Conclusion::Unsatisfied => "unsatisfied",
            });
        measured.insert(
            name.to_string(),
            json!({"verdict": verdict(&outcome), "calls": calls.len(), "judged": judged}),
        );
        if name == "required-passing" {
            evidence = serde_json::from_slice(&outcome.evidence().unwrap()).unwrap();
        }
    }
    let keys = |value: &Value| {
        let mut keys: Vec<String> = value
            .as_object()
            .map(|object| object.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        json!(keys)
    };
    measured.insert("reviewer-saw-observed-facts".to_string(), json!(seen_facts));
    measured.insert("evidence-keys".to_string(), keys(&evidence));
    measured.insert("observed-keys".to_string(), keys(&evidence["observed"]));
    measured.insert("judged-keys".to_string(), keys(&evidence["judged"]));
    Value::Object(measured)
}

fn exercise_refusals() -> Value {
    let world = world();
    let reviewer = Reviewer::answering(Some(Conclusion::Satisfied));
    let blob = git(
        &world.repository,
        &["rev-parse", &format!("{}:{ANSWER}", world.base)],
    );
    let linked_base = {
        git(
            &world.repository,
            &["checkout", "-q", "--detach", &world.base],
        );
        std::os::unix::fs::symlink("../../README.md", world.repository.join(ROOT).join("link"))
            .unwrap();
        git(&world.repository, &["add", "-A"]);
        commit(
            &world.repository,
            None,
            &[],
            "an oracle that links outside itself",
        )
    };
    let shadowed = {
        git(
            &world.repository,
            &["checkout", "-q", "--detach", &world.good],
        );
        std::fs::remove_dir_all(world.repository.join("tests")).unwrap();
        std::fs::create_dir_all(world.repository.join("elsewhere/acceptance")).unwrap();
        std::fs::write(
            world.repository.join("elsewhere/acceptance/check.sh"),
            "true\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("elsewhere", world.repository.join("tests")).unwrap();
        git(&world.repository, &["add", "-A"]);
        commit(
            &world.repository,
            None,
            &[],
            "replace the tests directory with a link",
        )
    };
    let linked_root = {
        git(
            &world.repository,
            &["checkout", "-q", "--detach", &world.edited_oracle],
        );
        std::fs::remove_dir_all(world.repository.join(ROOT)).unwrap();
        std::fs::create_dir_all(world.repository.join("fake")).unwrap();
        std::fs::write(world.repository.join("fake/check.sh"), "true\n").unwrap();
        std::os::unix::fs::symlink("../fake", world.repository.join(ROOT)).unwrap();
        git(&world.repository, &["add", "-A"]);
        commit(
            &world.repository,
            None,
            &[],
            "replace the oracle with a link",
        )
    };

    let mut outcomes = BTreeMap::new();
    let mut messages = Vec::new();
    let mut record = |name: &str, outcome: Result<Evaluated, AcceptanceError>| {
        let text = match outcome {
            Ok(evaluated) => verdict(&evaluated).to_string(),
            Err(error) => {
                messages.push(format!("{error} {error:?}"));
                refusal(&error)
            }
        };
        outcomes.insert(name.to_string(), text);
    };

    let mut run = Run::of(&world, &world.edited_oracle);
    run.candidate = ArtifactRef {
        object: ObjectId::parse(&blob).unwrap(),
        digest: artifact_digest(ArtifactKind::Json, b"41\n"),
        kind: ArtifactKind::Json,
    };
    record("json-artifact", run.go(&reviewer));
    record(
        "json-artifact-twin",
        Run::of(&world, &world.edited_oracle).go(&reviewer),
    );

    let mut run = Run::of(&world, &world.good);
    run.candidate.digest = artifact_digest(ArtifactKind::Candidate, b"another commit");
    record("tampered-candidate", run.go(&reviewer));
    record(
        "tampered-candidate-twin",
        Run::of(&world, &world.good).go(&reviewer),
    );

    let mut run = Run::of(&world, &world.good);
    run.oracle = oracle(&blob, ROOT);
    record("blob-base", run.go(&reviewer));
    record("blob-base-twin", Run::of(&world, &world.good).go(&reviewer));

    let mut run = Run::of(&world, &world.good);
    run.oracle = oracle(&world.base, "tests/absent");
    record("empty-oracle", run.go(&reviewer));
    record(
        "empty-oracle-twin",
        Run::of(&world, &world.good).go(&reviewer),
    );

    let mut run = Run::of(&world, &world.good);
    run.oracle = oracle(&linked_base, ROOT);
    record("linked-oracle-entry", run.go(&reviewer));
    record(
        "linked-oracle-entry-twin",
        Run::of(&world, &world.good).go(&reviewer),
    );

    record("shadowed-oracle", Run::of(&world, &shadowed).go(&reviewer));
    record(
        "shadowed-oracle-twin",
        Run::of(&world, &world.good).go(&reviewer),
    );

    record(
        "linked-oracle-root",
        Run::of(&world, &linked_root).go(&reviewer),
    );

    let mut run = Run::of(&world, &world.good);
    run.validator.checks.clear();
    record("no-checks", run.go(&reviewer));
    record("no-checks-twin", Run::of(&world, &world.good).go(&reviewer));

    let unavailable = Reviewer::answering(None);
    let mut run = Run::of(&world, &world.good);
    run.validator = reviewed();
    record("reviewer-unavailable", run.go(&unavailable));
    let mut run = Run::of(&world, &world.good);
    run.validator = reviewed();
    record("reviewer-unavailable-twin", run.go(&reviewer));

    let gated = |program: &str| Check {
        program: program.to_string(),
        args: vec![],
        success: Success::ExitZero,
    };
    let mut run = Run::of(&world, &world.good);
    run.validator.checks = vec![gated("src/gate.sh")];
    record("candidate-program", run.go(&reviewer));
    let mut run = Run::of(&world, &world.good);
    run.validator.checks = vec![gated("./tests/acceptance/check.sh")];
    record("candidate-program-twin", run.go(&reviewer));

    let tamper = commit(
        &world.repository,
        Some(&world.base),
        &[
            (ANSWER, Some("40\n")),
            (
                "src/build.sh",
                Some("echo 40 > tests/acceptance/expected.txt\n"),
            ),
        ],
        "rewrite the expectation while the gate runs",
    );
    let benign = commit(
        &world.repository,
        Some(&world.base),
        &[(ANSWER, Some("42\n")), ("src/build.sh", Some("true\n"))],
        "build without touching the oracle",
    );
    for (name, candidate) in [
        ("oracle-rewritten-at-run-time", &tamper),
        ("oracle-rewritten-at-run-time-twin", &benign),
    ] {
        let mut run = Run::of(&world, candidate);
        run.validator.checks = vec![check(&["src/build.sh"]), check(&[CHECK])];
        record(name, run.go(&reviewer));
    }

    let local = world._dir.path().to_string_lossy().to_string();
    let canonical = world._dir.path().canonicalize().unwrap();
    let canonical = canonical.to_string_lossy().to_string();
    let named = messages
        .iter()
        .any(|message| message.contains(&local) || message.contains(&canonical));
    json!({
        "outcomes": outcomes,
        "messages_name_no_local_path": !messages.is_empty() && !named,
    })
}

fn refusal(error: &AcceptanceError) -> String {
    match error {
        AcceptanceError::NotACandidate(_) => "not_a_candidate".to_string(),
        AcceptanceError::Candidate { state, .. } => format!("candidate:{state}"),
        AcceptanceError::Base(_) => "base".to_string(),
        AcceptanceError::EmptyOracle(_) => "empty_oracle".to_string(),
        AcceptanceError::OracleEntry { .. } => "oracle_entry".to_string(),
        AcceptanceError::Shadowed(_) => "shadowed".to_string(),
        AcceptanceError::NoChecks => "no_checks".to_string(),
        AcceptanceError::Review(_) => "review".to_string(),
        AcceptanceError::CandidateProgram(_) => "candidate_program".to_string(),
        AcceptanceError::OracleChanged(_) => "oracle_changed".to_string(),
        other => format!("unexpected: {other}"),
    }
}

fn numstat(repository: &Path, base: &str, candidate: &str) -> Value {
    let listed = git(
        repository,
        &["diff", "--numstat", "--no-renames", base, candidate],
    );
    let files: Vec<Value> = listed
        .lines()
        .map(|line| {
            let parts: Vec<&str> = line.splitn(3, '\t').collect();
            let count = |text: &str| text.parse::<u64>().ok();
            json!({"path": parts[2], "added": count(parts[0]), "deleted": count(parts[1])})
        })
        .collect();
    json!(files)
}

fn independent_gate(world: &World, base: &str, candidate: &str, args: &[String]) -> i32 {
    let checkout = tempfile::tempdir_in(&world.scratch).unwrap();
    let path = checkout.path().join("tree");
    git(
        &world.repository,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            path.to_str().unwrap(),
            candidate,
        ],
    );
    git(&path, &["checkout", base, "--", ROOT]);
    let status = Command::new("sh")
        .args(args)
        .current_dir(&path)
        .status()
        .unwrap();
    git(
        &world.repository,
        &["worktree", "remove", "--force", path.to_str().unwrap()],
    );
    status.code().unwrap()
}

fn independent_self_check(world: &World, candidate: &str) -> i32 {
    let checkout = tempfile::tempdir_in(&world.scratch).unwrap();
    let path = checkout.path().join("tree");
    git(
        &world.repository,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            path.to_str().unwrap(),
            candidate,
        ],
    );
    let status = Command::new("sh")
        .arg(CHECK)
        .current_dir(&path)
        .status()
        .unwrap();
    git(
        &world.repository,
        &["worktree", "remove", "--force", path.to_str().unwrap()],
    );
    status.code().unwrap()
}

fn candidate_ref(repository: &Path, commit: &str) -> ArtifactRef {
    let raw = Command::new("git")
        .args(["cat-file", "commit", commit])
        .current_dir(repository)
        .output()
        .unwrap();
    assert!(raw.status.success());
    ArtifactRef {
        object: ObjectId::parse(commit).unwrap(),
        digest: artifact_digest(ArtifactKind::Candidate, &raw.stdout),
        kind: ArtifactKind::Candidate,
    }
}

fn commit(
    repository: &Path,
    from: Option<&str>,
    files: &[(&str, Option<&str>)],
    message: &str,
) -> String {
    if let Some(from) = from {
        git(repository, &["checkout", "-q", "--detach", from]);
    }
    for (path, content) in files {
        let full = repository.join(path);
        match content {
            Some(content) => {
                std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                std::fs::write(&full, content).unwrap();
                if path.ends_with(".sh") {
                    std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
            }
            None => std::fs::remove_file(&full).unwrap(),
        }
    }
    git(repository, &["add", "-A"]);
    git(
        repository,
        &["commit", "-q", "--allow-empty", "-m", message],
    );
    git(repository, &["rev-parse", "HEAD"])
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}
