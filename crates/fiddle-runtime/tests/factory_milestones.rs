use std::collections::BTreeMap;

use fiddle_runtime::core::{DefinitionDigest, Digest, Observation, RunOutcome, SourceRef};
use fiddle_runtime::factory::artifact::{artifact_digest, ArtifactKind, ArtifactRef, ObjectId};
use fiddle_runtime::factory::completion::{
    assess, CheckRuns, Completion, DeclarationError, Declared, Evaluation, Evidence, Integration,
    Milestone, Publication, Verification,
};
use fiddle_runtime::factory::evaluation::{EvaluationBinding, Verdict};
use fiddle_runtime::github::checks::read_workflow_jobs;
use serde_json::{json, Value};

const HEAD: &str = "1111111111111111111111111111111111111111";
const STALE_HEAD: &str = "2222222222222222222222222222222222222222";
const CANDIDATE: &str = "3333333333333333333333333333333333333333";
const OTHER_CANDIDATE: &str = "4444444444444444444444444444444444444444";
const WORKFLOW: &str = ".github/workflows/ci.yml";
const OTHER_WORKFLOW: &str = ".github/workflows/lint.yml";
const BUILD: &str = "build";
const TEST: &str = "test";
const CONFIG: &[u8] = b"on: [push]\njobs: {build: {}, test: {}}";
const CHANGED_CONFIG: &[u8] = b"on: [push]\njobs: {build: {}}";

fn object(text: &str) -> ObjectId {
    ObjectId::parse(text).unwrap()
}

fn candidate(text: &str) -> ArtifactRef {
    ArtifactRef {
        object: object(text),
        digest: artifact_digest(ArtifactKind::Candidate, text.as_bytes()),
        kind: ArtifactKind::Candidate,
    }
}

fn config(content: &[u8]) -> Digest {
    Digest::of_fields("test.ci.config", &[content])
}

fn binding(of: &ArtifactRef) -> EvaluationBinding {
    EvaluationBinding {
        candidate: of.clone(),
        requirements: Digest::of_fields("test.requirements", &[]),
        rules: Digest::of_fields("test.rules", &[]),
        validator: DefinitionDigest(Digest::of_fields("test.validator", &[])),
        environment: Digest::of_fields("test.environment", &[]),
    }
}

fn verification() -> Verification {
    Verification {
        workflow: WORKFLOW.to_string(),
        config: config(CONFIG),
        rules: vec![BUILD.to_string(), TEST.to_string()],
    }
}

fn declared(milestone: &str) -> Declared {
    let milestone = Milestone::ALL
        .into_iter()
        .find(|it| it.as_str() == milestone)
        .unwrap();
    let verification = (milestone >= Milestone::Verified).then(verification);
    Declared::new(milestone, verification).unwrap()
}

fn job(name: &str, head: &str, status: &str, conclusion: Option<&str>) -> Value {
    json!({"name": name, "head_sha": head, "status": status, "conclusion": conclusion})
}

fn passed(name: &str, head: &str) -> Value {
    job(name, head, "completed", Some("success"))
}

