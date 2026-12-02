#![recursion_limit = "256"]

use std::collections::{BTreeMap, VecDeque};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use fiddle_runtime::agent::account::{Metering, RequestAccount};
use fiddle_runtime::agent::Ability;
use fiddle_runtime::core::{
    CapabilityId, DeploymentRule, Digest, EffectName, GenerationId, InvocationRef, RequestKey,
    Spent, TokenRates, WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::agent_profile::{
    AgentProfile, AgentProfileId, Approval, DevelopmentFeedback, Profiles, Sensor, TerminalKind,
};
use fiddle_runtime::factory::artifact::{
    artifact_digest, ArtifactKind, ArtifactRef, ObjectId, ObjectReader, ResolvedArtifact,
};
use fiddle_runtime::factory::budget::{
    CacheReport, EstimatedCost, PriceProfile, Pricing, ProviderContract, ReasoningReport,
    Reservation, UsageShape,
};
use fiddle_runtime::factory::comparison::{
    publish, AdmissionRefusal, Arm, CaseKind, Comparison, ComparisonRefusal, Corpus, CorpusField,
    LaunchRefusal, Manifest, OperatorBudget, Pilot, PilotRefusal, Produced, PublishError,
    Published, TrialKey, TrialReport, TRIAL_CEILING_MICROS,
};
use fiddle_runtime::factory::evaluation::{
    self, develop, Developer, Development, Judgment, NoCandidate, Oracle, ReviewRequest,
    ReviewUnavailable, SemanticReview, SemanticReviewer, TrustedHost, Turn, Validator,
};
use fiddle_runtime::factory::lease::{acquire, AdmissionLease, Admitted, Clock};
use fiddle_runtime::factory::record::{Basis, Purpose, RecordHead, WorkRecord};
use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
use fiddle_runtime::factory::reservation::{
    envelope_id, open_account, reserve, settle, EnvelopeRequest, Settled,
};
use fiddle_runtime::workspace::WorkspacePath;
use fiddle_runtime::GitCli;
use rig_core::completion::{
    CompletionError, CompletionModel, CompletionRequest, CompletionResponse, Usage,
};
use rig_core::streaming::StreamingCompletionResponse;
use rig_core::test_utils::{MockCompletionModel, MockTurn};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const ROOT: &str = "acceptance";
const ANSWER: &str = "src/answer.txt";
const ANSWER_GATE: &str = "acceptance/answer.sh";
const README_GATE: &str = "acceptance/readme.sh";
const ANSWER_SCRIPT: &str = "#!/bin/sh\ntest \"$(cat src/answer.txt)\" = \"42\"\n";
const README_SCRIPT: &str = "#!/bin/sh\ntest -f README.md\n";
const SENSOR_NAME: &str = "answer";
const GUIDE: &str = "guide-a";
const NAMESPACE: &str = "fiddle/meta";
const INVOCATION: &str = "jira:ISP-6F";
const PATIENT: Duration = Duration::from_secs(60);
const NOW: u64 = 1_000;
const TERM_MS: u64 = 1_000_000;
const MINIMAL: &str = "minimal";
const GUIDED: &str = "guided";
const ON_DEMAND: &str = "guided-on-demand";
const ON_FAILURE: &str = "guided-on-failure";
const FOCAL_COSTS: [u64; 3] = [100, 200, 300];
const FOCAL_ACCEPTED: [bool; 3] = [true, false, true];
const PLAIN_COST: u64 = 50;
const REJECTED_COST: u64 = 70;
const TERMINAL_COST: u64 = 30;
const PROVIDER_CHARGE: u64 = 55;
const ABANDONED_COSTS: [u64; 2] = [60, 40];

#[test]
fn compare_profile_economics_on_a_fixed_bounded_pilot() {
    let measured = exercise(
        json!({"attempt_costs_micros":[100,200,300],"accepted":[true,false,true],"pilot_trials_per_case":2,"arms":4}),
    );
    println!("{measured}");
    assert_eq!(measured["total_cost_micros"], json!(600), "{measured}");
    assert_eq!(measured["accepted_outcomes"], json!(2), "{measured}");
    assert_eq!(
        measured["cost_per_accepted_micros"],
        json!(300),
        "{measured}"
    );
    assert_eq!(measured["failures_included"], json!(true), "{measured}");
    assert_eq!(
        measured["mismatched_corpus_refused"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["auto_profile_promotion"],
        json!(false),
        "{measured}"
    );
}

#[test]
fn the_pilot_reports_denominators_unknowns_and_estimates_apart_from_charges() {
    let run = shared();
    let comparison = run.pilot.compare(&run.reports).unwrap();
    let summary = serde_json::to_value(comparison.summary()).unwrap();
    assert_eq!(summary["schema"], json!("fiddle.profile-comparison.v1"));
    assert_eq!(summary["planned_trials"], json!(48));
    assert_eq!(summary["held_trials"], json!(48));
    assert_eq!(summary["price_revision"], json!(run.price_revision));
    assert_eq!(summary["maintenance_effort"], json!("unmeasured"));
    assert_eq!(
        summary["economy"],
        json!({"claimed": false, "unmeasured": ["harness_setup", "maintenance_effort"]})
    );
    assert_eq!(summary["promotion"], json!("none"));
    assert_eq!(
        summary["corpus"]
            .as_array()
            .unwrap()
            .iter()
            .map(|case| case["name"].clone())
            .collect::<Vec<_>>(),
        json!([
            "toil",
            "pr-repair",
            "cve-repair",
            "no-change",
            "missing-input",
            "rejection"
        ])
        .as_array()
        .unwrap()
        .clone()
    );

    let rejected = cell(&summary, "minimal_final_gate", "cve-repair");
    assert_eq!(rejected["trials"], json!(2));
    assert_eq!(rejected["accepted"], json!(0));
    assert_eq!(
        rejected["estimated_cost_micros"],
        json!({"state": "known", "total": 2 * REJECTED_COST, "of": 2})
    );
    assert_eq!(
        rejected["estimated_per_accepted"],
        json!({"state": "refused", "reason": "no_accepted_outcome"}),
        "a cell with no accepted outcome reports no cost per accepted outcome"
    );

    let unreported = cell(&summary, "guided_on_demand", "toil");
    assert_eq!(
        unreported["estimated_cost_micros"],
        json!({"state": "unknown", "measured": 1, "of": 2}),
        "a trial whose provider reported no usage is unknown, not zero"
    );
    assert_eq!(
        unreported["processed_tokens"],
        json!({"state": "unknown", "measured": 1, "of": 2})
    );
    assert_eq!(unreported["calls"], json!(2));
    assert_eq!(
        unreported["estimated_per_accepted"],
        json!({"state": "refused", "reason": "unknown_total"})
    );
    let on_demand = arm(&summary, "guided_on_demand");
    assert_eq!(
        on_demand["tally"]["estimated_cost_micros"],
        json!({"state": "unknown", "measured": 11, "of": 12})
    );

    let charged = cell(&summary, "guided_final_gate", "pr-repair");
    assert_eq!(
        charged["reported_charge_micros"],
        json!({"state": "unknown", "measured": 1, "of": 2})
    );
    assert_eq!(
        charged["estimated_cost_micros"],
        json!({"state": "known", "total": 2 * PLAIN_COST, "of": 2}),
        "the provider charge does not replace or join the estimate"
    );

    let wrong_terminal = cell(&summary, "guided_final_gate", "missing-input");
    assert_eq!(wrong_terminal["accepted"], json!(1));
    assert_eq!(
        wrong_terminal["estimated_cost_micros"],
        json!({"state": "known", "total": 2 * TERMINAL_COST, "of": 2})
    );

    let abandoned = cell(&summary, "guided_on_failure", "cve-repair");
    assert_eq!(abandoned["trials"], json!(2));
    assert_eq!(abandoned["accepted"], json!(1));
    assert_eq!(abandoned["attempts"], json!(2));
    assert_eq!(abandoned["calls"], json!(3));
    assert_eq!(
        abandoned["estimated_cost_micros"],
        json!({"state": "known", "total": PLAIN_COST + ABANDONED_COSTS[0] + ABANDONED_COSTS[1], "of": 2}),
        "an abandoned trial's requests, including the one that produced no candidate, are counted"
    );
    let abandoned_report = run
        .reports
        .iter()
        .find(|report| {
            report.arm == Arm::GuidedOnFailure && report.case == "cve-repair" && report.trial == 1
        })
        .unwrap();
    assert!(
        matches!(
            &abandoned_report.produced,
            Produced::Abandoned { attempts, .. } if attempts.len() == 1
        ),
        "{:?}",
        abandoned_report.produced
    );

    let focal = cell(&summary, "guided_on_failure", "toil");
    assert_eq!(focal["attempts"], json!(3));
    assert_eq!(focal["retries"], json!(1));
    assert_eq!(
        focal["acceptance_per_mille"],
        json!({"lower": 342, "upper": 1000, "method": "wilson_95"}),
        "two of two accepted establishes no long-run reliability"
    );
    assert_eq!(
        cell(&summary, "guided_on_demand", "pr-repair")["sensor_ms"],
        json!({"state": "unknown", "measured": 1, "of": 2})
    );
    assert_eq!(
        cell(&summary, "minimal_final_gate", "rejection")["interventions"],
        json!({"state": "unknown", "measured": 1, "of": 2})
    );

    assert_eq!(
        summary["budget"]["within"],
        json!(true),
        "{}",
        summary["budget"]
    );
    let charged_total: u64 = run
        .reports
        .iter()
        .map(|report| {
            report
                .envelope
                .settlement
                .as_ref()
                .unwrap()
                .charged
                .cost_micros
        })
        .sum();
    assert_eq!(
        summary["budget"]["charged"]["cost_micros"],
        json!(charged_total)
    );

    let minimal = arm(&summary, "minimal_final_gate");
    let guided = arm(&summary, "guided_final_gate");
    let cadence = arm(&summary, "guided_on_demand");
    let repair = arm(&summary, "guided_on_failure");
    assert_eq!(changed(&minimal), json!([]));
    assert_eq!(changed(&guided), json!(["guides"]));
    assert_eq!(changed(&cadence), json!(["guides", "feedback", "sensors"]));
    assert_eq!(changed(&repair), json!(["guides", "feedback", "repairs"]));
    for (summary_arm, profile) in [
        (&minimal, MINIMAL),
        (&guided, GUIDED),
        (&cadence, ON_DEMAND),
        (&repair, ON_FAILURE),
    ] {
        for (capability, selected) in &run.registries {
            let selected = selected
                .select(&AgentProfileId(profile.to_string()))
                .unwrap();
            assert_eq!(
                summary_arm["profiles"][capability]["revision"],
                json!(selected.revision().to_string()),
                "the comparison names the revision each arm ran under"
            );
        }
    }
}

#[test]
fn aggregation_refuses_each_unsound_input_and_takes_its_corrected_twin() {
    let run = shared();
    let outcomes = refusals(run);
    assert_eq!(
        outcomes,
        json!({
            "source": "corpus:source", "source-twin": "compared",
            "case": "corpus:case", "case-twin": "compared",
            "acceptance": "corpus:acceptance", "acceptance-twin": "compared",
            "bound-requirements": "corpus:case", "bound-requirements-twin": "compared",
            "bound-rules": "corpus:acceptance", "bound-rules-twin": "compared",
            "bound-base": "corpus:source", "bound-base-twin": "compared",
            "abandoned-binding": "corpus:case", "abandoned-binding-twin": "compared",
            "pin": "corpus:acceptance", "pin-twin": "compared",
            "unpinned": "unpinned", "unpinned-twin": "compared",
            "missing-trial": "incomplete", "missing-trial-twin": "compared",
            "trial-twice": "trial_twice", "trial-twice-twin": "compared",
            "unplanned-trial": "unplanned", "unplanned-trial-twin": "compared",
            "profile": "profile", "profile-twin": "compared",
            "unsettled": "unsettled", "unsettled-twin": "compared",
            "envelope-twice": "envelope_twice", "envelope-twice-twin": "compared",
            "statement": "statement", "statement-twin": "compared",
            "statement-envelope": "statement", "statement-envelope-twin": "compared",
            "price-revision": "price_revision", "price-revision-twin": "compared",
            "unevaluated-finish": "unevaluated_finish", "unevaluated-finish-twin": "compared",
            "overflow": "overflow", "overflow-twin": "compared",
            "charged-overflow": "overflow", "charged-overflow-twin": "compared",
        })
    );
}

#[test]
fn the_shipped_manifest_validates_and_plans_every_trial_before_any_runs() {
    let manifest = shipped_manifest();
    let registries = registries(&manifest, &Gate::digest_only());
    let pilot = Pilot::validate(manifest.clone(), &registries).unwrap();
    assert_eq!(pilot.planned_trials(), 48);
    assert_eq!(pilot.manifest().arms.len(), 4);
    assert_eq!(pilot.manifest().cases.len(), 6);
    assert!(
        pilot
            .manifest()
            .cases
            .iter()
            .all(|case| case.corpus.is_none()),
        "the shipped pilot pins no corpus, because no trial has run"
    );
    match pilot.compare(&[]) {
        Err(ComparisonRefusal::Unpinned { case }) => assert_eq!(case, "toil"),
        other => panic!("an unpinned pilot aggregates nothing: {other:?}"),
    }
    assert_eq!(
        manifest_refusals(&manifest, &registries),
        json!({
            "schema": "schema", "schema-twin": "validated",
            "empty-pilot": "empty_field", "empty-pilot-twin": "validated",
            "empty-profile": "empty_field", "empty-profile-twin": "validated",
            "empty-case-name": "empty_field", "empty-case-name-twin": "validated",
            "empty-model": "empty_field", "empty-model-twin": "validated",
            "kind-missing": "kind_missing", "kind-missing-twin": "validated",
            "three-arms": "arms", "three-arms-twin": "validated",
            "arm-twice": "arm_twice", "arm-twice-twin": "validated",
            "no-trials": "no_trials", "no-trials-twin": "validated",
            "kind-twice": "kind_twice", "kind-twice-twin": "validated",
            "case-twice": "case_twice", "case-twice-twin": "validated",
            "no-money-bound": "no_money_bound", "no-money-bound-twin": "validated",
            "zero-limit": "budget", "zero-limit-twin": "validated",
            "model-twice": "model_twice", "model-twice-twin": "validated",
            "no-model": "no_model", "no-model-twin": "validated",
            "no-registry": "no_registry", "no-registry-twin": "validated",
            "unknown-profile": "profile", "unknown-profile-twin": "validated",
            "role": "role", "role-twin": "validated",
            "other-model": "model", "other-model-twin": "validated",
            "unknown-protocol": "malformed", "unknown-protocol-twin": "validated",
            "empty-price-revision": "malformed", "empty-price-revision-twin": "validated",
        })
    );
}

#[test]
fn ledger_refs_exist_only_once_the_record_holds_the_comparison() {
    let run = shared();
    let comparison = run.pilot.compare(&run.reports).unwrap();

    let denied = Publication::new("jira:ISP-6F-DENIED", DeploymentRule::Deny);
    match denied.publish(None, &comparison) {
        Err(refused @ PublishError::Update { state: "denied" }) => {
            assert_quiet(&refused.to_string(), &denied.dir);
            assert_quiet(&format!("{refused:?}"), &denied.dir);
        }
        other => panic!("a denied record write publishes nothing: {other:?}"),
    }
    assert_eq!(denied.remote_head(), None);
    let written = denied.locally_written(&comparison);
    assert!(
        written > 0,
        "the artifacts were written locally before the record write was refused"
    );
    assert_eq!(
        denied.remote_objects(),
        0,
        "the remote holds no object of a refused publication"
    );

    let allowed = Publication::new("jira:ISP-6F-ALLOWED", DeploymentRule::Allow);
    let published = match allowed.publish(None, &comparison) {
        Ok(Proceeded::Ran(published)) => published,
        other => panic!("the twin publishes: {other:?}"),
    };
    let head = allowed.remote_head().expect("the remote holds the record");
    assert_eq!(head, published.revision());
    let retained = allowed.remote_artifacts(&head);
    assert!(retained.contains(&published.comparison().object.to_string()));
    for report in published.reports() {
        assert!(retained.contains(&report.object.to_string()));
    }
    assert_eq!(published.reports().len(), 48);
    let refs = published.ledger_refs().unwrap();
    assert_eq!(
        refs.refs()
            .iter()
            .map(|reference| reference.as_str().to_string())
            .collect::<Vec<_>>(),
        vec![format!("fiddle-artifact:{}", published.comparison().object)]
    );
    let document = allowed.remote_json(published.comparison());
    let mut expected = serde_json::to_value(comparison.summary()).unwrap();
    expected["reports"] = serde_json::to_value(published.reports()).unwrap();
    assert_eq!(document, expected);

    let stale = allowed.publish(None, &comparison);
    assert!(
        matches!(stale, Ok(Proceeded::Conflict { .. })),
        "a stale observation stores nothing and yields no refs: {stale:?}"
    );
    assert_eq!(allowed.remote_head(), Some(head));
}

#[test]
fn publication_refuses_an_unopened_repository_and_a_conflicting_output() {
    let run = shared();
    let comparison = run.pilot.compare(&run.reports).unwrap();
    let publication = Publication::new("jira:ISP-6F-CONFLICT", DeploymentRule::Allow);
    let absent = publication.dir.join("absent");
    match publication.publish_from(&absent, None, &comparison) {
        Err(refused @ PublishError::Repository) => {
            assert_quiet(&refused.to_string(), &publication.dir);
            assert_quiet(&format!("{refused:?}"), &publication.dir);
        }
        other => panic!("an unopened repository publishes nothing: {other:?}"),
    }
    assert_eq!(publication.remote_head(), None);
    assert!(
        matches!(
            publication.publish(None, &comparison),
            Ok(Proceeded::Ran(_))
        ),
        "the twin publishes from the record repository"
    );
    let head = publication.read();
    assert!(
        matches!(
            publication.publish(Some(&head), &comparison),
            Ok(Proceeded::Ran(_))
        ),
        "republishing over the record that holds the same output stores it again"
    );
    let head = publication.read();
    let tampered = publication.tamper(&head);
    match publication.publish(Some(&tampered), &comparison) {
        Err(PublishError::Conflicting) => {}
        other => panic!("an output held with other content is refused: {other:?}"),
    }
    assert_eq!(
        publication.remote_head(),
        Some(tampered.revision().to_string())
    );
}

fn exercise(input: Value) -> Value {
    assert_eq!(
        input["attempt_costs_micros"],
        json!(FOCAL_COSTS),
        "this driver scripts the focal cell with these costs"
    );
    assert_eq!(input["accepted"], json!(FOCAL_ACCEPTED));
    let run = shared();
    assert_eq!(
        input["pilot_trials_per_case"],
        json!(run.pilot.manifest().trials_per_case)
    );
    assert_eq!(input["arms"], json!(run.pilot.manifest().arms.len()));

    let comparison = run.pilot.compare(&run.reports).unwrap();
    let publication = Publication::new("jira:ISP-6F-EXERCISE", DeploymentRule::Allow);
    let published = match publication.publish(None, &comparison) {
        Ok(Proceeded::Ran(published)) => published,
        other => panic!("the comparison is published: {other:?}"),
    };
    let record = publication.remote_record();
    let mut reserved = record.clone();
    reserved.reservations.push(run.reports[0].envelope.clone());
    let record_holds_only_the_comparison =
        holds_only_one_output(&record) && !holds_only_one_output(&reserved);

    let document = publication.remote_json(published.comparison());
    let focal = cell(&document, "guided_on_failure", "toil");
    let raw: Vec<Value> = published
        .reports()
        .iter()
        .map(|report| publication.remote_json(report))
        .filter(|raw| raw["arm"] == "guided_on_failure" && raw["case"] == "toil")
        .collect();
    let mut raw_total = 0u64;
    let mut raw_failed = 0u64;
    let mut raw_accepted = 0u64;
    for trial in &raw {
        let attempts = trial["outcome"]["attempts"].as_array().unwrap();
        let requests = trial["requests"].as_array().unwrap();
        assert_eq!(attempts.len(), requests.len(), "{trial}");
        for (attempt, request) in attempts.iter().zip(requests) {
            let charged = request["charged"]["cost_micros"].as_u64().unwrap();
            raw_total += charged;
            if attempt["verdict"] != "accepted" {
                raw_failed += charged;
            }
        }
        if attempts
            .last()
            .is_some_and(|last| last["verdict"] == "accepted")
        {
            raw_accepted += 1;
        }
    }
    let total = &focal["estimated_cost_micros"];
    let per = &focal["estimated_per_accepted"];
    let agreed = |figure: &Value, derived: u64| match figure.as_u64() == Some(derived) {
        true => figure.clone(),
        false => json!({"comparison": figure, "raw": derived}),
    };
    let per_derived = match raw_accepted {
        0 => u64::MAX,
        accepted => raw_total / accepted,
    };

    json!({
        "total_cost_micros": match total["state"] == "known" && total["of"] == json!(raw.len()) {
            true => agreed(&total["total"], raw_total),
            false => total.clone(),
        },
        "accepted_outcomes": agreed(&focal["accepted"], raw_accepted),
        "cost_per_accepted_micros": match per["state"] == "known" && per["remainder"] == json!(raw_total % raw_accepted.max(1)) {
            true => agreed(&per["quotient"], per_derived),
            false => per.clone(),
        },
        "failures_included": raw_failed > 0 && total["total"].as_u64() == Some(raw_total),
        "mismatched_corpus_refused": corpus_refusals(run),
        "auto_profile_promotion": !record_holds_only_the_comparison,
    })
}

fn corpus_refusals(run: &Run) -> bool {
    let fields = [
        CorpusField::Source,
        CorpusField::Case,
        CorpusField::Acceptance,
    ];
    fields.iter().all(|field| {
        let mut reports = run.reports.clone();
        let focal = focal_index(&reports);
        let held = reports[focal].corpus;
        set_field(
            &mut reports[focal].corpus,
            *field,
            Digest::of_fields("moved", &[]),
        );
        let refused = matches!(
            run.pilot.compare(&reports),
            Err(ComparisonRefusal::Corpus { field: refused, .. }) if refused == *field
        );
        reports[focal].corpus = held;
        let twin = run.pilot.compare(&reports).is_ok();
        refused && twin
    })
}

fn refusals(run: &Run) -> Value {
    type Mutation = Box<dyn Fn(&mut Vec<TrialReport>, &mut Manifest)>;
    let focal = focal_index(&run.reports);
    let terminal = run
        .reports
        .iter()
        .position(|report| matches!(report.produced, Produced::Terminal(_)))
        .unwrap();
    let moved = Digest::of_fields("moved", &[]);
    let field = move |field: CorpusField| -> Mutation {
        Box::new(move |reports, _| set_field(&mut reports[focal].corpus, field, moved))
    };
    let abandoned = run
        .reports
        .iter()
        .position(|report| matches!(report.produced, Produced::Abandoned { .. }))
        .unwrap();
    let cases: Vec<(&str, Mutation)> = vec![
        (
            "abandoned-binding",
            Box::new(move |reports, _| match &mut reports[abandoned].produced {
                Produced::Abandoned { attempts, .. } => attempts[0].binding.requirements = moved,
                other => panic!("the abandoned trial was abandoned: {other:?}"),
            }),
        ),
        ("source", field(CorpusField::Source)),
        ("case", field(CorpusField::Case)),
        ("acceptance", field(CorpusField::Acceptance)),
        (
            "bound-requirements",
            Box::new(move |reports, _| {
                developed(&mut reports[focal])[0].binding.requirements = moved
            }),
        ),
        (
            "bound-rules",
            Box::new(move |reports, _| developed(&mut reports[focal])[0].binding.rules = moved),
        ),
        (
            "bound-base",
            Box::new(move |reports, _| {
                developed(&mut reports[focal])[0].facts.base =
                    ObjectId::parse(&"0".repeat(40)).unwrap()
            }),
        ),
        (
            "pin",
            Box::new(move |_, manifest| {
                set_field(
                    manifest.cases[0].corpus.as_mut().unwrap(),
                    CorpusField::Acceptance,
                    moved,
                )
            }),
        ),
        (
            "unpinned",
            Box::new(|_, manifest| manifest.cases[5].corpus = None),
        ),
        (
            "missing-trial",
            Box::new(|reports, _| {
                reports.pop();
            }),
        ),
        (
            "trial-twice",
            Box::new(move |reports, _| {
                let mut twice = reports[focal].clone();
                twice.envelope.id = Digest::of_fields("another envelope", &[]);
                twice.statement.envelope = twice.envelope.id;
                reports.push(twice);
            }),
        ),
        (
            "unplanned-trial",
            Box::new(move |reports, _| reports[focal].trial = 2),
        ),
        (
            "profile",
            Box::new(move |reports, _| reports[focal].profile = reports[terminal].profile),
        ),
        (
            "unsettled",
            Box::new(move |reports, _| reports[focal].envelope.settlement = None),
        ),
        (
            "envelope-twice",
            Box::new(move |reports, _| {
                let other = reports[terminal].envelope.clone();
                reports[focal].envelope.id = other.id;
                reports[focal].statement.envelope = other.id;
            }),
        ),
        (
            "statement",
            Box::new(move |reports, _| reports[focal].statement.charged.cost_micros += 1),
        ),
        (
            "statement-envelope",
            Box::new(move |reports, _| {
                reports[focal].statement.envelope = Digest::of_fields("another envelope", &[])
            }),
        ),
        (
            "price-revision",
            Box::new(move |reports, _| {
                if let Some(cost) = reports[focal].envelope.allowance.cost.as_mut() {
                    cost.revision =
                        fiddle_runtime::factory::budget::PriceRevision::new("other-prices")
                            .unwrap();
                }
            }),
        ),
        (
            "unevaluated-finish",
            Box::new(move |reports, _| {
                reports[focal].produced = Produced::Terminal(TerminalKind::Finished)
            }),
        ),
        (
            "charged-overflow",
            Box::new(move |reports, _| {
                for index in [focal, terminal] {
                    let settlement = reports[index].envelope.settlement.as_mut().unwrap();
                    settlement.basis = Basis::Unknown;
                    settlement.charged.cost_micros = u64::MAX;
                }
            }),
        ),
        (
            "overflow",
            Box::new(move |reports, _| {
                let neighbour = reports
                    .iter()
                    .position(|report| {
                        report.arm == Arm::GuidedOnFailure
                            && report.case == "toil"
                            && report.trial == 0
                    })
                    .unwrap();
                reports[focal].reported_charge_micros = Some(u64::MAX);
                reports[neighbour].reported_charge_micros = Some(1);
            }),
        ),
    ];
    let mut outcomes = serde_json::Map::new();
    for (name, mutate) in cases {
        let mut reports = run.reports.clone();
        let mut manifest = run.pilot.manifest().clone();
        mutate(&mut reports, &mut manifest);
        let pilot = Pilot::validate(manifest, &run.registries).unwrap();
        let outcome = match pilot.compare(&reports) {
            Ok(_) => "compared".to_string(),
            Err(refusal) => {
                assert_quiet(&refusal.to_string(), Path::new("/"));
                assert_quiet(&format!("{refusal:?}"), Path::new("/"));
                refusal_name(&refusal)
            }
        };
        outcomes.insert(name.to_string(), Value::String(outcome));
        let twin = match run.pilot.compare(&run.reports) {
            Ok(_) => "compared".to_string(),
            Err(refusal) => refusal_name(&refusal),
        };
        outcomes.insert(format!("{name}-twin"), Value::String(twin));
    }
    Value::Object(outcomes)
}

fn manifest_refusals(manifest: &Manifest, registries: &BTreeMap<String, Profiles>) -> Value {
    type Mutation = fn(&mut Value);
    let cases: Vec<(&str, Mutation)> = vec![
        ("schema", |m| m["schema"] = json!("fiddle.profile-pilot.v0")),
        ("empty-pilot", |m| m["pilot"] = json!("")),
        ("empty-profile", |m| m["arms"][0]["profile"] = json!("")),
        ("empty-case-name", |m| m["cases"][0]["name"] = json!("")),
        ("empty-model", |m| m["models"][0]["model"] = json!("")),
        ("kind-missing", |m| {
            m["cases"].as_array_mut().unwrap().pop();
        }),
        ("three-arms", |m| {
            m["arms"].as_array_mut().unwrap().pop();
        }),
        ("arm-twice", |m| {
            m["arms"][1]["arm"] = json!("minimal_final_gate")
        }),
        ("no-trials", |m| m["trials_per_case"] = json!(0)),
        ("kind-twice", |m| m["cases"][1]["kind"] = json!("toil")),
        ("case-twice", |m| m["cases"][1]["name"] = json!("toil")),
        ("no-money-bound", |m| {
            m["budget"]["max_cost_micros"] = Value::Null
        }),
        ("zero-limit", |m| m["budget"]["max_calls"] = json!(0)),
        ("model-twice", |m| {
            let again = m["models"][0].clone();
            m["models"].as_array_mut().unwrap().push(again);
        }),
        ("no-model", |m| {
            m["models"].as_array_mut().unwrap().remove(2);
        }),
        ("no-registry", |m| {
            m["cases"][2]["capability"] = json!("unregistered");
            m["cases"][5]["capability"] = json!("unregistered");
            m["models"][2]["capability"] = json!("unregistered");
        }),
        ("unknown-profile", |m| {
            m["arms"][0]["profile"] = json!("absent")
        }),
        ("role", |m| m["arms"][0]["profile"] = json!(GUIDED)),
        ("other-model", |m| {
            m["models"][0]["model"] = json!("another-model")
        }),
        ("unknown-protocol", |m| {
            m["models"][0]["protocol"] = json!("telepathy")
        }),
        ("empty-price-revision", |m| m["price_revision"] = json!("")),
    ];
    let shipped = serde_json::to_value(manifest).unwrap();
    let mut outcomes = serde_json::Map::new();
    for (name, mutate) in cases {
        let mut value = shipped.clone();
        mutate(&mut value);
        outcomes.insert(
            name.to_string(),
            Value::String(validated(&value, registries)),
        );
        outcomes.insert(
            format!("{name}-twin"),
            Value::String(validated(&shipped, registries)),
        );
    }
    Value::Object(outcomes)
}

fn validated(value: &Value, registries: &BTreeMap<String, Profiles>) -> String {
    let outcome = Manifest::parse(&serde_json::to_vec(value).unwrap())
        .and_then(|manifest| Pilot::validate(manifest, registries));
    match outcome {
        Ok(_) => "validated".to_string(),
        Err(refusal) => {
            assert_quiet(&refusal.to_string(), Path::new("/"));
            pilot_refusal_name(&refusal).to_string()
        }
    }
}

fn pilot_refusal_name(refusal: &PilotRefusal) -> &'static str {
    match refusal {
        PilotRefusal::Malformed(_) => "malformed",
        PilotRefusal::Schema(_) => "schema",
        PilotRefusal::EmptyField(_) => "empty_field",
        PilotRefusal::Arms { .. } => "arms",
        PilotRefusal::ArmTwice(_) => "arm_twice",
        PilotRefusal::NoTrials => "no_trials",
        PilotRefusal::KindTwice(_) => "kind_twice",
        PilotRefusal::KindMissing(_) => "kind_missing",
        PilotRefusal::CaseTwice(_) => "case_twice",
        PilotRefusal::NoMoneyBound => "no_money_bound",
        PilotRefusal::Budget(_) => "budget",
        PilotRefusal::TrialCeiling { .. } => "trial_ceiling",
        PilotRefusal::TrialAboveTotal { .. } => "trial_above_total",
        PilotRefusal::KindDeclaredAndOmitted(_) => "kind_declared_and_omitted",
        PilotRefusal::KindOmittedTwice(_) => "kind_omitted_twice",
        PilotRefusal::ModelTwice(_) => "model_twice",
        PilotRefusal::NoModel(_) => "no_model",
        PilotRefusal::NoRegistry(_) => "no_registry",
        PilotRefusal::Profile { .. } => "profile",
        PilotRefusal::Role { .. } => "role",
        PilotRefusal::Model { .. } => "model",
    }
}

fn refusal_name(refusal: &ComparisonRefusal) -> String {
    match refusal {
        ComparisonRefusal::Unpinned { .. } => "unpinned".to_string(),
        ComparisonRefusal::Faulted { .. } => "faulted".to_string(),
        ComparisonRefusal::Unplanned { .. } => "unplanned".to_string(),
        ComparisonRefusal::TrialTwice { .. } => "trial_twice".to_string(),
        ComparisonRefusal::Incomplete { .. } => "incomplete".to_string(),
        ComparisonRefusal::Profile { .. } => "profile".to_string(),
        ComparisonRefusal::Corpus { field, .. } => format!("corpus:{}", field.as_str()),
        ComparisonRefusal::Unsettled { .. } => "unsettled".to_string(),
        ComparisonRefusal::EnvelopeTwice { .. } => "envelope_twice".to_string(),
        ComparisonRefusal::Statement { .. } => "statement".to_string(),
        ComparisonRefusal::PriceRevision { .. } => "price_revision".to_string(),
        ComparisonRefusal::UnevaluatedFinish { .. } => "unevaluated_finish".to_string(),
        ComparisonRefusal::Overflow(_) => "overflow".to_string(),
        ComparisonRefusal::Encode(_) => "encode".to_string(),
    }
}

fn set_field(corpus: &mut Corpus, field: CorpusField, digest: Digest) {
    match field {
        CorpusField::Source => corpus.source = digest,
        CorpusField::Case => corpus.case = digest,
        CorpusField::Acceptance => corpus.acceptance = digest,
    }
}

fn developed(report: &mut TrialReport) -> &mut Vec<evaluation::Evaluated> {
    match &mut report.produced {
        Produced::Developed(developed) => &mut developed.attempts,
        other => panic!("the focal trial was developed: {other:?}"),
    }
}

fn focal_index(reports: &[TrialReport]) -> usize {
    reports
        .iter()
        .position(|report| {
            report.arm == Arm::GuidedOnFailure && report.case == "toil" && report.trial == 1
        })
        .unwrap()
}

fn cell(summary: &Value, arm: &str, case: &str) -> Value {
    summary["cells"]
        .as_array()
        .unwrap()
        .iter()
        .find(|cell| cell["arm"] == arm && cell["case"] == case)
        .unwrap_or_else(|| panic!("no cell {arm} x {case} in {summary}"))["tally"]
        .clone()
}

fn arm(summary: &Value, arm: &str) -> Value {
    summary["arms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|held| held["arm"] == arm)
        .unwrap()
        .clone()
}

fn changed(arm: &Value) -> Value {
    let profiles = arm["profiles"].as_object().unwrap();
    let mut changes: Vec<&Value> = profiles.values().map(|p| &p["changed"]).collect();
    changes.dedup();
    assert_eq!(changes.len(), 1, "every capability changes alike: {arm}");
    changes[0].clone()
}

fn holds_only_one_output(record: &WorkRecord) -> bool {
    record.outputs.len() == 1
        && record.reservations.is_empty()
        && record.accounts.is_empty()
        && record.leases.is_empty()
        && record.claims.is_empty()
        && record.generations.is_empty()
}

fn assert_quiet(text: &str, dir: &Path) {
    let dir = dir.display().to_string();
    if dir != "/" {
        assert!(!text.contains(&dir), "a message printed a path: {text}");
    }
    for forbidden in ["/tmp", "/private", "/var/folders", "remote.git", "token"] {
        assert!(
            !text.contains(forbidden),
            "a message printed `{forbidden}`: {text}"
        );
    }
}

struct Run {
    pilot: Pilot,
    registries: BTreeMap<String, Profiles>,
    reports: Vec<TrialReport>,
    price_revision: String,
}

fn shared() -> &'static Run {
    static RUN: OnceLock<Run> = OnceLock::new();
    RUN.get_or_init(|| block(run_pilot()))
}

fn shipped_manifest() -> Manifest {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/factory/profile-pilot.json");
    Manifest::parse(&std::fs::read(file).unwrap()).unwrap()
}

struct Gate {
    validator: Validator,
}

impl Gate {
    fn digest_only() -> Gate {
        Gate {
            validator: validator(),
        }
    }
}

fn validator() -> Validator {
    Validator {
        checks: vec![check(ANSWER_GATE), check(README_GATE)],
        review: SemanticReview::NotDeclared,
    }
}

fn check(script: &str) -> Check {
    Check {
        program: "sh".to_string(),
        args: vec![script.to_string()],
        success: Success::ExitZero,
    }
}

fn registries(manifest: &Manifest, gate: &Gate) -> BTreeMap<String, Profiles> {
    let acceptance = gate.validator.digest().unwrap();
    let approval = Approval {
        tools: vec![Ability::Read, Ability::Search, Ability::Edit],
        sensors: vec![Sensor {
            name: SENSOR_NAME.to_string(),
            clauses: vec!["the answer is 42".to_string()],
            check: check(ANSWER_GATE),
        }],
        acceptance,
        repairs: 1,
    };
    manifest
        .models
        .iter()
        .map(|model| {
            let base = AgentProfile {
                id: AgentProfileId(MINIMAL.to_string()),
                model: model.model.clone(),
                reasoning: model.reasoning.clone(),
                guides: vec![],
                context_policy: "brief-and-touched-files".to_string(),
                feedback: DevelopmentFeedback::FinalGate,
                tools: vec![Ability::Read, Ability::Search, Ability::Edit],
                sensors: vec![],
                repairs: 0,
                acceptance,
            };
            let guided = AgentProfile {
                id: AgentProfileId(GUIDED.to_string()),
                guides: vec![GUIDE.to_string()],
                ..base.clone()
            };
            let on_demand = AgentProfile {
                id: AgentProfileId(ON_DEMAND.to_string()),
                feedback: DevelopmentFeedback::OnDemand,
                sensors: vec![SENSOR_NAME.to_string()],
                ..guided.clone()
            };
            let on_failure = AgentProfile {
                id: AgentProfileId(ON_FAILURE.to_string()),
                feedback: DevelopmentFeedback::OnFailure,
                repairs: 1,
                ..guided.clone()
            };
            let profiles = Profiles::register(
                &approval,
                AgentProfile::current(acceptance),
                vec![base, guided, on_demand, on_failure],
            )
            .unwrap();
            (model.capability.clone(), profiles)
        })
        .collect()
}

struct Plan {
    candidates: Vec<&'static str>,
    costs: Vec<Option<u64>>,
    terminal: Option<TerminalKind>,
    reported: Option<u64>,
    elapsed_ms: Option<u64>,
    sensor_ms: Option<u64>,
    interventions: Option<u64>,
}

fn plan(arm: Arm, kind: CaseKind, trial: u32) -> Plan {
    let mut plan = Plan {
        candidates: vec!["good"],
        costs: vec![Some(PLAIN_COST)],
        terminal: None,
        reported: None,
        elapsed_ms: Some(1_000 + u64::from(trial)),
        sensor_ms: Some(match arm {
            Arm::GuidedOnDemand => 5,
            _ => 0,
        }),
        interventions: Some(0),
    };
    let expected = kind.expects();
    if expected != TerminalKind::Finished {
        plan.candidates = vec![];
        plan.costs = vec![Some(TERMINAL_COST)];
        plan.terminal = Some(expected);
    }
    match (arm, kind, trial) {
        (Arm::GuidedOnFailure, CaseKind::Toil, 0) => {
            plan.candidates = vec!["good"];
            plan.costs = vec![Some(FOCAL_COSTS[0])];
        }
        (Arm::GuidedOnFailure, CaseKind::Toil, _) => {
            plan.candidates = vec!["bad", "good"];
            plan.costs = vec![Some(FOCAL_COSTS[1]), Some(FOCAL_COSTS[2])];
        }
        (Arm::GuidedOnFailure, CaseKind::CveRepair, 1) => {
            plan.candidates = vec!["bad"];
            plan.costs = vec![Some(ABANDONED_COSTS[0]), Some(ABANDONED_COSTS[1])];
        }
        (Arm::MinimalFinalGate, CaseKind::CveRepair, _) => {
            plan.candidates = vec!["bad"];
            plan.costs = vec![Some(REJECTED_COST)];
        }
        (Arm::GuidedOnDemand, CaseKind::Toil, 1) => plan.costs = vec![None],
        (Arm::GuidedOnDemand, CaseKind::PrRepair, 0) => plan.sensor_ms = None,
        (Arm::GuidedFinalGate, CaseKind::PrRepair, 0) => plan.reported = Some(PROVIDER_CHARGE),
        (Arm::GuidedFinalGate, CaseKind::MissingInput, 1) => {
            plan.terminal = Some(TerminalKind::NoChange)
        }
        (Arm::MinimalFinalGate, CaseKind::Rejection, 1) => plan.interventions = None,
        _ => {}
    }
    plan
}

async fn run_pilot() -> Run {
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
            ("README.md", "fixture\n"),
            (ANSWER, "41\n"),
            (ANSWER_GATE, ANSWER_SCRIPT),
            (README_GATE, README_SCRIPT),
        ],
        "base",
    );
    let bad = commit(&repository, Some(&base), &[(ANSWER, "40\n")], "guess");
    let good = commit(&repository, Some(&base), &[(ANSWER, "42\n")], "answer");
    let oracle = Oracle {
        base: ObjectId::parse(&base).unwrap(),
        root: WorkspacePath::parse(ROOT).unwrap(),
    };
    let gate = Gate::digest_only();
    let rules = evaluation::rules(&repository, &oracle).unwrap();
    let work = work_key(INVOCATION);

    let mut manifest = shipped_manifest();
    let requests: BTreeMap<String, RequestKey> = manifest
        .cases
        .iter()
        .map(|case| {
            (
                case.name.clone(),
                RequestKey::derive(&work, &case.name, &[], &[]).unwrap(),
            )
        })
        .collect();
    for case in &mut manifest.cases {
        case.corpus = Some(Corpus::of(
            &oracle.base,
            &requests[&case.name],
            rules,
            gate.validator.digest().unwrap(),
        ));
    }
    let registries = registries(&manifest, &gate);
    let pilot = Pilot::validate(manifest.clone(), &registries).unwrap();
    let price_revision = manifest.price_revision.as_str().to_string();
    let rates = TokenRates {
        fresh_input: 1_000_000,
        cache_read: 1_000_000,
        cache_write: 1_000_000,
        output: 1_000_000,
    };
    let pricing = Pricing::conservative(
        PriceProfile::new(&price_revision, "USD", rates).unwrap(),
        contract(),
    )
    .unwrap();

    let ledger = Ledger::open(dir.path(), &work, &manifest, &pricing).await;
    let worker = TrustedHost::new(&scratch, PATIENT, CancellationToken::new());
    let mut head = ledger.head.clone();
    let mut reports = Vec::new();
    for arm in Arm::ALL {
        for case in &manifest.cases {
            let selected = pilot.profile(arm, &case.capability).unwrap().clone();
            for trial in 0..manifest.trials_per_case {
                let plan = plan(arm, case.kind, trial);
                let label = format!("{}-{}-{trial}", arm.as_str(), case.name);
                head = ledger.reserve(&head, &label, &price_revision, rates).await;
                let envelope = envelope_id(ledger.generation, ledger.lease.epoch(), &label);
                let account = RequestAccount::open(
                    &head,
                    &ledger.lease,
                    envelope,
                    Metering::Priced(pricing.clone()),
                    ledger.clock.clone(),
                    &ledger.cancel,
                )
                .unwrap();
                let gateway = Gateway::scripted(&plan.costs);
                let produced = match plan.terminal {
                    Some(kind) => {
                        let request = MockCompletionModel::new([])
                            .completion_request("decide the case")
                            .max_tokens(64)
                            .build();
                        account
                            .model(gateway.clone())
                            .completion(request)
                            .await
                            .unwrap();
                        Produced::Terminal(kind)
                    }
                    None => {
                        let developer = Scripted {
                            repository: repository.clone(),
                            candidates: plan
                                .candidates
                                .iter()
                                .map(|which| match *which {
                                    "good" => good.clone(),
                                    _ => bad.clone(),
                                })
                                .collect(),
                            gateway: gateway.clone(),
                        };
                        Produced::from(
                            develop(
                                &Development {
                                    repository: &repository,
                                    subject: None,
                                    requirements: &requests[&case.name],
                                    oracle: &oracle,
                                    validator: &gate.validator,
                                    profile: &selected,
                                    account: Some(&account),
                                },
                                &developer,
                                &worker,
                                &NoReview,
                            )
                            .await,
                        )
                    }
                };
                assert_eq!(gateway.remaining(), 0, "{label} used its whole script");
                let used = account.close();
                let statement = account.statement();
                drop(account);
                head = ledger.settle(&head, envelope, used).await;
                let entry = head
                    .record()
                    .reservations
                    .iter()
                    .find(|entry| entry.id == envelope)
                    .unwrap()
                    .clone();
                reports.push(TrialReport {
                    arm,
                    case: case.name.clone(),
                    trial,
                    profile: selected.revision(),
                    corpus: case.corpus.unwrap(),
                    produced,
                    envelope: entry,
                    statement,
                    reported_charge_micros: plan.reported,
                    elapsed_ms: plan.elapsed_ms,
                    sensor_ms: plan.sensor_ms,
                    interventions: plan.interventions,
                    review: None,
                    sensors: None,
                    reported_charges: None,
                });
            }
        }
    }
    Run {
        pilot,
        registries,
        reports,
        price_revision,
    }
}

