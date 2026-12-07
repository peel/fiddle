use fiddle_core::AttemptId;
use fiddle_runtime::journal::{model_calls, FileJournal};
use fiddle_runtime::ledger::{
    observed_activation, project, Activation, ActivationOutcome, Artifact, CheckFact, CostEstimate,
    Coverage, Declaration, DeclarationError, DeclaredCheck, DeclaredOutcome, ExportDiagnostic,
    Harness, Name, ObservedRun, OutcomeClass, Projection, ProjectionError, Ref, Subject, Timestamp,
    Trigger, Verdict, WriteBatch,
};
use fiddle_runtime::ledger::{Calls, ModelCall};
use fiddle_runtime::AttemptJournal;
use rig_core::completion::Usage;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const SCHEMA_ID: &str =
    "https://github.com/snowplow-devops/factory/ledger/schema/ledger.schema.json";
const SLUG: &str = "jira-ISP-263";
const PARENT_MODEL: &str = "claude-opus-5";
const CHILD_MODEL: &str = "claude-haiku-5";
const PRICED_USD: f64 = 0.25;
const TOIL: &str = "toil";
const HUMAN: &str = "human";
const VALIDATION: &str = "validation";
const ACCEPTANCE_RULE: &str = "github:snowplow-devops/fiddle:docs/toil-acceptance.md";
const CI_RULE: &str = "github:snowplow-devops/identities:.github/workflows/ci.yml";
const REQUEST: &str = "jira:ISP-263";
const REPOSITORY: &str = "snowplow-devops/identities";

#[test]
fn project_activation_outcomes_and_per_model_usage_once() {
    let measured = exercise(
        json!({"cases":["nonempty-no-change","empty-selection","pending-ci","human-rejection"],"child_calls":[2,3],"estimated_usd":0.1}),
    );
    assert_eq!(measured["no_change_outcome"], json!("done"));
    assert_eq!(measured["empty_outcome"], json!("nothing-to-do"));
    assert_eq!(measured["pending_ci_is_empty"], json!(false));
    assert_eq!(measured["human_outcome"], json!("escalated"));
    assert_eq!(measured["child_runs"], json!(0));
    assert_eq!(measured["model_usage_unique"], json!(true));
    assert_eq!(measured["estimated_cost_in_reported_cost"], json!(false));
    assert_eq!(measured["batches_schema_valid"], json!(true));
    assert_eq!(measured["human_check_failed_rule"], json!(ACCEPTANCE_RULE));
    assert_eq!(measured["estimate_kept_in_report"], json!(0.1));
    assert_eq!(measured["pending_ci_check_records"], json!(0));
    assert_eq!(
        measured["human_entered_queue"],
        json!({"queue": HUMAN, "derived_from": [REQUEST]})
    );
}

fn exercise(input: Value) -> Value {
    let cases: Vec<&str> = input["cases"]
        .as_array()
        .expect("the input lists the cases")
        .iter()
        .map(|case| case.as_str().expect("a case is a name"))
        .collect();
    let child_calls: Vec<u64> = input["child_calls"]
        .as_array()
        .expect("the input lists child call counts")
        .iter()
        .map(|count| count.as_u64().expect("a call count is a number"))
        .collect();
    let estimate = input["estimated_usd"]
        .as_f64()
        .expect("the input names an estimate");

    let declaration = declaration(true);
    let validator = Validator::compile("#/$defs/batch");
    let scratch = tempfile::tempdir().unwrap();

    let mut outcomes = BTreeMap::new();
    let mut run_ids = BTreeSet::new();
    let mut started = 0;
    let mut finished = 0;
    let mut schema_valid = true;
    let mut usage_unique = true;
    let mut estimate_leaked = false;
    let mut kept_estimates = Vec::new();
    let mut human_rule = Value::Null;
    let mut human_entered = Value::Null;
    let mut pending_checks = Value::Null;

    for (index, case) in cases.iter().enumerate() {
        let attempt = AttemptId(format!("01JCASE{index:02}"));
        let calls = if *case == "empty-selection" {
            Vec::new()
        } else {
            journalled_calls(scratch.path(), &attempt, &child_calls, true)
        };
        let activation = activation(case, attempt, calls.clone(), estimate);
        let projection = project(&declaration, &activation)
            .unwrap_or_else(|error| panic!("{case} projects: {error}"));
        let report = serde_json::to_value(&projection).unwrap();
        kept_estimates.push(report["estimated_cost"]["usd"].clone());
        let body = emitted(&projection, case);

        schema_valid &= validator.accepts(&body);
        let parsed: WriteBatch = serde_json::from_value(body.clone())
            .unwrap_or_else(|error| panic!("{case} batch parses back: {error}"));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), body);

        let records = body["records"].as_array().unwrap();
        for record in records {
            run_ids.insert(record["run_id"].as_str().unwrap().to_string());
        }
        started += of_type(records, "run.started").count();
        let finish: Vec<&Value> = of_type(records, "run.finished").collect();
        finished += finish.len();
        let finish = finish.first().copied().unwrap_or(&Value::Null);
        outcomes.insert(case.to_string(), finish["outcome"].clone());

        let lines = finish["usage"].as_array().cloned().unwrap_or_default();
        usage_unique &= folded_once(&lines, &calls);
        estimate_leaked |= estimate_in_reported_cost(&lines, &calls, estimate);

        if *case == "human-rejection" {
            human_rule = states(records, "check_failed")
                .next()
                .map(|record| record["rule"].clone())
                .unwrap_or(Value::Null);
            let entered: Vec<&Value> = states(records, "entered_queue").collect();
            if let [record] = entered.as_slice() {
                human_entered = json!({
                    "queue": record["queue"],
                    "derived_from": record["refs"]["derived_from"],
                });
            }
        }
        if *case == "pending-ci" {
            pending_checks = json!(states(records, "check_passed")
                .chain(states(records, "check_failed"))
                .count());
        }
    }

    let activations = cases.len();
    let complete = started == activations && finished == activations;
    let pending_ci_is_empty = outcomes
        .get("pending-ci")
        .and_then(Value::as_str)
        .map(|outcome| json!(outcome == "nothing-to-do"))
        .unwrap_or(Value::Null);
    let estimate_kept_in_report = if kept_estimates.iter().all(|kept| kept == &kept_estimates[0]) {
        kept_estimates[0].clone()
    } else {
        Value::Null
    };

    json!({
        "no_change_outcome": outcomes["nonempty-no-change"],
        "empty_outcome": outcomes["empty-selection"],
        "pending_ci_is_empty": pending_ci_is_empty,
        "human_outcome": outcomes["human-rejection"],
        "child_runs": if complete { json!(run_ids.len() - activations) } else { Value::Null },
        "model_usage_unique": usage_unique,
        "estimated_cost_in_reported_cost": estimate_leaked,
        "batches_schema_valid": schema_valid,
        "human_check_failed_rule": human_rule,
        "human_entered_queue": human_entered,
        "estimate_kept_in_report": estimate_kept_in_report,
        "pending_ci_check_records": pending_checks,
    })
}