fn workflow_runs(scenario: &str) -> Vec<(Value, Value)> {
    let run = |head: &str, path: &str| json!({"head_sha": head, "path": path, "id": 7});
    let jobs = |listed: Vec<Value>| json!({"total_count": listed.len(), "jobs": listed});
    match scenario {
        "pass" | "config-changed" => vec![(
            run(HEAD, WORKFLOW),
            jobs(vec![passed(BUILD, HEAD), passed(TEST, HEAD)]),
        )],
        "pending" => vec![(
            run(HEAD, WORKFLOW),
            jobs(vec![
                passed(BUILD, HEAD),
                job(TEST, HEAD, "in_progress", None),
            ]),
        )],
        "missing" => vec![(run(HEAD, WORKFLOW), jobs(vec![passed(BUILD, HEAD)]))],
        "failed" => vec![(
            run(HEAD, WORKFLOW),
            jobs(vec![
                passed(BUILD, HEAD),
                job(TEST, HEAD, "completed", Some("failure")),
            ]),
        )],
        "unreadable" => vec![(
            run(HEAD, WORKFLOW),
            json!({"message": "Server Error", "status": "502"}),
        )],
        "stale-head-pass" => vec![(
            run(STALE_HEAD, WORKFLOW),
            jobs(vec![passed(BUILD, STALE_HEAD), passed(TEST, STALE_HEAD)]),
        )],
        "other-workflow-pass" => vec![(
            run(HEAD, OTHER_WORKFLOW),
            jobs(vec![passed(BUILD, HEAD), passed(TEST, HEAD)]),
        )],
        "stale-failure-then-pass" => vec![
            (
                run(STALE_HEAD, WORKFLOW),
                jobs(vec![job(TEST, STALE_HEAD, "completed", Some("failure"))]),
            ),
            (
                run(HEAD, WORKFLOW),
                jobs(vec![passed(BUILD, HEAD), passed(TEST, HEAD)]),
            ),
        ],
        "partly-stale" => vec![
            (
                run(STALE_HEAD, WORKFLOW),
                jobs(vec![passed(TEST, STALE_HEAD)]),
            ),
            (run(HEAD, WORKFLOW), jobs(vec![passed(BUILD, HEAD)])),
        ],
        "neutral" | "skipped" | "cancelled" | "timed-out" | "stale-conclusion" | "unrecognized" => {
            let conclusion = match scenario {
                "timed-out" => "timed_out",
                "stale-conclusion" => "stale",
                "unrecognized" => "startup_failure",
                named => named,
            };
            vec![(
                run(HEAD, WORKFLOW),
                jobs(vec![
                    passed(BUILD, HEAD),
                    job(TEST, HEAD, "completed", Some(conclusion)),
                ]),
            )]
        }
        "failed-and-cancelled" => vec![(
            run(HEAD, WORKFLOW),
            jobs(vec![
                job(BUILD, HEAD, "completed", Some("failure")),
                job(TEST, HEAD, "completed", Some("cancelled")),
            ]),
        )],
        "unrecognized-and-cancelled" => vec![(
            run(HEAD, WORKFLOW),
            jobs(vec![
                job(BUILD, HEAD, "completed", Some("startup_failure")),
                job(TEST, HEAD, "completed", Some("cancelled")),
            ]),
        )],
        "cancelled-and-pending" => vec![(
            run(HEAD, WORKFLOW),
            jobs(vec![
                job(BUILD, HEAD, "completed", Some("cancelled")),
                job(TEST, HEAD, "in_progress", None),
            ]),
        )],
        other => panic!("no CI scenario is named {other}"),
    }
}

fn observed(scenario: &str) -> Observation<CheckRuns> {
    let source = SourceRef("test:workflow-runs".to_string());
    let mut runs = Vec::new();
    for (run, jobs) in workflow_runs(scenario) {
        match read_workflow_jobs(&run, &jobs) {
            Ok(read) => runs.extend(read),
            Err(reason) => return Observation::Unavailable { source, reason },
        }
    }
    let config = match scenario {
        "config-changed" => config(CHANGED_CONFIG),
        _ => config(CONFIG),
    };
    Observation::Available {
        value: CheckRuns { config, runs },
        source,
        revision: Some(HEAD.to_string()),
    }
}

struct World {
    candidate: ArtifactRef,
    binding: EvaluationBinding,
    verdict: Verdict,
    publication: Publication,
    checks: Observation<CheckRuns>,
    integration: Option<Integration>,
}

impl World {
    fn at(scenario: &str) -> World {
        let produced = candidate(CANDIDATE);
        World {
            binding: binding(&produced),
            verdict: Verdict::Accepted,
            publication: Publication {
                candidate: produced.clone(),
                head: object(HEAD),
            },
            candidate: produced,
            checks: observed(scenario),
            integration: None,
        }
    }

    fn evidence(&self) -> Evidence<'_> {
        Evidence {
            candidate: Some(&self.candidate),
            evaluation: Some(Evaluation {
                binding: &self.binding,
                verdict: &self.verdict,
            }),
            publication: Some(&self.publication),
            checks: Some(&self.checks),
            integration: self.integration.as_ref(),
        }
    }
}

fn reported(completion: &Completion) -> Value {
    serde_json::to_value(completion).unwrap()
}

fn outcome_kind(outcome: &RunOutcome) -> &'static str {
    match outcome {
        RunOutcome::Completed => "completed",
        RunOutcome::Suspended { .. } => "suspended",
        RunOutcome::Retryable { .. } => "retryable",
        RunOutcome::Rejected { .. } => "rejected",
        RunOutcome::Failed { .. } => "failed",
    }
}