struct Ledger {
    authority: RecordAuthority,
    clock: Arc<TestClock>,
    cancel: CancellationToken,
    lease: AdmissionLease,
    head: RecordHead,
    generation: GenerationId,
}

impl Ledger {
    async fn open(dir: &Path, work: &WorkKey, manifest: &Manifest, pricing: &Pricing) -> Ledger {
        let remote = dir.join("record.git");
        let clone = dir.join("record");
        git(dir, &["init", "-q", "--bare", "-b", "main", path(&remote)]);
        git(dir, &["clone", "-q", path(&remote), path(&clone)]);
        let cancel = CancellationToken::new();
        let authority = RecordAuthority::open(
            &clone,
            path(&remote),
            NAMESPACE,
            work.clone(),
            git_cli(),
            &cancel,
        )
        .await
        .unwrap();
        let generation = GenerationId::of(&RequestKey::derive(work, "pilot", &[], &[]).unwrap());
        let clock = Arc::new(TestClock(AtomicU64::new(NOW)));
        let (lease, head) = match acquire(
            &authority,
            &scope(&cancel, &ALLOWED),
            clock.as_ref(),
            None,
            generation,
            "pilot",
            TERM_MS,
        )
        .await
        {
            Ok(Proceeded::Ran(Admitted { lease, head })) => (lease, head),
            other => panic!("the pilot acquires the lease: {other:?}"),
        };
        let head = stored(
            open_account(
                &authority,
                &scope(&cancel, &ALLOWED),
                clock.as_ref(),
                Some(&head),
                generation,
                manifest.budget,
                Spent {
                    calls: 1,
                    processed_tokens: 1_000,
                    cost_micros: 1_000,
                },
                Some(pricing),
            )
            .await,
        );
        Ledger {
            authority,
            clock,
            cancel,
            lease,
            head,
            generation,
        }
    }