fn folded_once(lines: &[Value], calls: &[ModelCall]) -> bool {
    let mut expected: BTreeMap<&str, [u64; 5]> = BTreeMap::new();
    for call in calls {
        let tokens = call
            .tokens
            .as_ref()
            .expect("every journalled call reported its usage");
        let sums = expected.entry(call.model.as_str()).or_default();
        sums[0] += 1;
        sums[1] += tokens.input;
        sums[2] += tokens.output;
        sums[3] += tokens.cache_read;
        sums[4] += tokens.cache_write;
    }
    let emitted: BTreeMap<&str, [u64; 5]> = lines
        .iter()
        .map(|line| {
            let count = |field: &str| line[field].as_u64().unwrap_or(u64::MAX);
            (
                line["model"].as_str().unwrap_or_default(),
                [
                    count("calls"),
                    count("input_tokens"),
                    count("output_tokens"),
                    count("cache_read_tokens"),
                    count("cache_write_tokens"),
                ],
            )
        })
        .collect();
    emitted.len() == lines.len() && emitted == expected
}

fn estimate_in_reported_cost(lines: &[Value], calls: &[ModelCall], estimate: f64) -> bool {
    lines.iter().any(|line| {
        let model = line["model"].as_str().unwrap_or_default();
        let priced: Vec<f64> = calls
            .iter()
            .filter(|call| call.model == model)
            .map(|call| call.reported_usd)
            .collect::<Option<Vec<f64>>>()
            .unwrap_or_default();
        let provider = (!priced.is_empty()).then(|| priced.iter().sum::<f64>());
        let reported = line["reported_cost"].as_f64();
        reported == Some(estimate) || reported != provider
    })
}

fn of_type<'a>(records: &'a [Value], kind: &'a str) -> impl Iterator<Item = &'a Value> {
    records.iter().filter(move |record| record["type"] == kind)
}

fn states<'a>(records: &'a [Value], kind: &'a str) -> impl Iterator<Item = &'a Value> {
    of_type(records, "state.changed").filter(move |record| record["kind"] == kind)
}

fn emitted(projection: &Projection, case: &str) -> Value {
    let batch = projection
        .batch()
        .unwrap_or_else(|refused| panic!("{case} exports: {refused:?}"));
    serde_json::from_slice(&batch.encode().unwrap()).unwrap()
}

fn name(value: &str) -> Name {
    Name::parse(value).unwrap()
}

fn reference(value: &str) -> Ref {
    Ref::parse(value).unwrap()
}

fn at(value: &str) -> Timestamp {
    Timestamp::parse(value).unwrap()
}