fn row(completion: &Completion) -> Value {
    let report = reported(completion);
    json!({
        "complete": report["complete"],
        "reached": report["reached"],
        "code": report["reason"]["code"],
        "outcome": outcome_kind(&completion.outcome()),
    })
}

fn exercise(input: Value) -> Value {
    let required = declared(input["required"].as_str().unwrap());
    let scenarios: Vec<&str> = input["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it.as_str().unwrap())
        .collect();
    let assessed: BTreeMap<&str, Completion> = scenarios
        .iter()
        .map(|scenario| {
            let world = World::at(scenario);
            (*scenario, assess(&required, &world.evidence()))
        })
        .collect();
    let completing: Vec<&str> = assessed
        .iter()
        .filter(|(_, completion)| completion.is_complete())
        .map(|(scenario, _)| *scenario)
        .collect();
    let pending = assessed.get("pending");
    let pending_report = pending.map(reported);
    json!({
        "only_exact_required_pass_completes": completing == ["pass"],
        "pending_reason": pending_report.as_ref().map(|it| it["reason"]["code"].clone()),
        "pending_is_nothing_to_do": pending.map(|it| it.outcome() == RunOutcome::Completed),
        "milestone_visible": pending_report.as_ref().map(|it| {
            it["declared"] == json!(required.milestone().as_str())
                && it["reached"] == json!(Milestone::Published.as_str())
        }),
        "table": assessed
            .iter()
            .map(|(scenario, completion)| (scenario.to_string(), row(completion)))
            .collect::<serde_json::Map<String, Value>>(),
    })
}

#[test]
fn report_completion_at_the_declared_milestone() {
    let measured = exercise(
        json!({"required":"verified","checks":["pass","pending","missing","failed","unreadable","stale-head-pass"]}),
    );
    assert_eq!(measured["only_exact_required_pass_completes"], json!(true));
    assert_eq!(measured["pending_reason"], json!("awaiting_checks"));
    assert_eq!(measured["pending_is_nothing_to_do"], json!(false));
    assert_eq!(measured["milestone_visible"], json!(true));
}

#[test]
fn each_check_observation_keeps_its_own_reason_and_outcome() {
    let measured = exercise(
        json!({"required":"verified","checks":["pass","pending","missing","failed","unreadable","stale-head-pass","other-workflow-pass","config-changed","stale-failure-then-pass","partly-stale"]}),
    );
    let incomplete = |code: &str, outcome: &str| json!({"complete": false, "reached": "published", "code": code, "outcome": outcome});
    let complete =
        json!({"complete": true, "reached": "verified", "code": null, "outcome": "completed"});
    assert_eq!(
        measured["table"],
        json!({
            "pass": complete,
            "pending": incomplete("awaiting_checks", "suspended"),
            "missing": incomplete("checks_missing", "suspended"),
            "failed": incomplete("checks_failed", "rejected"),
            "unreadable": incomplete("checks_unreadable", "retryable"),
            "stale-head-pass": incomplete("checks_stale", "suspended"),
            "other-workflow-pass": incomplete("checks_missing", "suspended"),
            "config-changed": incomplete("checks_config_changed", "failed"),
            "stale-failure-then-pass": complete,
            "partly-stale": incomplete("checks_stale", "suspended"),
        })
    );
}

#[test]
fn a_check_that_judged_nothing_does_not_reject_the_candidate() {
    let measured = exercise(
        json!({"required":"verified","checks":["neutral","skipped","cancelled","timed-out","stale-conclusion","unrecognized","failed-and-cancelled","unrecognized-and-cancelled","cancelled-and-pending"]}),
    );
    let incomplete = |code: &str, outcome: &str| json!({"complete": false, "reached": "published", "code": code, "outcome": outcome});
    let complete =
        json!({"complete": true, "reached": "verified", "code": null, "outcome": "completed"});
    assert_eq!(
        measured["table"],
        json!({
            "neutral": complete,
            "skipped": complete,
            "cancelled": incomplete("checks_interrupted", "suspended"),
            "timed-out": incomplete("checks_interrupted", "suspended"),
            "stale-conclusion": incomplete("checks_interrupted", "suspended"),
            "unrecognized": incomplete("checks_unrecognized", "failed"),
            "failed-and-cancelled": incomplete("checks_failed", "rejected"),
            "unrecognized-and-cancelled": incomplete("checks_unrecognized", "failed"),
            "cancelled-and-pending": incomplete("checks_interrupted", "suspended"),
        })
    );
    let world = World::at("cancelled");
    let report = reported(&assess(&declared("verified"), &world.evidence()));
    assert_eq!(report["reason"]["passed"], json!([BUILD]));
    assert_eq!(report["reason"]["interrupted"], json!([TEST]));
}

#[test]
fn a_reason_names_each_required_check_by_its_state() {
    let required = declared("verified");
    let world = World::at("partly-stale");
    let report = reported(&assess(&required, &world.evidence()));
    assert_eq!(
        report["reason"],
        json!({"code": "checks_stale", "passed": [BUILD], "pending": [], "stale": [TEST], "missing": [], "interrupted": [], "unrecognized": [], "failed": []})
    );
    let world = World::at("failed");
    let completion = assess(&required, &world.evidence());
    assert_eq!(
        completion.outcome(),
        RunOutcome::Rejected {
            findings: vec![fiddle_runtime::core::Published::of("checks_failed: test")]
        }
    );
    let world = World::at("pending");
    assert_eq!(
        assess(&required, &world.evidence()).outcome(),
        RunOutcome::Suspended {
            reason: fiddle_runtime::core::Published::of("awaiting_checks: test")
        }
    );
}

#[test]
fn a_publication_capability_completes_at_published_whatever_its_checks_say() {
    let measured = exercise(
        json!({"required":"published","checks":["pass","pending","missing","failed","unreadable","stale-head-pass"]}),
    );
    let complete =
        json!({"complete": true, "reached": "published", "code": null, "outcome": "completed"});
    for scenario in [
        "pass",
        "pending",
        "missing",
        "failed",
        "unreadable",
        "stale-head-pass",
    ] {
        assert_eq!(measured["table"][scenario], complete, "{scenario}");
    }
    let world = World::at("pass");
    let unobserved = Evidence {
        checks: None,
        ..world.evidence()
    };
    let published = assess(&declared("published"), &unobserved);
    assert!(published.is_complete());
    let verified = assess(&declared("verified"), &unobserved);
    assert_eq!(row(&verified)["code"], json!("checks_unobserved"));
    assert_eq!(row(&verified)["outcome"], json!("failed"));
}

#[test]
fn each_milestone_completes_only_on_its_own_evidence() {
    let world = World::at("pass");
    let full = world.evidence();
    let stages = [
        ("nothing", Evidence::default()),
        (
            "produced",
            Evidence {
                candidate: full.candidate,
                ..Evidence::default()
            },
        ),
        (
            "evaluated",
            Evidence {
                candidate: full.candidate,
                evaluation: full.evaluation,
                ..Evidence::default()
            },
        ),
        (
            "published",
            Evidence {
                checks: None,
                integration: None,
                ..full
            },
        ),
        ("verified", full),
    ];
    let mut table = serde_json::Map::new();
    for (stage, evidence) in &stages {
        let row: Vec<String> = Milestone::ALL
            .into_iter()
            .map(|milestone| {
                let completion = assess(&declared(milestone.as_str()), evidence);
                match completion.is_complete() {
                    true => "complete".to_string(),
                    false => reported(&completion)["reason"]["code"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                }
            })
            .collect();
        table.insert(stage.to_string(), json!(row));
    }
    assert_eq!(
        Value::Object(table),
        json!({
            "nothing": ["not_produced", "not_produced", "not_produced", "not_produced", "not_produced"],
            "produced": ["complete", "not_evaluated", "not_evaluated", "not_evaluated", "not_evaluated"],
            "evaluated": ["complete", "complete", "not_published", "not_published", "not_published"],
            "published": ["complete", "complete", "complete", "checks_unobserved", "checks_unobserved"],
            "verified": ["complete", "complete", "complete", "complete", "awaiting_integration"],
        })
    );
}

#[test]
fn a_rejected_candidate_is_not_a_broken_process() {
    let required = declared("evaluated");
    let mut world = World::at("pass");
    world.verdict = Verdict::Rejected {
        failed: vec!["the draft answers its brief".to_string()],
    };
    let rejected = assess(&required, &world.evidence());
    assert_eq!(row(&rejected)["code"], json!("candidate_rejected"));
    assert_eq!(row(&rejected)["reached"], json!("produced"));
    assert_eq!(
        rejected.outcome(),
        RunOutcome::Rejected {
            findings: vec![fiddle_runtime::core::Published::of(
                "candidate_rejected: the draft answers its brief"
            )]
        }
    );

    world.verdict = Verdict::Unsatisfied;
    let unsatisfied = assess(&required, &world.evidence());
    assert_eq!(row(&unsatisfied)["code"], json!("review_unsatisfied"));
    assert_eq!(row(&unsatisfied)["outcome"], json!("rejected"));

    let mut world = World::at("pass");
    world.binding = binding(&candidate(OTHER_CANDIDATE));
    let unbound = assess(&required, &world.evidence());
    assert_eq!(row(&unbound)["code"], json!("evaluation_unbound"));
    assert_eq!(row(&unbound)["outcome"], json!("failed"));

    let mut world = World::at("pass");
    world.publication.candidate = candidate(OTHER_CANDIDATE);
    let republished = assess(&declared("published"), &world.evidence());
    assert_eq!(row(&republished)["code"], json!("publication_unbound"));
    assert_eq!(row(&republished)["outcome"], json!("failed"));
}

#[test]
fn integration_completes_only_at_the_verified_head() {
    let required = declared("integrated");
    let mut world = World::at("pass");
    let waiting = assess(&required, &world.evidence());
    assert_eq!(
        row(&waiting),
        json!({"complete": false, "reached": "verified", "code": "awaiting_integration", "outcome": "suspended"})
    );
    world.integration = Some(Integration {
        head: object(STALE_HEAD),
    });
    let elsewhere = assess(&required, &world.evidence());
    assert_eq!(row(&elsewhere)["code"], json!("integration_unbound"));
    assert_eq!(row(&elsewhere)["outcome"], json!("failed"));
    world.integration = Some(Integration { head: object(HEAD) });
    let integrated = assess(&required, &world.evidence());
    assert_eq!(
        row(&integrated),
        json!({"complete": true, "reached": "integrated", "code": null, "outcome": "completed"})
    );
    let mut pending = World::at("pending");
    pending.integration = Some(Integration { head: object(HEAD) });
    assert_eq!(
        row(&assess(&required, &pending.evidence()))["code"],
        json!("awaiting_checks")
    );
}

#[test]
fn a_declaration_that_cannot_be_verified_or_waits_for_nothing_refuses() {
    assert_eq!(
        Declared::new(Milestone::Verified, None),
        Err(DeclarationError::Unverifiable(Milestone::Verified))
    );
    assert_eq!(
        Declared::new(Milestone::Integrated, None),
        Err(DeclarationError::Unverifiable(Milestone::Integrated))
    );
    let empty = Verification {
        rules: vec![],
        ..verification()
    };
    assert_eq!(
        Declared::new(Milestone::Verified, Some(empty)),
        Err(DeclarationError::Unverifiable(Milestone::Verified))
    );
    let twice = Verification {
        rules: vec![BUILD.to_string(), TEST.to_string(), BUILD.to_string()],
        ..verification()
    };
    assert_eq!(
        Declared::new(Milestone::Verified, Some(twice)),
        Err(DeclarationError::Duplicate(BUILD.to_string()))
    );
    assert_eq!(
        Declared::new(Milestone::Published, Some(verification())),
        Err(DeclarationError::Unawaited(Milestone::Published))
    );
    assert!(Declared::new(Milestone::Published, None).is_ok());
    assert!(Declared::new(Milestone::Verified, Some(verification())).is_ok());
}

#[test]
fn a_job_that_names_another_head_than_its_run_refuses_the_read() {
    let run = json!({"head_sha": HEAD, "path": WORKFLOW});
    let jobs = json!({"jobs": [passed(BUILD, HEAD), passed(TEST, STALE_HEAD)]});
    let refused = read_workflow_jobs(&run, &jobs).unwrap_err();
    assert!(refused.contains("\"test\""), "{refused}");
    let jobs = json!({"jobs": [passed(BUILD, HEAD), passed(TEST, HEAD)]});
    let read = read_workflow_jobs(&run, &jobs).unwrap();
    assert_eq!(read.len(), 2);
    assert!(read
        .iter()
        .all(|it| it.head == object(HEAD) && it.workflow == WORKFLOW));
    let short = json!({"head_sha": "1111", "path": WORKFLOW});
    assert!(read_workflow_jobs(&short, &jobs).is_err());
    let unnamed = json!({"head_sha": HEAD});
    assert!(read_workflow_jobs(&unnamed, &jobs).is_err());
}