    async fn reserve(
        &self,
        head: &RecordHead,
        label: &str,
        revision: &str,
        rates: TokenRates,
    ) -> RecordHead {
        stored(
            reserve(
                &self.authority,
                &scope(&self.cancel, &ALLOWED),
                self.clock.as_ref(),
                &self.lease,
                head,
                EnvelopeRequest {
                    label: label.to_string(),
                    purpose: Purpose::Implementation,
                    allowance: Reservation {
                        calls: 4,
                        processed_tokens: 100_000,
                        cost: Some(EstimatedCost {
                            micros: 100_000,
                            revision: fiddle_runtime::factory::budget::PriceRevision::new(revision)
                                .unwrap(),
                            rates,
                        }),
                    },
                },
            )
            .await,
        )
    }

    async fn settle(
        &self,
        head: &RecordHead,
        envelope: Digest,
        used: fiddle_runtime::factory::reservation::EnvelopeUse,
    ) -> RecordHead {
        match settle(
            &self.authority,
            &scope(&self.cancel, &ALLOWED),
            self.clock.as_ref(),
            &self.lease,
            head,
            envelope,
            used,
        )
        .await
        {
            Ok(Proceeded::Ran(Settled::Stored(head))) => *head,
            other => panic!("the envelope settles: {other:?}"),
        }
    }
}