fn declaration(waiting_mapped: bool) -> Declaration {
    let declared = Declaration::new(
        name("identities-toil"),
        Harness::new("fiddle").unwrap(),
        Some(name(TOIL)),
    )
    .map(
        OutcomeClass::Finished,
        DeclaredOutcome::named(name("done")).leaving(name(TOIL)),
    )
    .unwrap()
    .map(
        OutcomeClass::NoChange,
        DeclaredOutcome::named(name("done")).leaving(name(TOIL)),
    )
    .unwrap()
    .map(
        OutcomeClass::NothingSelected,
        DeclaredOutcome::named(name("nothing-to-do")),
    )
    .unwrap()
    .map(
        OutcomeClass::HandedOff,
        DeclaredOutcome::named(name("escalated"))
            .leaving(name(TOIL))
            .entering(name(HUMAN)),
    )
    .unwrap()
    .map(OutcomeClass::Broken, DeclaredOutcome::named(name("failed")))
    .unwrap()
    .check(
        "acceptance",
        DeclaredCheck {
            queue: name(VALIDATION),
            rule: reference(ACCEPTANCE_RULE),
        },
    )
    .unwrap()
    .check(
        "ci",
        DeclaredCheck {
            queue: name(VALIDATION),
            rule: reference(CI_RULE),
        },
    )
    .unwrap();
    if waiting_mapped {
        declared
            .map(
                OutcomeClass::Waiting,
                DeclaredOutcome::named(name("waiting")),
            )
            .unwrap()
    } else {
        declared
    }
}

fn journalled_calls(
    root: &Path,
    attempt: &AttemptId,
    child_calls: &[u64],
    reported: bool,
) -> Vec<ModelCall> {
    let journal = FileJournal::new(root, SLUG, attempt, REQUEST);
    let mut agents = vec![("parent".to_string(), PARENT_MODEL, 1)];
    for (child, count) in child_calls.iter().enumerate() {
        let model = if child % 2 == 0 {
            CHILD_MODEL
        } else {
            PARENT_MODEL
        };
        agents.push((format!("child-{child}"), model, *count));
    }
    let mut turn = 0u64;
    for (agent, model, count) in agents {
        for _ in 0..count {
            turn += 1;
            let usage = if reported || turn != 2 {
                Usage {
                    input_tokens: 1000 * turn,
                    output_tokens: 100 * turn,
                    total_tokens: 1100 * turn,
                    cached_input_tokens: 10 * turn,
                    cache_creation_input_tokens: turn,
                    reasoning_tokens: 7 * turn,
                    ..Usage::new()
                }
            } else {
                Usage::new()
            };
            let priced = (model == PARENT_MODEL).then_some(PRICED_USD);
            journal
                .record_model_call(&ModelCall::observed(&agent, model, &usage, priced))
                .unwrap();
        }
    }
    model_calls(root, SLUG, attempt).unwrap()
}

fn pull_request() -> Artifact {
    Artifact::PullRequest {
        repository: REPOSITORY.to_string(),
        number: 412,
    }
}

fn activation(case: &str, attempt: AttemptId, calls: Vec<ModelCall>, estimate: f64) -> Activation {
    let mut activation = Activation {
        attempt,
        resumes: None,
        trigger: Trigger::Schedule,
        started_at: at("2026-10-16T09:00:00Z"),
        finished_at: at("2026-10-16T09:20:00Z"),
        requests: vec![reference(REQUEST)],
        outcome: ActivationOutcome::Finished,
        produced: Vec::new(),
        checks: Vec::new(),
        calls,
        estimate: Some(CostEstimate {
            usd: estimate,
            price_revision: "prices-2026-10-01".to_string(),
        }),
    };
    match case {
        "nonempty-no-change" => {
            activation.outcome = ActivationOutcome::NoChange {
                reason: "the dependency is already at the fixed version".to_string(),
            };
        }
        "empty-selection" => {
            activation.requests = Vec::new();
            activation.outcome = ActivationOutcome::NothingSelected;
        }
        "pending-ci" => {
            activation.outcome = ActivationOutcome::Waiting {
                reason: "required checks are pending".to_string(),
            };
            activation.produced = vec![pull_request()];
            activation.checks = vec![CheckFact {
                check: "ci".to_string(),
                verdict: Verdict::Pending,
                subject: Subject::Artifact(pull_request()),
            }];
        }
        "human-rejection" => {
            activation.outcome = ActivationOutcome::HandedOff {
                reason: "independent acceptance rejected the candidate".to_string(),
            };
            activation.checks = vec![CheckFact {
                check: "acceptance".to_string(),
                verdict: Verdict::Failed,
                subject: Subject::Request,
            }];
        }
        other => panic!("no case {other}"),
    }
    activation
}

fn activation_with(case: &str, calls: Vec<ModelCall>) -> Activation {
    activation(case, AttemptId("01JCONTROL".to_string()), calls, 0.1)
}

#[test]
fn nothing_to_do_is_reserved_for_a_run_that_selected_no_work() {
    for class in [
        OutcomeClass::Finished,
        OutcomeClass::NoChange,
        OutcomeClass::Waiting,
        OutcomeClass::HandedOff,
        OutcomeClass::Broken,
    ] {
        let refused = Declaration::new(
            name("identities-toil"),
            Harness::new("fiddle").unwrap(),
            None,
        )
        .map(class, DeclaredOutcome::named(name("nothing-to-do")))
        .unwrap_err();
        assert_eq!(
            refused,
            DeclarationError::ReservedOutcome { class },
            "{class} must not read as an empty queue"
        );
    }
    let empty = Declaration::new(
        name("identities-toil"),
        Harness::new("fiddle").unwrap(),
        None,
    )
    .map(
        OutcomeClass::NothingSelected,
        DeclaredOutcome::named(name("nothing-to-do")),
    );
    assert!(empty.is_ok(), "the empty run keeps its reserved name");
    let renamed = Declaration::new(
        name("identities-toil"),
        Harness::new("fiddle").unwrap(),
        None,
    )
    .map(
        OutcomeClass::NothingSelected,
        DeclaredOutcome::named(name("done")),
    )
    .unwrap_err();
    assert!(
        matches!(renamed, DeclarationError::EmptyRunRenamed { .. }),
        "got {renamed:?}"
    );
}