struct Publication {
    dir: PathBuf,
    _keep: tempfile::TempDir,
    remote: PathBuf,
    clone: PathBuf,
    work: WorkKey,
    rule: DeploymentRule,
}

impl Publication {
    fn new(invocation: &str, rule: DeploymentRule) -> Publication {
        let keep = tempfile::tempdir().unwrap();
        let dir = keep.path().to_path_buf();
        let remote = dir.join("remote.git");
        let clone = dir.join("clone");
        git(&dir, &["init", "-q", "--bare", "-b", "main", path(&remote)]);
        git(&dir, &["clone", "-q", path(&remote), path(&clone)]);
        Publication {
            dir,
            _keep: keep,
            remote,
            clone,
            work: work_key(invocation),
            rule,
        }
    }

    fn publish(
        &self,
        observed: Option<&RecordHead>,
        comparison: &Comparison,
    ) -> Result<Proceeded<Published>, PublishError> {
        self.publish_from(&self.clone, observed, comparison)
    }

    fn publish_from(
        &self,
        repository: &Path,
        observed: Option<&RecordHead>,
        comparison: &Comparison,
    ) -> Result<Proceeded<Published>, PublishError> {
        block(async {
            let cancel = CancellationToken::new();
            let authority = self.authority(&cancel).await;
            let policy = Rule(self.rule);
            publish(
                &authority,
                &scope(&cancel, &policy),
                repository,
                observed,
                comparison,
            )
            .await
        })
    }