#[test]
fn an_unmapped_outcome_diagnoses_export_and_keeps_the_report() {
    let scratch = tempfile::tempdir().unwrap();
    let attempt = AttemptId("01JCONTROL".to_string());
    let calls = journalled_calls(scratch.path(), &attempt, &[2, 3], true);

    let unmapped = project(
        &declaration(false),
        &activation_with("pending-ci", calls.clone()),
    )
    .unwrap();
    let refused = unmapped.batch().unwrap_err();
    assert_eq!(
        refused,
        [ExportDiagnostic::UnmappedOutcome {
            class: OutcomeClass::Waiting
        }]
    );
    let report = serde_json::to_value(&unmapped).unwrap();
    assert_eq!(report["outcome"]["class"], json!("waiting"));
    assert_eq!(report["outcome"]["ledger_outcome"], Value::Null);
    assert_eq!(report["export"]["status"], json!("refused"));
    assert_eq!(report["schema"], json!("fiddle.activation.v2"));

    let mapped = project(&declaration(true), &activation_with("pending-ci", calls)).unwrap();
    assert!(mapped.batch().is_ok(), "{:?}", mapped.batch().err());
}

#[test]
fn an_undeclared_check_diagnoses_export_instead_of_inventing_a_rule() {
    let mut activation = activation_with("human-rejection", Vec::new());
    activation.checks[0].check = "style".to_string();
    let projection = project(&declaration(true), &activation).unwrap();
    assert_eq!(
        projection.batch().unwrap_err(),
        [ExportDiagnostic::UnmappedCheck {
            check: "style".to_string()
        }]
    );

    let declared = project(
        &declaration(true),
        &activation_with("human-rejection", Vec::new()),
    )
    .unwrap();
    assert!(declared.batch().is_ok(), "{:?}", declared.batch().err());
}

#[test]
fn missing_usage_stays_explicit_and_refuses_a_ledger_total() {
    let scratch = tempfile::tempdir().unwrap();
    let attempt = AttemptId("01JCONTROL".to_string());
    let calls = journalled_calls(scratch.path(), &attempt, &[2, 3], false);
    assert_eq!(
        calls.iter().filter(|call| call.tokens.is_none()).count(),
        1,
        "the journal keeps the one call whose usage the provider did not report"
    );

    let projection = project(
        &declaration(true),
        &activation_with("nonempty-no-change", calls),
    )
    .unwrap();
    let report = serde_json::to_value(&projection).unwrap();
    let child = report["usage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|line| line["model"] == CHILD_MODEL)
        .unwrap();
    assert_eq!(child["unreported_calls"], json!(1));
    assert_eq!(child["calls"], json!(2));
    assert_eq!(
        projection.batch().unwrap_err(),
        [ExportDiagnostic::UsageUnreported {
            run_id: projection.run_id().as_str().to_string(),
            model: CHILD_MODEL.to_string(),
            unreported: 1,
            calls: 2,
        }]
    );
    let message = projection.batch().unwrap_err()[0].to_string();
    assert!(
        message.contains(projection.run_id().as_str()) && message.contains(CHILD_MODEL),
        "the diagnostic names the run and the model: {message}"
    );

    let complete = journalled_calls(
        scratch.path(),
        &AttemptId("01JCOMPLETE".to_string()),
        &[2, 3],
        true,
    );
    let projection = project(
        &declaration(true),
        &activation_with("nonempty-no-change", complete),
    )
    .unwrap();
    assert!(projection.batch().is_ok(), "{:?}", projection.batch().err());
}

#[test]
fn a_journal_that_no_longer_exists_is_not_read_as_no_usage() {
    let scratch = tempfile::tempdir().unwrap();
    let attempt = AttemptId("01JGONE".to_string());
    let journal = FileJournal::new(scratch.path(), SLUG, &attempt, REQUEST);
    journal
        .record_model_call(&ModelCall::observed(
            "parent",
            PARENT_MODEL,
            &Usage {
                input_tokens: 1,
                ..Usage::new()
            },
            None,
        ))
        .unwrap();
    assert_eq!(
        model_calls(scratch.path(), SLUG, &attempt).unwrap().len(),
        1
    );

    journal.supersede();
    assert!(model_calls(scratch.path(), SLUG, &attempt).is_err());
}

#[test]
fn a_replayed_projection_is_byte_identical_and_a_resume_is_a_linked_activation() {
    let scratch = tempfile::tempdir().unwrap();
    let first = AttemptId("01JFIRST".to_string());
    let calls = journalled_calls(scratch.path(), &first, &[2, 3], true);
    let original = activation("human-rejection", first.clone(), calls.clone(), 0.1);

    let once = project(&declaration(true), &original).unwrap();
    let twice = project(&declaration(true), &original).unwrap();
    assert_eq!(
        once.batch().unwrap().encode().unwrap(),
        twice.batch().unwrap().encode().unwrap()
    );

    let mut resumed = activation(
        "human-rejection",
        AttemptId("01JSECOND".to_string()),
        calls,
        0.1,
    );
    resumed.resumes = Some(first);
    let after = project(&declaration(true), &resumed).unwrap();
    assert_ne!(after.run_id(), once.run_id());

    let body = emitted(&after, "resumed");
    let records = body["records"].as_array().unwrap();
    let ids: BTreeSet<&str> = records.iter().map(|r| r["id"].as_str().unwrap()).collect();
    let earlier = emitted(&once, "first");
    let earlier_ids: BTreeSet<&str> = earlier["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert!(
        ids.is_disjoint(&earlier_ids),
        "a resume mints its own record ids"
    );

    let link = format!("fiddle-run:{}", once.run_id().as_str());
    let states: Vec<&Value> = of_type(records, "state.changed").collect();
    assert!(!states.is_empty());
    for state in states {
        assert!(
            state["refs"]["derived_from"]
                .as_array()
                .unwrap()
                .contains(&json!(link)),
            "{state}"
        );
    }
    let report = serde_json::to_value(&after).unwrap();
    assert_eq!(report["resumes"]["run_id"], json!(once.run_id().as_str()));
}

#[test]
fn a_produced_artifact_is_an_external_ref_and_a_local_commit_is_refused() {
    let mut finished = activation_with("nonempty-no-change", Vec::new());
    finished.outcome = ActivationOutcome::Finished;
    finished.produced = vec![
        pull_request(),
        Artifact::Commit {
            repository: REPOSITORY.to_string(),
            sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
        },
    ];
    let projection = project(&declaration(true), &finished).unwrap();
    let body = emitted(&projection, "finished");
    let left = states(body["records"].as_array().unwrap(), "left_queue")
        .next()
        .cloned()
        .unwrap();
    assert_eq!(
        left["refs"]["produced"],
        json!([
            "github:snowplow-devops/identities#412",
            "github:snowplow-devops/identities@0123456789abcdef0123456789abcdef01234567"
        ])
    );

    finished.produced = vec![Artifact::Commit {
        repository: REPOSITORY.to_string(),
        sha: "HEAD".to_string(),
    }];
    let projection = project(&declaration(true), &finished).unwrap();
    let refused = projection.batch().unwrap_err();
    assert!(
        matches!(refused, [ExportDiagnostic::Artifact { reason, .. }] if reason.contains("full lowercase sha")),
        "got {refused:?}"
    );
}

struct Validator {
    schemas: boon::Schemas,
    index: boon::SchemaIndex,
}

impl Validator {
    fn compile(pointer: &str) -> Self {
        let text = std::fs::read_to_string(ledger_dir().join("ledger.schema.json")).unwrap();
        let schema: Value = serde_json::from_str(&text).unwrap();
        let mut schemas = boon::Schemas::new();
        let mut compiler = boon::Compiler::new();
        compiler.enable_format_assertions();
        compiler
            .add_resource(SCHEMA_ID, schema)
            .expect("the pinned schema loads");
        let index = compiler
            .compile(&format!("{SCHEMA_ID}{pointer}"), &mut schemas)
            .unwrap_or_else(|error| panic!("{pointer} compiles: {error:#}"));
        Validator { schemas, index }
    }

    fn accepts(&self, doc: &Value) -> bool {
        self.schemas.validate(doc, self.index).is_ok()
    }
}

fn ledger_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/ledger")
}

fn priced_calls(root: &Path, attempt: &AttemptId, prices: [Option<f64>; 2]) -> Vec<ModelCall> {
    let journal = FileJournal::new(root, SLUG, attempt, REQUEST);
    for (turn, priced) in prices.into_iter().enumerate() {
        let turn = turn as u64 + 1;
        let usage = Usage {
            input_tokens: 1000 * turn,
            output_tokens: 100 * turn,
            total_tokens: 1100 * turn,
            ..Usage::new()
        };
        journal
            .record_model_call(&ModelCall::observed("parent", PARENT_MODEL, &usage, priced))
            .unwrap();
    }
    model_calls(root, SLUG, attempt).unwrap()
}