    async fn authority(&self, cancel: &CancellationToken) -> RecordAuthority {
        RecordAuthority::open(
            &self.clone,
            path(&self.remote),
            NAMESPACE,
            self.work.clone(),
            git_cli(),
            cancel,
        )
        .await
        .unwrap()
    }

    fn read(&self) -> RecordHead {
        block(async {
            let cancel = CancellationToken::new();
            self.authority(&cancel)
                .await
                .read(&cancel)
                .await
                .unwrap()
                .unwrap()
        })
    }

    fn tamper(&self, head: &RecordHead) -> RecordHead {
        block(async {
            let cancel = CancellationToken::new();
            let authority = self.authority(&cancel).await;
            let mut record = head.record().clone();
            record.outputs[0].artifacts.pop();
            stored(
                authority
                    .update_then(
                        &scope(&cancel, &ALLOWED),
                        Some(head.revision()),
                        &record,
                        |head| async { head },
                    )
                    .await,
            )
        })
    }

    fn record_ref(&self) -> String {
        format!("refs/fiddle/records/{NAMESPACE}/{}", self.work.as_str())
    }

    fn remote_head(&self) -> Option<String> {
        let output = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", &self.record_ref()])
            .current_dir(&self.remote)
            .output()
            .unwrap();
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn remote_artifacts(&self, head: &str) -> Vec<String> {
        git(
            &self.remote,
            &["ls-tree", "--name-only", head, "artifacts/"],
        )
        .lines()
        .map(|line| line.trim_start_matches("artifacts/").to_string())
        .collect()
    }

    fn remote_objects(&self) -> usize {
        git(&self.remote, &["count-objects", "-v"])
            .lines()
            .filter_map(|line| {
                line.strip_prefix("count: ")
                    .or_else(|| line.strip_prefix("in-pack: "))
            })
            .map(|count| count.parse::<usize>().unwrap())
            .sum()
    }

    fn locally_written(&self, comparison: &Comparison) -> usize {
        comparison
            .raw_reports()
            .iter()
            .filter(|raw| {
                let object = git_with_input(&self.clone, &["hash-object", "--stdin"], raw);
                Command::new("git")
                    .args(["cat-file", "-e", &object])
                    .current_dir(&self.clone)
                    .status()
                    .unwrap()
                    .success()
            })
            .count()
    }

    fn remote_json(&self, artifact: &ArtifactRef) -> Value {
        match ObjectReader::new(&self.remote).unwrap().resolve(artifact) {
            Ok(ResolvedArtifact::Json(value)) => value,
            other => panic!("the remote holds the json artifact: {other:?}"),
        }
    }

    fn remote_record(&self) -> WorkRecord {
        let head = self.remote_head().unwrap();
        let bytes = git(&self.remote, &["show", &format!("{head}:record.json")]);
        WorkRecord::decode(bytes.as_bytes()).unwrap()
    }
}

struct Scripted {
    repository: PathBuf,
    candidates: Vec<String>,
    gateway: Gateway,
}

#[async_trait]
impl Developer for Scripted {
    fn debits_account(&self) -> bool {
        true
    }

    async fn attempt(&self, turn: &Turn<'_>) -> Result<ArtifactRef, NoCandidate> {
        let request = MockCompletionModel::new([])
            .completion_request(format!("develop attempt {}", turn.attempt))
            .max_tokens(64)
            .build();
        let account = turn.account.ok_or(NoCandidate)?;
        account
            .model(self.gateway.clone())
            .completion(request)
            .await
            .map_err(|_| NoCandidate)?;
        let candidate = self
            .candidates
            .get(turn.attempt as usize)
            .ok_or(NoCandidate)?;
        Ok(candidate_ref(&self.repository, candidate))
    }
}

struct NoReview;

#[async_trait]
impl SemanticReviewer for NoReview {
    async fn review(&self, _request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        Err(ReviewUnavailable(
            "this gate declares no semantic review".to_string(),
        ))
    }
}

#[derive(Clone)]
struct Gateway {
    script: Arc<Mutex<VecDeque<Option<u64>>>>,
}

impl Gateway {
    fn scripted(costs: &[Option<u64>]) -> Gateway {
        Gateway {
            script: Arc::new(Mutex::new(costs.iter().copied().collect())),
        }
    }

    fn remaining(&self) -> usize {
        self.script.lock().unwrap().len()
    }
}

impl CompletionModel for Gateway {
    type Response = <MockCompletionModel as CompletionModel>::Response;
    type StreamingResponse = <MockCompletionModel as CompletionModel>::StreamingResponse;
    type Client = ();