#[test]
fn a_partly_priced_model_reports_no_cost_to_the_ledger_and_says_so_in_the_report() {
    let scratch = tempfile::tempdir().unwrap();
    let measure = |attempt: &str, prices: [Option<f64>; 2]| {
        let calls = priced_calls(scratch.path(), &AttemptId(attempt.to_string()), prices);
        assert!(calls.iter().all(|call| call.tokens.is_some()));
        let projection = project(
            &declaration(true),
            &activation_with("nonempty-no-change", calls),
        )
        .unwrap();
        let body = emitted(&projection, attempt);
        let line = of_type(body["records"].as_array().unwrap(), "run.finished")
            .next()
            .unwrap()["usage"][0]
            .clone();
        let report = serde_json::to_value(&projection).unwrap();
        (line, report)
    };

    let (line, report) = measure("01JPARTLY", [Some(PRICED_USD), None]);
    assert_eq!(line["model"], json!(PARENT_MODEL));
    assert_eq!(line["calls"], json!(2));
    assert_eq!(line["reported_cost"], Value::Null, "{line}");
    assert_eq!(report["usage"][0]["reported_cost"], json!("partial"));
    assert_eq!(report["usage"][0]["unpriced_calls"], json!(1));
    assert_eq!(report["estimated_cost"]["usd"], json!(0.1));
    assert_eq!(
        report["usage"][0]["reported_cost"],
        serde_json::to_value(Coverage::Partial).unwrap()
    );

    let (line, report) = measure("01JPRICED", [Some(PRICED_USD), Some(PRICED_USD)]);
    assert_eq!(line["reported_cost"], json!(2.0 * PRICED_USD), "{line}");
    assert_eq!(report["usage"][0]["reported_cost"], json!("complete"));

    let (line, report) = measure("01JUNPRICED", [None, None]);
    assert_eq!(line["reported_cost"], Value::Null, "{line}");
    assert_eq!(report["usage"][0]["reported_cost"], json!("absent"));
    assert_eq!(report["estimated_cost"]["usd"], json!(0.1));
}

fn broken_declaration(leaving: bool) -> Declaration {
    let failed = DeclaredOutcome::named(name("failed"));
    Declaration::new(
        name("identities-toil"),
        Harness::new("fiddle").unwrap(),
        Some(name(TOIL)),
    )
    .map(
        OutcomeClass::Broken,
        if leaving {
            failed.leaving(name(TOIL))
        } else {
            failed
        },
    )
    .unwrap()
}

#[test]
fn a_broken_run_exports_failed_whether_or_not_it_selected_work() {
    for leaving in [false, true] {
        for request in [vec![reference(REQUEST)], Vec::new()] {
            let mut broken = activation_with("nonempty-no-change", Vec::new());
            broken.outcome = ActivationOutcome::Broken {
                error: "the worker exited before it reported".to_string(),
            };
            broken.requests = request.clone();
            let projection =
                project(&broken_declaration(leaving), &broken).unwrap_or_else(|error| {
                    panic!("a broken run with request {request:?} projects: {error}")
                });
            let report = serde_json::to_value(&projection).unwrap();
            assert_eq!(report["outcome"]["class"], json!("broken"));
            assert_eq!(report["outcome"]["ledger_outcome"], json!("failed"));
            let body = emitted(&projection, "broken");
            let records = body["records"].as_array().unwrap();
            let finish: Vec<&Value> = of_type(records, "run.finished").collect();
            assert_eq!(finish.len(), 1);
            assert_eq!(finish[0]["outcome"], json!("failed"));
            assert_eq!(of_type(records, "run.started").count(), 1);
            let moved: Vec<&Value> = states(records, "left_queue").collect();
            let expected = usize::from(leaving && !request.is_empty());
            assert_eq!(
                moved.len(),
                expected,
                "leaving {leaving}, request {request:?}: {body}"
            );
        }
    }
}

#[test]
fn an_unexportable_artifact_refuses_the_export_and_keeps_the_report() {
    let mut finished = activation_with("nonempty-no-change", Vec::new());
    finished.outcome = ActivationOutcome::Finished;
    finished.produced = vec![
        pull_request(),
        Artifact::Commit {
            repository: REPOSITORY.to_string(),
            sha: "HEAD".to_string(),
        },
    ];
    let projection = project(&declaration(true), &finished)
        .unwrap_or_else(|error| panic!("the report survives a bad artifact ref: {error}"));
    let report = serde_json::to_value(&projection).unwrap();
    assert_eq!(report["outcome"]["class"], json!("finished"));
    assert_eq!(report["outcome"]["ledger_outcome"], json!("done"));
    assert_eq!(report["export"]["status"], json!("refused"));
    let refused = projection.batch().unwrap_err();
    assert!(
        matches!(refused, [ExportDiagnostic::Artifact { reason, .. }] if reason.contains("full lowercase sha")),
        "{refused:?}"
    );
    assert_eq!(
        report["produced"],
        json!([
            {"kind": "pull_request", "repository": REPOSITORY, "number": 412, "reference": "github:snowplow-devops/identities#412"},
            {"kind": "commit", "repository": REPOSITORY, "sha": "HEAD", "reference": null}
        ])
    );

    let mut checked = activation_with("pending-ci", Vec::new());
    checked.checks[0].subject = Subject::Artifact(Artifact::PullRequest {
        repository: "not a repository".to_string(),
        number: 1,
    });
    let projection = project(&declaration(true), &checked)
        .unwrap_or_else(|error| panic!("the report survives a bad check subject: {error}"));
    let report = serde_json::to_value(&projection).unwrap();
    assert_eq!(report["checks"][0]["verdict"], json!("pending"));
    assert_eq!(report["checks"][0]["subject"], Value::Null);
    assert_eq!(
        report["checks"][0]["artifact"]["repository"],
        json!("not a repository")
    );
    assert_eq!(report["export"]["status"], json!("refused"));
    assert!(
        matches!(projection.batch().unwrap_err(), [ExportDiagnostic::Artifact { reason, .. }] if reason.contains("owner/name")),
        "{:?}",
        projection.batch().err()
    );
}