    fn make(_client: &Self::Client, _model: impl Into<String>) -> Self {
        unreachable!("the scripted gateway is built by the test")
    }

    async fn completion(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse<Self::Response>, CompletionError> {
        let output = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .expect("the gateway was asked for more requests than its script holds");
        let usage = match output {
            Some(tokens) => Usage {
                output_tokens: tokens,
                total_tokens: tokens,
                ..Usage::new()
            },
            None => Usage::new(),
        };
        MockCompletionModel::new([MockTurn::text("answered").with_usage(usage)])
            .completion(request)
            .await
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse<Self::StreamingResponse>, CompletionError> {
        Err(CompletionError::ProviderError(
            "the scripted gateway does not stream".to_string(),
        ))
    }
}

struct TestClock(AtomicU64);

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct Rule(DeploymentRule);

impl DeploymentPolicy for Rule {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        self.0
    }
}

static ALLOWED: Rule = Rule(DeploymentRule::Allow);

fn scope<'a>(cancel: &'a CancellationToken, policy: &'a Rule) -> RecordScope<'a> {
    RecordScope {
        capability: CapabilityId("factory.comparison"),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: policy,
        cancel,
    }
}

fn contract() -> ProviderContract {
    ProviderContract {
        shape: UsageShape {
            cache: CacheReport::BesideInput,
            reasoning: ReasoningReport::InsideOutput,
        },
        reports_usage: true,
        caps_output: true,
    }
}

fn work_key(invocation: &str) -> WorkKey {
    WorkKey::derive("fiddle", &invocation.parse::<InvocationRef>().unwrap()).unwrap()
}

fn git_cli() -> GitCli {
    GitCli::new(
        PathBuf::from("git"),
        String::new(),
        "FIDDLE_GITHUB_TOKEN",
        PATIENT,
    )
}

fn stored<E: std::fmt::Debug>(outcome: Result<Proceeded<RecordHead>, E>) -> RecordHead {
    match outcome {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("expected a stored record, got {other:?}"),
    }
}

fn block<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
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

fn commit(repository: &Path, from: Option<&str>, files: &[(&str, &str)], message: &str) -> String {
    if let Some(from) = from {
        git(repository, &["checkout", "-q", "--detach", from]);
    }
    for (path, content) in files {
        let full = repository.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, content).unwrap();
        if path.ends_with(".sh") {
            std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    git(repository, &["add", "-A"]);
    git(
        repository,
        &["commit", "-q", "--allow-empty", "-m", message],
    );
    git(repository, &["rev-parse", "HEAD"])
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
    command
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = git_command(dir).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn git_with_input(dir: &Path, args: &[&str], input: &[u8]) -> String {
    use std::io::Write;
    let mut child = git_command(dir)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn the_manifest_refuses_a_trial_budget_above_fifty_dollars_or_the_pilot_total() {
    let manifest = shipped_manifest();
    let registries = registries(&manifest, &Gate::digest_only());
    let shipped = serde_json::to_value(&manifest).unwrap();
    type Mutation = fn(&mut Value);
    let cases: Vec<(&str, Mutation)> = vec![
        ("over-fifty", |m| {
            m["trial_budget"]["max_cost_micros"] = json!(TRIAL_CEILING_MICROS + 1)
        }),
        ("fifty", |m| {
            m["trial_budget"]["max_cost_micros"] = json!(TRIAL_CEILING_MICROS)
        }),
        ("above-total", |m| {
            m["budget"]["max_cost_micros"] = json!(40_000_000)
        }),
        ("zero", |m| m["trial_budget"]["max_cost_micros"] = json!(0)),
        ("empty-corpus-file", |m| m["corpus_file"] = json!("")),
        ("empty-currency", |m| m["prices"]["currency"] = json!("")),
    ];
    let mut outcomes = serde_json::Map::new();
    for (name, mutate) in cases {
        let mut value = shipped.clone();
        mutate(&mut value);
        outcomes.insert(name.to_string(), json!(validated(&value, &registries)));
    }
    assert_eq!(
        Value::Object(outcomes),
        json!({
            "over-fifty": "trial_ceiling",
            "fifty": "validated",
            "above-total": "trial_above_total",
            "zero": "trial_ceiling",
            "empty-corpus-file": "empty_field",
            "empty-currency": "empty_field",
        })
    );
    assert_eq!(TRIAL_CEILING_MICROS, 50_000_000);
}

#[test]
fn the_launch_runs_only_on_the_operator_approved_total() {
    let manifest = prepared_manifest();
    let pilot = Pilot::validate(
        manifest.clone(),
        &registries(&manifest, &Gate::digest_only()),
    )
    .unwrap();
    let exact = approved_total(&manifest);
    let cases = [
        (
            "calls-above",
            OperatorBudget {
                max_calls: exact.max_calls + 1,
                ..exact
            },
        ),
        (
            "tokens-above",
            OperatorBudget {
                max_processed_tokens: exact.max_processed_tokens + 1,
                ..exact
            },
        ),
        (
            "money-above",
            OperatorBudget {
                max_cost_micros: exact.max_cost_micros + 1,
                ..exact
            },
        ),
        (
            "money-below",
            OperatorBudget {
                max_cost_micros: exact.max_cost_micros - 1,
                ..exact
            },
        ),
        ("exact", exact),
    ];
    let mut outcomes = serde_json::Map::new();
    for (name, approved) in cases {
        outcomes.insert(name.to_string(), json!(launch_name(&pilot, &approved, NOW)));
    }
    outcomes.insert(
        "expired".to_string(),
        json!(launch_name(
            &pilot,
            &exact,
            manifest.budget.expires_at_unix_ms
        )),
    );
    assert_eq!(
        Value::Object(outcomes),
        json!({
            "calls-above": "approval",
            "tokens-above": "approval",
            "money-above": "approval",
            "money-below": "approval",
            "exact": "launched",
            "expired": "expired",
        })
    );
    let refusal = pilot
        .launch(
            &OperatorBudget {
                max_cost_micros: exact.max_cost_micros + 1,
                ..exact
            },
            NOW,
        )
        .unwrap_err();
    assert_eq!(
        refusal.to_string(),
        "max_cost_micros: the operator approves 90000001, above the manifest total 90000000; \
         a pilot launches only on the total the operator approved"
    );
}

#[test]
fn a_money_limit_is_refused_until_the_cache_write_price_is_supplied() {
    let mut manifest = prepared_manifest();
    manifest.prices.cache_write_micros_per_million = None;
    let registries = registries(&manifest, &Gate::digest_only());
    let unpriced = Pilot::validate(manifest.clone(), &registries).unwrap();
    let approved = approved_total(&manifest);
    assert_eq!(
        launch_name(&unpriced, &approved, NOW),
        "cache_write_unpriced"
    );

    manifest.prices.cache_write_micros_per_million = Some(2_500_000);
    let priced = Pilot::validate(manifest, &registries).unwrap();
    let launch = priced.launch(&approved, NOW).unwrap();
    assert_eq!(
        *launch.prices().rates(),
        TokenRates {
            fresh_input: 2_000_000,
            cache_read: 200_000,
            cache_write: 2_500_000,
            output: 10_000_000,
        },
        "the pilot keeps each rate in micros per million tokens, so cache read is not rounded"
    );
    assert_eq!(launch.prices().currency(), "USD");
    assert_eq!(
        launch.prices().revision().as_str(),
        priced.manifest().price_revision.as_str()
    );
}

#[test]
fn the_launch_refuses_an_unpinned_corpus_and_names_its_denominator() {
    let mut manifest = prepared_manifest();
    for case in &mut manifest.cases {
        case.corpus = None;
    }
    let registries = registries(&manifest, &Gate::digest_only());
    let approved = approved_total(&manifest);
    let none = Pilot::validate(manifest.clone(), &registries).unwrap();
    let refusal = none.launch(&approved, NOW).unwrap_err();
    assert_eq!(
        refusal,
        LaunchRefusal::Unpinned {
            pinned: 0,
            cases: 6
        }
    );
    assert!(
        refusal
            .to_string()
            .contains("corpus pinned for 0 of 6 cases"),
        "{refusal}"
    );

    manifest.cases[0].corpus = Some(pinned_corpus());
    let one = Pilot::validate(manifest, &registries).unwrap();
    assert_eq!(
        one.launch(&approved, NOW).unwrap_err(),
        LaunchRefusal::Unpinned {
            pinned: 1,
            cases: 6
        }
    );
}

#[test]
fn the_pilot_account_stops_admission_before_the_total_can_be_exceeded() {
    let mut manifest = prepared_manifest();
    manifest.budget.max_calls = 4;
    manifest.budget.max_processed_tokens = 1_000;
    manifest.budget.max_cost_micros = Some(100);
    manifest.trial_budget.max_cost_micros = 60;
    let pilot = Pilot::validate(
        manifest.clone(),
        &registries(&manifest, &Gate::digest_only()),
    )
    .unwrap();
    let mut account = pilot
        .launch(&approved_total(&manifest), NOW)
        .unwrap()
        .into_account();
    let first = TrialKey::new(Arm::MinimalFinalGate, "toil", 0);
    let second = TrialKey::new(Arm::GuidedFinalGate, "toil", 0);
    let spent = |calls, processed_tokens, cost_micros| Spent {
        calls,
        processed_tokens,
        cost_micros,
    };

    let held = account.reserve(&first, spent(1, 100, 50), NOW).unwrap();
    assert_eq!(
        admission_name(account.reserve(&first, spent(1, 100, 20), NOW)),
        "trial_ceiling",
        "a trial cannot hold more than its own ceiling"
    );
    assert_eq!(
        admission_name(account.reserve(&second, spent(1, 100, 51), NOW)),
        "total",
        "admission stops before the pilot total can be exceeded"
    );
    let exact = account.reserve(&second, spent(1, 100, 50), NOW).unwrap();
    assert_eq!(account.committed(), spent(2, 200, 100));
    assert_eq!(
        account.settle(held, Some(spent(1, 40, 10))).unwrap(),
        None,
        "a charge inside its hold is no overrun"
    );
    assert_eq!(account.committed(), spent(2, 140, 60));
    let refilled = account.reserve(&first, spent(1, 100, 20), NOW).unwrap();
    assert_eq!(account.trial(&first), spent(2, 140, 30));
    assert_eq!(
        account.settle(exact, None).unwrap(),
        None,
        "unknown usage consumes its whole hold"
    );
    assert_eq!(account.spent(), spent(2, 140, 60));
    assert_eq!(
        account.settle(refilled, Some(spent(1, 100, 45))).unwrap(),
        Some(spent(0, 0, 25)),
        "a charge above its hold stays visible as an overrun"
    );
    assert_eq!(account.spent(), spent(3, 240, 105));
    assert_eq!(
        admission_name(account.reserve(&second, spent(1, 1, 0), NOW)),
        "total",
        "an overrun pilot admits nothing more"
    );
    assert_eq!(
        admission_name(account.reserve(
            &TrialKey::new(Arm::MinimalFinalGate, "absent", 0),
            spent(1, 1, 1),
            NOW
        )),
        "unplanned"
    );
    assert_eq!(
        admission_name(account.reserve(
            &TrialKey::new(Arm::MinimalFinalGate, "toil", 2),
            spent(1, 1, 1),
            NOW
        )),
        "unplanned"
    );
    assert_eq!(
        admission_name(account.reserve(&first, spent(0, 0, 0), manifest.budget.expires_at_unix_ms)),
        "total"
    );
}

fn prepared_manifest() -> Manifest {
    let mut manifest = shipped_manifest();
    manifest.prices.cache_write_micros_per_million = Some(2_500_000);
    for case in &mut manifest.cases {
        case.corpus = Some(pinned_corpus());
    }
    manifest
}

fn pinned_corpus() -> Corpus {
    Corpus {
        source: Digest([0xaa; 32]),
        case: Digest([0xbb; 32]),
        acceptance: Digest([0xcc; 32]),
    }
}

fn approved_total(manifest: &Manifest) -> OperatorBudget {
    OperatorBudget {
        max_calls: manifest.budget.max_calls,
        max_processed_tokens: manifest.budget.max_processed_tokens,
        max_cost_micros: manifest.budget.max_cost_micros.unwrap(),
    }
}

fn launch_name(pilot: &Pilot, approved: &OperatorBudget, now: u64) -> &'static str {
    match pilot.launch(approved, now) {
        Ok(_) => "launched",
        Err(LaunchRefusal::Approval { .. }) => "approval",
        Err(LaunchRefusal::Expired { .. }) => "expired",
        Err(LaunchRefusal::CacheWriteUnpriced) => "cache_write_unpriced",
        Err(LaunchRefusal::Unpinned { .. }) => "unpinned",
        Err(LaunchRefusal::Price(_)) => "price",
    }
}

fn admission_name<T>(outcome: Result<T, AdmissionRefusal>) -> &'static str {
    match outcome {
        Ok(_) => "admitted",
        Err(AdmissionRefusal::Total(_)) => "total",
        Err(AdmissionRefusal::TrialCeiling { .. }) => "trial_ceiling",
        Err(AdmissionRefusal::Unplanned { .. }) => "unplanned",
        Err(AdmissionRefusal::Overflow(_)) => "overflow",
    }
}

#[test]
fn a_reduced_pilot_declares_each_omitted_kind_and_plans_only_its_cases() {
    let manifest = cve_manifest();
    let registries = registries(&manifest, &Gate::digest_only());
    let pilot = Pilot::validate(manifest.clone(), &registries).unwrap();
    assert_eq!(pilot.planned_trials(), 16);
    let launch = pilot.launch(&approved_total(&manifest), NOW).unwrap();
    assert_eq!(
        *launch.prices().rates(),
        TokenRates {
            fresh_input: 2_000_000,
            cache_read: 2_000_000,
            cache_write: 2_000_000,
            output: 10_000_000,
        }
    );
    let shipped = serde_json::to_value(&manifest).unwrap();
    type Mutation = fn(&mut Value);
    let cases: Vec<(&str, Mutation)> = vec![
        ("as-shipped", |_| {}),
        ("omission-dropped", |m| {
            m["omitted"].as_array_mut().unwrap().remove(0);
        }),
        ("omitted-and-declared", |m| {
            m["omitted"]
                .as_array_mut()
                .unwrap()
                .push(json!({"kind": "cve_repair", "reason": "declared too"}));
        }),
        ("omitted-twice", |m| {
            let again = m["omitted"][0].clone();
            m["omitted"].as_array_mut().unwrap().push(again);
        }),
        ("empty-reason", |m| m["omitted"][0]["reason"] = json!("")),
        ("unknown-key", |m| m["omitted"][0]["extra"] = json!(1)),
    ];
    let mut outcomes = serde_json::Map::new();
    for (name, mutate) in cases {
        let mut value = shipped.clone();
        mutate(&mut value);
        outcomes.insert(name.to_string(), json!(validated(&value, &registries)));
    }
    assert_eq!(
        Value::Object(outcomes),
        json!({
            "as-shipped": "validated",
            "omission-dropped": "kind_missing",
            "omitted-and-declared": "kind_declared_and_omitted",
            "omitted-twice": "kind_omitted_twice",
            "empty-reason": "empty_field",
            "unknown-key": "malformed",
        })
    );
    let full = shipped_manifest();
    assert!(full.omitted.is_empty(), "the full pilot omits no kind");
    let full_pilot = Pilot::validate(full.clone(), &registries_for_full(&full)).unwrap();
    assert_eq!(full_pilot.planned_trials(), 48);
}

fn cve_manifest() -> Manifest {
    let file =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/factory/cve-pilot.json");
    Manifest::parse(&std::fs::read(file).unwrap()).unwrap()
}

fn registries_for_full(manifest: &Manifest) -> BTreeMap<String, Profiles> {
    registries(manifest, &Gate::digest_only())
}