#[test]
fn a_usage_overflow_refuses_the_export_and_keeps_the_report() {
    let huge = ModelCall {
        agent: "parent".to_string(),
        model: PARENT_MODEL.to_string(),
        tokens: Some(fiddle_runtime::journal::CallTokens {
            input: u64::MAX,
            output: 1,
            ..Default::default()
        }),
        reported_usd: None,
    };
    let projection = project(
        &declaration(true),
        &activation_with("nonempty-no-change", vec![huge.clone(), huge]),
    )
    .unwrap_or_else(|error| panic!("the report survives a usage overflow: {error}"));
    let report = serde_json::to_value(&projection).unwrap();
    assert_eq!(report["outcome"]["class"], json!("no_change"));
    assert_eq!(report["usage"][0]["calls"], json!(2));
    assert_eq!(report["usage"][0]["output_tokens"], json!(2));
    assert_eq!(report["export"]["status"], json!("refused"));
    assert_eq!(report["usage"][0]["overflowed"], json!(["input_tokens"]));
    assert_eq!(
        projection.batch().unwrap_err(),
        [ExportDiagnostic::UsageOverflow {
            run_id: projection.run_id().as_str().to_string(),
            model: PARENT_MODEL.to_string(),
            field: "input_tokens",
        }]
    );
}

#[test]
fn a_repeated_check_fact_is_one_record_and_a_contradicting_one_refuses_export() {
    let mut repeated = activation_with("human-rejection", Vec::new());
    repeated.checks.push(repeated.checks[0].clone());
    let projection = project(&declaration(true), &repeated).unwrap();
    let report = serde_json::to_value(&projection).unwrap();
    assert_eq!(report["checks"].as_array().unwrap().len(), 1, "{report}");
    let body = emitted(&projection, "repeated");
    let records = body["records"].as_array().unwrap();
    assert_eq!(states(records, "check_failed").count(), 1, "{body}");
    let ids: BTreeSet<&str> = records.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), records.len(), "record ids are unique in a batch");

    let mut contradicted = activation_with("human-rejection", Vec::new());
    let mut passed = contradicted.checks[0].clone();
    passed.verdict = Verdict::Passed;
    contradicted.checks.push(passed);
    let projection = project(&declaration(true), &contradicted).unwrap();
    assert_eq!(
        projection.batch().unwrap_err(),
        [ExportDiagnostic::ConflictingCheck {
            check: "acceptance".to_string(),
            subject: REQUEST.to_string(),
            first: Verdict::Failed,
            second: Verdict::Passed,
        }]
    );
    let report = serde_json::to_value(&projection).unwrap();
    assert_eq!(report["checks"].as_array().unwrap().len(), 2, "{report}");
    assert_eq!(report["export"]["status"], json!("refused"));
}

#[test]
fn a_model_call_is_a_ledger_type() {
    let usage = Usage {
        input_tokens: 3,
        output_tokens: 2,
        total_tokens: 5,
        cached_input_tokens: 1,
        ..Usage::new()
    };
    let call = ModelCall::observed("agent", "a-model", &usage, None);
    assert_eq!(call.tokens.as_ref().map(|tokens| tokens.input), Some(3));
}

#[test]
fn a_call_log_names_its_agent_and_its_model() {
    assert!(Calls::new("toil", "a-model").is_some());
    assert!(Calls::new("", "a-model").is_none());
    assert!(Calls::new("toil", "").is_none());
}

const ONE_REQUEST_BATCH: &str = "{\"records\":[{\"type\":\"run.started\",\"id\":\"1b341618-0182-8ac3-986d-4c2699d9707d\",\"actor\":\"identities-toil\",\"run_id\":\"e14cf731-b98d-89f8-879f-cc97e98fb108\",\"occurred_at\":\"2026-10-16T09:00:00Z\",\"harness\":\"fiddle\",\"queue\":\"toil\",\"trigger\":\"schedule\"},{\"type\":\"state.changed\",\"id\":\"08947a53-8514-8f41-9463-5e94fe244004\",\"run_id\":\"e14cf731-b98d-89f8-879f-cc97e98fb108\",\"occurred_at\":\"2026-10-16T09:20:00Z\",\"kind\":\"left_queue\",\"queue\":\"toil\",\"refs\":{\"derived_from\":[\"jira:ISP-263\"]}},{\"type\":\"state.changed\",\"id\":\"09ec99df-7e5a-86cc-98b8-5b0e82442335\",\"run_id\":\"e14cf731-b98d-89f8-879f-cc97e98fb108\",\"occurred_at\":\"2026-10-16T09:20:00Z\",\"kind\":\"entered_queue\",\"queue\":\"human\",\"refs\":{\"derived_from\":[\"jira:ISP-263\"]}},{\"type\":\"state.changed\",\"id\":\"d737147a-c6e6-8e20-9c7f-8fec4c44121e\",\"run_id\":\"e14cf731-b98d-89f8-879f-cc97e98fb108\",\"occurred_at\":\"2026-10-16T09:20:00Z\",\"kind\":\"check_failed\",\"queue\":\"validation\",\"rule\":\"github:snowplow-devops/fiddle:docs/toil-acceptance.md\",\"refs\":{\"derived_from\":[\"jira:ISP-263\"]}},{\"type\":\"run.finished\",\"id\":\"26e67189-7b3c-8618-89cb-b48524631936\",\"actor\":\"identities-toil\",\"run_id\":\"e14cf731-b98d-89f8-879f-cc97e98fb108\",\"occurred_at\":\"2026-10-16T09:20:00Z\",\"outcome\":\"escalated\",\"usage\":[]}]}";

#[test]
fn a_batch_that_names_one_request_keeps_its_bytes() {
    let rejected = activation(
        "human-rejection",
        AttemptId("01JPINNED".to_string()),
        Vec::new(),
        0.1,
    );
    let projection = project(&declaration(true), &rejected).unwrap();
    let encoded = String::from_utf8(projection.batch().unwrap().encode().unwrap()).unwrap();
    assert_eq!(encoded, ONE_REQUEST_BATCH);
}

fn observed(requests: Option<&[String]>) -> Result<Activation, ProjectionError> {
    observed_activation(&ObservedRun {
        attempt: AttemptId("01JOBSERVED".to_string()),
        reference: "cve",
        requests,
        outcome: &fiddle_core::RunOutcome::Completed,
        calls: &[],
        trigger: Trigger::Schedule,
        started: std::time::UNIX_EPOCH,
        finished: std::time::UNIX_EPOCH,
    })
}

#[test]
fn a_run_that_names_its_requests_derives_every_state_change_from_all_of_them() {
    let named = [
        "advisory:CVE-2026-1111".to_string(),
        "advisory:GHSA-2222-3333-4444".to_string(),
    ];
    let mut finished = observed(Some(&named)).unwrap();
    finished.checks = vec![CheckFact {
        check: "acceptance".to_string(),
        verdict: Verdict::Failed,
        subject: Subject::Request,
    }];
    let projection = project(&declaration(true), &finished).unwrap();
    let body = emitted(&projection, "named");
    let records = body["records"].as_array().unwrap();
    let left: Vec<&Value> = states(records, "left_queue").collect();
    assert_eq!(left.len(), 1, "{body}");
    assert_eq!(left[0]["refs"]["derived_from"], json!(named), "{body}");
    let failed: Vec<&Value> = states(records, "check_failed").collect();
    assert_eq!(
        failed
            .iter()
            .map(|record| record["refs"]["derived_from"].clone())
            .collect::<Vec<_>>(),
        vec![json!([named[0]]), json!([named[1]])],
        "{body}"
    );
    let report = serde_json::to_value(&projection).unwrap();
    assert_eq!(report["requests"], json!(named));

    let unnamed = observed(None).unwrap();
    assert!(
        unnamed.requests.is_empty(),
        "the reference cve is not a ref"
    );
    assert!(matches!(
        project(&declaration(true), &unnamed),
        Err(ProjectionError::RequestMissing { .. })
    ));
}

#[test]
fn a_request_that_is_not_a_ledger_ref_refuses_the_activation_and_names_it() {
    let long = format!("advisory:{}", "X".repeat(300));
    for bad in [
        "advisory:CVE-2026\n1111".to_string(),
        long,
        "CVE-2026-1111".to_string(),
    ] {
        let named = ["advisory:CVE-2026-1111".to_string(), bad.clone()];
        match observed(Some(&named)) {
            Err(ProjectionError::RequestUnnamed { request, .. }) => assert_eq!(request, bad),
            other => panic!("{bad:?} is refused by name, got {other:?}"),
        }
    }
    assert!(observed(Some(&["advisory:CVE-2026-1111".to_string()])).is_ok());
}

#[test]
fn an_undeclared_check_is_diagnosed_once_for_each_fact_it_is_not_already_reported_for() {
    let undeclared = |subject: Subject| CheckFact {
        check: "lint".to_string(),
        verdict: Verdict::Failed,
        subject,
    };
    let count = |activation: &Activation| {
        let projection = project(&declaration(true), activation).unwrap();
        projection
            .batch()
            .unwrap_err()
            .iter()
            .filter(|diagnostic| matches!(diagnostic, ExportDiagnostic::UnmappedCheck { check } if check == "lint"))
            .count()
    };
    let mut repeated = activation_with("nonempty-no-change", Vec::new());
    repeated.checks = vec![undeclared(Subject::Request), undeclared(Subject::Request)];
    assert_eq!(count(&repeated), 1, "a repeated fact is one fact");

    let named = [
        "advisory:CVE-2026-1111".to_string(),
        "advisory:GHSA-2222-3333-4444".to_string(),
    ];
    let mut grouped = observed(Some(&named)).unwrap();
    grouped.checks = vec![undeclared(Subject::Request)];
    assert_eq!(count(&grouped), 1, "one fact over two requests is one fact");

    let mut two = activation_with("nonempty-no-change", Vec::new());
    two.checks = vec![
        undeclared(Subject::Request),
        undeclared(Subject::Artifact(pull_request())),
    ];
    assert_eq!(count(&two), 2, "two facts on two subjects are two");
}
