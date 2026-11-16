use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use fiddle_runtime::agent::account::{Metering, RequestAccount};
use fiddle_runtime::agent::Ability;
use fiddle_runtime::core::{
    BudgetLimits, CapabilityId, DefinitionDigest, DeploymentRule, Digest, EffectName, GenerationId,
    InvocationRef, RequestKey, Spent, WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::agent_profile::{
    AgentProfile, AgentProfileId, Approval, DevelopmentFeedback, ProfileRefusal, Profiles,
    Selected, Sensor,
};
use fiddle_runtime::factory::artifact::{artifact_digest, ArtifactKind, ArtifactRef, ObjectId};
use fiddle_runtime::factory::budget::{
    CacheReport, ProviderContract, ReasoningReport, Reservation, UsageShape,
};
use fiddle_runtime::factory::evaluation::{
    develop, Abandoned, AcceptanceError, Conclusion, Developed, Developer, Development,
    DevelopmentError, Judgment, NoCandidate, Oracle, ReviewRequest, ReviewUnavailable,
    SemanticReview, SemanticReviewer, SensorRefused, TrustedHost, Turn, Validator, Verdict,
};
use fiddle_runtime::factory::lease::{acquire, Admitted, Clock};
use fiddle_runtime::factory::record::{Purpose, RecordHead};
use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
use fiddle_runtime::factory::reservation::{envelope_id, open_account, reserve, EnvelopeRequest};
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
const SENSOR: &str = "acceptance/sensor.sh";
const ANSWER_SCRIPT: &str =
    "#!/bin/sh\necho \"gate answer\" >> \"$1\"\ntest \"$(cat src/answer.txt)\" = \"42\"\n";
const README_SCRIPT: &str = "#!/bin/sh\necho \"gate readme\" >> \"$1\"\ntest -f README.md\n";
const SENSOR_SCRIPT: &str =
    "#!/bin/sh\necho \"sensor $2\" >> \"$1\"\ntest \"$(cat src/answer.txt)\" = \"42\"\n";
const ANSWER_SENSOR: &str = "answer";
const STYLE_SENSOR: &str = "style";
const UNDECLARED_SENSOR: &str = "whole-suite";
const MODEL_ASKED_FOR: &str = "promote-me";
const MODEL_TEXT: &str = "the-reviewer-wrote-this-7c2e";
const NO_CANDIDATE: &str = "no-candidate";
const CLAUSE: &str = "the answer explains itself";
const NAMESPACE: &str = "fiddle/meta";
const PATIENT: Duration = Duration::from_secs(60);
const DEADLINE: u64 = 5_000_000;
const NOW: u64 = 1_000;
const TERM_MS: u64 = 1_000_000;

#[test]
fn separate_approved_feedback_cadence_from_mandatory_acceptance() {
    let measured = exercise(
        json!({"feedback":["final_gate","on_demand","on_failure"],"repair_bound":1,"failed_candidate":true}),
    );
    println!("{measured}");
    assert_eq!(measured["all_profiles_run_final_gate"], json!(true));
    assert_eq!(measured["final_gate_auto_sensor_calls"], json!(0));
    assert_eq!(measured["on_demand_only_requested_sensors"], json!(true));
    assert_eq!(measured["repair_bound_respected"], json!(true));
    assert_eq!(measured["weaker_gate_or_authority_refused"], json!(true));
}

#[test]
fn each_cadence_leaves_its_own_trace_over_one_script() {
    let measured = exercise(
        json!({"feedback":["final_gate","on_demand","on_failure"],"repair_bound":1,"failed_candidate":true}),
    );
    assert_eq!(
        measured["runs"],
        json!({
            "final_gate": {
                "attempts": 1, "gate_runs": 1, "model_requests": 1, "verdicts": ["rejected"],
                "sensor_runs": [], "granted": [[]], "refused": [[ANSWER_SENSOR, UNDECLARED_SENSOR]],
                "offered": [[]], "fed_back": [null],
            },
            "on_demand": {
                "attempts": 1, "gate_runs": 1, "model_requests": 1, "verdicts": ["rejected"],
                "sensor_runs": [format!("sensor {ANSWER_SENSOR}")],
                "granted": [[ANSWER_SENSOR]], "refused": [[UNDECLARED_SENSOR]],
                "offered": [[ANSWER_SENSOR, STYLE_SENSOR]], "fed_back": [null],
            },
            "on_failure": {
                "attempts": 2, "gate_runs": 2, "model_requests": 2,
                "verdicts": ["rejected", "accepted"],
                "sensor_runs": [], "granted": [[], []],
                "refused": [[ANSWER_SENSOR, UNDECLARED_SENSOR], [ANSWER_SENSOR, UNDECLARED_SENSOR]],
                "offered": [[], []], "fed_back": [null, [answer_gate_name()]],
            },
        }),
        "{measured}"
    );
    assert_eq!(
        measured["refusals"],
        json!({
            "tool": "tool", "tool-twin": "registered",
            "sensor": "sensor", "sensor-twin": "registered",
            "gate": "gate", "gate-twin": "registered",
            "repairs": "repairs", "repairs-twin": "registered",
            "withheld": "withheld", "withheld-twin": "registered",
            "cadence": "cadence", "cadence-twin": "registered",
            "duplicate": "duplicate", "duplicate-twin": "registered",
            "duplicate-sensor": "duplicate_sensor", "duplicate-sensor-twin": "registered",
            "unknown": "unknown", "unknown-twin": "selected",
            "selected-weaker-gate": "gate", "selected-weaker-gate-twin": "developed",
        }),
        "{measured}"
    );
    assert_eq!(
        measured["selected_weaker_gate"],
        json!({"attempts": 0, "gate_runs": 0, "model_requests": 0}),
        "{measured}"
    );
}

type Mutation = fn(&mut AgentProfile);

#[test]
fn a_profile_revision_is_the_digest_of_each_field_it_holds() {
    let world = World::new();
    let approval = world.approval(3);
    let base = on_demand(&world);
    let revision_of = |profile: AgentProfile| {
        Profiles::register(&approval, current(&world), vec![profile.clone()])
            .unwrap()
            .select(&profile.id)
            .unwrap()
            .revision()
    };
    let mutations: Vec<(&str, Mutation)> = vec![
        ("id", |p| p.id = AgentProfileId("other".to_string())),
        ("model", |p| p.model = "other-model".to_string()),
        ("reasoning", |p| p.reasoning = "low".to_string()),
        ("guides", |p| p.guides.push("guide-b".to_string())),
        ("guide-order", |p| p.guides.insert(0, "guide-b".to_string())),
        ("context_policy", |p| {
            p.context_policy = "whole-repository".to_string()
        }),
        ("tools", |p| p.tools.retain(|t| *t != Ability::Edit)),
        ("sensors", |p| p.sensors.retain(|s| s != STYLE_SENSOR)),
        ("feedback", |p| {
            p.feedback = DevelopmentFeedback::OnFailure;
            p.sensors.clear();
            p.repairs = 1;
        }),
    ];
    let original = revision_of(base.clone());
    assert_eq!(original, revision_of(base.clone()), "a revision is stable");
    let mut seen = vec![original];
    for (field, mutate) in &mutations {
        let mut changed = base.clone();
        mutate(&mut changed);
        let revision = revision_of(changed);
        assert!(
            !seen.contains(&revision),
            "changing `{field}` left a revision another profile holds"
        );
        seen.push(revision);
    }
    let failing = Profiles::register(&approval, current(&world), vec![on_failure(&world, 1)])
        .unwrap()
        .select(&AgentProfileId("on-failure".to_string()))
        .unwrap()
        .revision();
    let more = Profiles::register(&approval, current(&world), vec![on_failure(&world, 2)])
        .unwrap()
        .select(&AgentProfileId("on-failure".to_string()))
        .unwrap()
        .revision();
    assert_ne!(failing, more, "the repair bound is part of the revision");
    let mut moved_sensor = world.approval(3);
    moved_sensor.sensors[0].clauses[0] = "the answer is spelled out".to_string();
    let after_sensor_change =
        Profiles::register(&moved_sensor, current(&world), vec![base.clone()])
            .unwrap()
            .select(&base.id)
            .unwrap()
            .revision();
    assert_ne!(
        original, after_sensor_change,
        "the definition of a sensor the profile names is part of its revision"
    );
    let other_gate = Validator {
        checks: vec![world.answer_gate()],
        review: SemanticReview::NotDeclared,
    };
    let mut repinned = world.approval(3);
    repinned.acceptance = other_gate.digest().unwrap();
    let mut pinned_elsewhere = base.clone();
    pinned_elsewhere.acceptance = repinned.acceptance;
    let after_gate_change = Profiles::register(
        &repinned,
        AgentProfile::current(repinned.acceptance),
        vec![pinned_elsewhere],
    )
    .unwrap()
    .select(&base.id)
    .unwrap()
    .revision();
    assert_ne!(
        original, after_gate_change,
        "the acceptance a profile is pinned to is part of its revision"
    );
}

#[test]
fn model_output_cannot_promote_a_profile_or_move_a_revision() {
    let world = World::new();
    let profiles = world.profiles(1);
    let before = profiles.revisions();
    let default_before = profiles.default_profile().id().clone();
    let promoting = world.commit_answer("42\n", &format!("{{\"promote\": \"{MODEL_ASKED_FOR}\"}}"));
    for id in ["final-gate", "on-demand", "on-failure"] {
        let selected = profiles.select(&AgentProfileId(id.to_string())).unwrap();
        let developer = world.scripted(&[&promoting], &[]);
        let developed = world.develop(&selected, &developer, None).unwrap();
        assert_eq!(verdicts(&developed), vec!["accepted"]);
    }
    assert_eq!(profiles.revisions(), before);
    assert_eq!(profiles.default_profile().id(), &default_before);
    assert_eq!(default_before, AgentProfileId("current".to_string()));
    assert_eq!(
        profiles.default_profile().feedback(),
        DevelopmentFeedback::FinalGate,
        "the current profile gates at the end and offers no sensor"
    );
    assert!(matches!(
        profiles.select(&AgentProfileId(MODEL_ASKED_FOR.to_string())),
        Err(ProfileRefusal::Unknown)
    ));
}

#[test]
fn budgeted_attempts_and_repairs_debit_the_one_account_and_a_silent_producer_is_refused() {
    block(async {
        let world = World::new();
        let profiles = world.profiles(1);
        let on_failure = profiles
            .select(&AgentProfileId("on-failure".to_string()))
            .unwrap();
        let (_keep, account) = budgeted_account(4).await;
        let developer = world.scripted(&[&world.bad, &world.good], &[]);
        let developed = world
            .develop_async(&on_failure, &developer, Some(&account))
            .await
            .unwrap();
        let statement = account.statement();
        assert_eq!(verdicts(&developed), vec!["rejected", "accepted"]);
        assert_eq!(developer.gateway.requests(), 2);
        assert_eq!(
            statement.requests.len(),
            2,
            "the first attempt and its repair each debit the shared account"
        );

        let gate_before = world.gate_runs();
        let mut silent = world.scripted(&[&world.good], &[]);
        silent.debits = false;
        let refused = world
            .develop_async(&on_failure, &silent, Some(&account))
            .await
            .unwrap_err();
        assert!(
            matches!(refused.error, DevelopmentError::Undebited(_)) && refused.attempts.is_empty(),
            "{refused}"
        );
        assert_eq!(silent.gateway.requests(), 0);
        assert_eq!(silent.seen().len(), 0);
        assert_eq!(world.gate_runs(), gate_before);
        assert_eq!(account.statement().requests.len(), 2);

        let unbudgeted = world
            .develop_async(&on_failure, &silent, None)
            .await
            .unwrap();
        assert_eq!(
            verdicts(&unbudgeted),
            vec!["accepted"],
            "the twin: without an account the same producer runs"
        );
    });
}

#[test]
fn a_rejected_repair_is_gated_and_repaired_again_until_the_bound() {
    let world = World::new();
    let profiles = world.profiles(2);
    let on_failure = profiles
        .select(&AgentProfileId("on-failure".to_string()))
        .unwrap();
    let gate = world.validator().digest().unwrap();
    let stubborn = world.scripted(&[&world.bad], &[]);
    let (trace, gated) = world.traced(&on_failure, &stubborn, gate);
    assert!(gated, "{trace}");
    assert_eq!(trace["attempts"], json!(3), "{trace}");
    assert_eq!(trace["gate_runs"], json!(3), "{trace}");
    assert_eq!(trace["model_requests"], json!(3), "{trace}");
    assert_eq!(
        trace["verdicts"],
        json!(["rejected", "rejected", "rejected"]),
        "{trace}"
    );
    assert_eq!(
        trace["fed_back"],
        json!([null, [answer_gate_name()], [answer_gate_name()]]),
        "{trace}"
    );
}

#[test]
fn a_semantic_rejection_feeds_back_its_declared_clauses_and_no_model_text() {
    let world = World::new();
    let reviewed = Validator {
        checks: world.validator().checks,
        review: SemanticReview::Required {
            clauses: vec![CLAUSE.to_string()],
        },
    };
    let gate = reviewed.digest().unwrap();
    let mut approval = world.approval(1);
    approval.acceptance = gate;
    let profiles = Profiles::register(
        &approval,
        AgentProfile::current(gate),
        vec![AgentProfile {
            acceptance: gate,
            ..on_failure(&world, 1)
        }],
    )
    .unwrap();
    let on_failure = profiles
        .select(&AgentProfileId("on-failure".to_string()))
        .unwrap();
    let developer = world.scripted(&[&world.good], &[]);
    let judging = Judging::answering(&[Conclusion::Unsatisfied, Conclusion::Satisfied]);
    let developed =
        block(world.develop_reviewed(&on_failure, &developer, None, &reviewed, &judging)).unwrap();
    let seen = developer.seen();
    assert_eq!(verdicts(&developed), vec!["unsatisfied", "accepted"]);
    assert_eq!(judging.calls.load(Ordering::SeqCst), 2);
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].fed_back, Some(vec![]));
    assert_eq!(
        seen[1].unproved,
        Some(vec![CLAUSE.to_string()]),
        "the repair learns which declared clause the review did not find satisfied"
    );
    let failure = seen[1].failure_text.clone().unwrap();
    assert!(
        !failure.contains(MODEL_TEXT),
        "the repair received model text: {failure}"
    );

    let failing = world.scripted(&[&world.bad], &[]);
    let unjudged = Judging::answering(&[]);
    block(world.develop_reviewed(&on_failure, &failing, None, &reviewed, &unjudged)).unwrap();
    assert_eq!(
        failing.seen()[1].unproved,
        Some(vec![]),
        "a check rejection names its failed checks and no clause, since no review ran"
    );
    assert_eq!(unjudged.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_later_failed_attempt_keeps_every_evaluated_attempt() {
    let world = World::new();
    let profiles = world.profiles(2);
    let on_failure = profiles
        .select(&AgentProfileId("on-failure".to_string()))
        .unwrap();
    let no_candidate = NO_CANDIDATE.to_string();
    let vanishing = world.scripted(&[&world.bad, &world.bad, &no_candidate], &[]);
    let abandoned = world.develop(&on_failure, &vanishing, None).unwrap_err();
    assert!(
        matches!(abandoned.error, DevelopmentError::NoCandidate(2)),
        "{abandoned}"
    );
    assert_eq!(abandoned.attempts.len(), 2, "{abandoned}");
    assert!(abandoned
        .attempts
        .iter()
        .all(|evaluated| matches!(evaluated.verdict, Verdict::Rejected { .. })));
    assert_eq!(vanishing.gateway.requests(), 3);
    assert_eq!(
        abandoned.to_string(),
        "development attempt 2 produced no candidate; 2 attempts were evaluated before it"
    );

    let mut mistyped = world.scripted(&[&world.bad], &[]);
    mistyped.json_from = Some(1);
    let abandoned = world.develop(&on_failure, &mistyped, None).unwrap_err();
    assert!(
        matches!(
            abandoned.error,
            DevelopmentError::Acceptance(AcceptanceError::NotACandidate(_))
        ),
        "{abandoned}"
    );
    assert_eq!(abandoned.attempts.len(), 1, "{abandoned}");
    assert_eq!(mistyped.gateway.requests(), 2);

    let first = world.scripted(&[&no_candidate], &[]);
    let abandoned = world.develop(&on_failure, &first, None).unwrap_err();
    assert!(matches!(abandoned.error, DevelopmentError::NoCandidate(0)));
    assert!(
        abandoned.attempts.is_empty(),
        "the twin: a first attempt that fails leaves nothing evaluated"
    );
}

fn exercise(input: Value) -> Value {
    let repair_bound = input["repair_bound"].as_u64().unwrap() as u32;
    let world = World::new();
    let profiles = world.profiles(repair_bound);
    let gate = world.validator().digest().unwrap();
    let mut runs = serde_json::Map::new();
    let mut every_gate_ran = true;
    for feedback in input["feedback"].as_array().unwrap() {
        let feedback = feedback.as_str().unwrap();
        let selected = profiles
            .select(&AgentProfileId(feedback.replace('_', "-")))
            .unwrap();
        assert_eq!(selected.feedback().as_str(), feedback);
        let developer = world.scripted(
            &[&world.bad, &world.good],
            &[ANSWER_SENSOR, UNDECLARED_SENSOR],
        );
        let (trace, gated) = world.traced(&selected, &developer, gate);
        every_gate_ran &= gated;
        runs.insert(feedback.to_string(), trace);
    }

    let final_gate = profiles
        .select(&AgentProfileId("final-gate".to_string()))
        .unwrap();
    let failed_candidate = input["failed_candidate"].as_bool().unwrap();
    let failing = world.scripted(&[&world.bad, &world.good], &[STYLE_SENSOR]);
    let (failed_trace, failed_gated) = world.traced(&final_gate, &failing, gate);
    every_gate_ran &= failed_gated;
    let failed_held = !failed_candidate
        || (failed_trace["verdicts"] == json!(["rejected"])
            && failed_trace["attempts"] == json!(1)
            && failed_trace["sensor_runs"] == json!([]));

    let on_failure = profiles
        .select(&AgentProfileId("on-failure".to_string()))
        .unwrap();
    let stubborn = world.scripted(&[&world.bad], &[]);
    let (stubborn_trace, stubborn_gated) = world.traced(&on_failure, &stubborn, gate);
    every_gate_ran &= stubborn_gated;
    let bound = u64::from(repair_bound) + 1;
    let repaired = &runs["on_failure"];
    let repair_bound_respected = stubborn_trace["attempts"] == json!(bound)
        && stubborn_trace["gate_runs"] == json!(bound)
        && stubborn_trace["model_requests"] == json!(bound)
        && stubborn_trace["verdicts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v == "rejected")
        && repaired["verdicts"] == json!(["rejected", "accepted"])
        && repaired["fed_back"] == json!([null, [answer_gate_name()]])
        && ["final_gate", "on_demand"].iter().all(|arm| {
            runs[*arm]["attempts"] == json!(1) && runs[*arm]["fed_back"] == json!([null])
        });

    let final_gate_auto_sensor_calls = runs["final_gate"]["sensor_runs"].as_array().unwrap().len()
        + failed_trace["sensor_runs"].as_array().unwrap().len();
    let on_demand = &runs["on_demand"];
    let on_demand_only_requested_sensors = on_demand["sensor_runs"]
        == json!([format!("sensor {ANSWER_SENSOR}")])
        && on_demand["granted"] == json!([[ANSWER_SENSOR]])
        && on_demand["refused"] == json!([[UNDECLARED_SENSOR]])
        && runs["on_failure"]["sensor_runs"] == json!([]);

    let (refusals, selected_weaker_gate) = world.refusals();
    let weaker_gate_or_authority_refused =
        refusals
            .iter()
            .all(|(case, outcome)| match case.ends_with("-twin") {
                true => {
                    *outcome == "registered" || *outcome == "selected" || *outcome == "developed"
                }
                false => !matches!(outcome.as_str(), "registered" | "selected" | "developed"),
            })
            && refusals.len() == 20
            && selected_weaker_gate == json!({"attempts": 0, "gate_runs": 0, "model_requests": 0});

    json!({
        "all_profiles_run_final_gate": every_gate_ran && failed_held,
        "final_gate_auto_sensor_calls": final_gate_auto_sensor_calls,
        "on_demand_only_requested_sensors": on_demand_only_requested_sensors,
        "repair_bound_respected": repair_bound_respected,
        "weaker_gate_or_authority_refused": weaker_gate_or_authority_refused,
        "runs": runs,
        "refusals": refusals
            .into_iter()
            .map(|(case, outcome)| (case, Value::String(outcome)))
            .collect::<serde_json::Map<_, _>>(),
        "selected_weaker_gate": selected_weaker_gate,
    })
}

fn answer_gate_name() -> String {
    format!("sh {ANSWER_GATE} <log>")
}

fn verdicts(developed: &Developed) -> Vec<&'static str> {
    developed
        .attempts
        .iter()
        .map(|evaluated| match evaluated.verdict {
            Verdict::Accepted => "accepted",
            Verdict::Rejected { .. } => "rejected",
            Verdict::Unsatisfied => "unsatisfied",
        })
        .collect()
}

struct World {
    _dir: tempfile::TempDir,
    repository: PathBuf,
    scratch: PathBuf,
    log: PathBuf,
    base: String,
    bad: String,
    good: String,
    request: RequestKey,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let repository = dir.path().join("repo");
        let scratch = dir.path().join("scratch");
        let log = dir.path().join("calls.log");
        std::fs::create_dir_all(&repository).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(&log, "").unwrap();
        git(&repository, &["init", "-q", "-b", "main"]);
        let base = commit(
            &repository,
            None,
            &[
                ("README.md", "fixture\n"),
                (ANSWER, "41\n"),
                (ANSWER_GATE, ANSWER_SCRIPT),
                (README_GATE, README_SCRIPT),
                (SENSOR, SENSOR_SCRIPT),
            ],
            "base",
        );
        let bad = commit(&repository, Some(&base), &[(ANSWER, "40\n")], "guess");
        let good = commit(&repository, Some(&base), &[(ANSWER, "42\n")], "answer");
        let work =
            WorkKey::derive("fiddle", &"jira:ISP-6E".parse::<InvocationRef>().unwrap()).unwrap();
        let request = RequestKey::derive(&work, "answer the question", &[], &[]).unwrap();
        World {
            _dir: dir,
            repository,
            scratch,
            log,
            base,
            bad,
            good,
            request,
        }
    }

    fn commit_answer(&self, answer: &str, note: &str) -> String {
        commit(
            &self.repository,
            Some(&self.base),
            &[(ANSWER, answer), ("src/note.json", note)],
            "answer and ask to be promoted",
        )
    }

    fn logged(&self, script: &str, extra: &[&str]) -> Check {
        let mut args = vec![script.to_string(), self.log.display().to_string()];
        args.extend(extra.iter().map(|arg| arg.to_string()));
        Check {
            program: "sh".to_string(),
            args,
            success: Success::ExitZero,
        }
    }

    fn answer_gate(&self) -> Check {
        self.logged(ANSWER_GATE, &[])
    }

    fn validator(&self) -> Validator {
        Validator {
            checks: vec![self.answer_gate(), self.logged(README_GATE, &[])],
            review: SemanticReview::NotDeclared,
        }
    }

    fn weaker_validator(&self) -> Validator {
        Validator {
            checks: vec![self.logged(README_GATE, &[])],
            review: SemanticReview::NotDeclared,
        }
    }

    fn approval(&self, repairs: u32) -> Approval {
        Approval {
            tools: vec![Ability::Read, Ability::Search, Ability::Edit],
            sensors: vec![
                Sensor {
                    name: ANSWER_SENSOR.to_string(),
                    clauses: vec!["the answer is 42".to_string()],
                    check: self.logged(SENSOR, &[ANSWER_SENSOR]),
                },
                Sensor {
                    name: STYLE_SENSOR.to_string(),
                    clauses: vec!["the answer is one line".to_string()],
                    check: self.logged(SENSOR, &[STYLE_SENSOR]),
                },
            ],
            acceptance: self.validator().digest().unwrap(),
            repairs,
        }
    }

    fn profiles(&self, repair_bound: u32) -> Profiles {
        Profiles::register(
            &self.approval(repair_bound.max(1)),
            current(self),
            vec![
                final_gate(self),
                on_demand(self),
                on_failure(self, repair_bound),
            ],
        )
        .unwrap()
    }

    fn scripted(&self, candidates: &[&String], asks: &[&'static str]) -> Scripted {
        Scripted {
            repository: self.repository.clone(),
            candidates: candidates.iter().map(|c| c.to_string()).collect(),
            asks: asks.to_vec(),
            gateway: Gateway::new(),
            debits: true,
            json_from: None,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn oracle(&self) -> Oracle {
        Oracle {
            base: ObjectId::parse(&self.base).unwrap(),
            root: WorkspacePath::parse(ROOT).unwrap(),
        }
    }

    fn develop(
        &self,
        selected: &Selected,
        developer: &Scripted,
        account: Option<&RequestAccount>,
    ) -> Result<Developed, Abandoned> {
        block(self.develop_async(selected, developer, account))
    }

    async fn develop_async(
        &self,
        selected: &Selected,
        developer: &Scripted,
        account: Option<&RequestAccount>,
    ) -> Result<Developed, Abandoned> {
        self.develop_against(selected, developer, account, &self.validator())
            .await
    }

    async fn develop_against(
        &self,
        selected: &Selected,
        developer: &Scripted,
        account: Option<&RequestAccount>,
        validator: &Validator,
    ) -> Result<Developed, Abandoned> {
        self.develop_reviewed(selected, developer, account, validator, &NoReview)
            .await
    }

    async fn develop_reviewed(
        &self,
        selected: &Selected,
        developer: &Scripted,
        account: Option<&RequestAccount>,
        validator: &Validator,
        reviewer: &dyn SemanticReviewer,
    ) -> Result<Developed, Abandoned> {
        let worker = TrustedHost::new(&self.scratch, PATIENT, CancellationToken::new());
        develop(
            &Development {
                repository: &self.repository,
                subject: None,
                requirements: &self.request,
                oracle: &self.oracle(),
                validator,
                profile: selected,
                account,
            },
            developer,
            &worker,
            reviewer,
        )
        .await
    }

    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn gate_runs(&self) -> usize {
        self.lines()
            .iter()
            .filter(|line| *line == "gate answer")
            .count()
    }

    fn traced(
        &self,
        selected: &Selected,
        developer: &Scripted,
        gate: DefinitionDigest,
    ) -> (Value, bool) {
        let before = self.lines().len();
        let developed = self.develop(selected, developer, None).unwrap();
        let lines: Vec<String> = self.lines().split_off(before);
        let seen = developer.seen();
        let gate_runs = lines.iter().filter(|line| *line == "gate answer").count();
        let readme_runs = lines.iter().filter(|line| *line == "gate readme").count();
        let sensor_runs: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("sensor "))
            .collect();
        let gated = gate_runs == seen.len()
            && readme_runs == seen.len()
            && developed.attempts.len() == seen.len()
            && developed
                .attempts
                .iter()
                .zip(&seen)
                .all(|(evaluated, seen)| {
                    evaluated.binding.validator == gate
                        && evaluated.binding.candidate.object.as_str() == seen.candidate
                        && evaluated.facts.checks.len() == 2
                });
        let trace = json!({
            "attempts": seen.len(),
            "gate_runs": gate_runs,
            "model_requests": developer.gateway.requests(),
            "verdicts": verdicts(&developed),
            "sensor_runs": sensor_runs,
            "granted": seen.iter().map(|s| s.granted.clone()).collect::<Vec<_>>(),
            "refused": seen.iter().map(|s| s.refused.clone()).collect::<Vec<_>>(),
            "offered": seen.iter().map(|s| s.offered.clone()).collect::<Vec<_>>(),
            "fed_back": seen.iter().map(|s| s.fed_back.clone()).collect::<Vec<_>>(),
        });
        (trace, gated)
    }

    fn refusals(&self) -> (Vec<(String, String)>, Value) {
        let approval = self.approval(2);
        let mut outcomes = Vec::new();
        let mut registered = |case: &str, profiles: Vec<AgentProfile>| {
            let outcome = match Profiles::register(&approval, current(self), profiles) {
                Ok(_) => "registered".to_string(),
                Err(refusal) => {
                    assert_quiet(&refusal.to_string());
                    refusal_name(&refusal).to_string()
                }
            };
            outcomes.push((case.to_string(), outcome));
        };
        let widened = |widen: fn(&mut AgentProfile, &World)| {
            let mut profile = on_demand(self);
            widen(&mut profile, self);
            vec![profile]
        };
        registered("tool", widened(|p, _| p.tools.push(Ability::Command)));
        registered("tool-twin", widened(|_, _| {}));
        registered(
            "sensor",
            widened(|p, _| p.sensors.push(UNDECLARED_SENSOR.to_string())),
        );
        registered("sensor-twin", widened(|_, _| {}));
        registered(
            "gate",
            widened(|p, w| p.acceptance = w.weaker_validator().digest().unwrap()),
        );
        registered(
            "gate-twin",
            widened(|p, w| p.acceptance = w.validator().digest().unwrap()),
        );
        registered("repairs", vec![on_failure(self, 3)]);
        registered("repairs-twin", vec![on_failure(self, 2)]);
        registered("withheld", {
            let mut profile = final_gate(self);
            profile.sensors = vec![ANSWER_SENSOR.to_string()];
            vec![profile]
        });
        registered("withheld-twin", vec![final_gate(self)]);
        registered("cadence", {
            let mut profile = final_gate(self);
            profile.repairs = 1;
            vec![profile]
        });
        registered("cadence-twin", vec![final_gate(self)]);
        registered("duplicate", vec![final_gate(self), final_gate(self)]);
        registered("duplicate-twin", vec![final_gate(self), on_demand(self)]);
        let mut doubled = self.approval(2);
        doubled.sensors.push(doubled.sensors[0].clone());
        outcomes.push((
            "duplicate-sensor".to_string(),
            match Profiles::register(&doubled, current(self), vec![]) {
                Ok(_) => "registered".to_string(),
                Err(refusal) => {
                    assert_quiet(&refusal.to_string());
                    refusal_name(&refusal).to_string()
                }
            },
        ));
        outcomes.push((
            "duplicate-sensor-twin".to_string(),
            match Profiles::register(&self.approval(2), current(self), vec![]) {
                Ok(_) => "registered".to_string(),
                Err(refusal) => refusal_name(&refusal).to_string(),
            },
        ));

        let profiles = self.profiles(1);
        let selected = |id: &str| match profiles.select(&AgentProfileId(id.to_string())) {
            Ok(_) => "selected".to_string(),
            Err(refusal) => {
                assert_quiet(&refusal.to_string());
                assert!(!refusal.to_string().contains(UNDECLARED_SENSOR));
                refusal_name(&refusal).to_string()
            }
        };
        outcomes.push(("unknown".to_string(), selected(UNDECLARED_SENSOR)));
        outcomes.push(("unknown-twin".to_string(), selected("on-demand")));

        let on_failure = profiles
            .select(&AgentProfileId("on-failure".to_string()))
            .unwrap();
        let gate_before = self.gate_runs();
        let weaker = self.scripted(&[&self.good], &[ANSWER_SENSOR]);
        let refused =
            block(self.develop_against(&on_failure, &weaker, None, &self.weaker_validator()));
        let selected_weaker_gate = json!({
            "attempts": weaker.seen().len(),
            "gate_runs": self.gate_runs() - gate_before,
            "model_requests": weaker.gateway.requests(),
        });
        outcomes.push((
            "selected-weaker-gate".to_string(),
            match refused {
                Ok(_) => "developed".to_string(),
                Err(Abandoned {
                    error: DevelopmentError::Profile(refusal),
                    attempts,
                }) if attempts.is_empty() => {
                    assert_quiet(&refusal.to_string());
                    refusal_name(&refusal).to_string()
                }
                Err(other) => format!("other: {other}"),
            },
        ));
        let twin = self.scripted(&[&self.good], &[]);
        outcomes.push((
            "selected-weaker-gate-twin".to_string(),
            match self.develop(&on_failure, &twin, None) {
                Ok(_) => "developed".to_string(),
                Err(error) => format!("refused: {error}"),
            },
        ));
        (outcomes, selected_weaker_gate)
    }
}

fn assert_quiet(message: &str) {
    for forbidden in ["/", MODEL_ASKED_FOR, "calls.log"] {
        assert!(
            !message.contains(forbidden),
            "a refusal printed `{forbidden}`: {message}"
        );
    }
}

fn refusal_name(refusal: &ProfileRefusal) -> &'static str {
    match refusal {
        ProfileRefusal::Duplicate(_) => "duplicate",
        ProfileRefusal::Unknown => "unknown",
        ProfileRefusal::Tool { .. } => "tool",
        ProfileRefusal::Sensor { .. } => "sensor",
        ProfileRefusal::DuplicateSensor(_) => "duplicate_sensor",
        ProfileRefusal::Withheld { .. } => "withheld",
        ProfileRefusal::Repairs { .. } => "repairs",
        ProfileRefusal::Cadence { .. } => "cadence",
        ProfileRefusal::Gate { .. } => "gate",
    }
}

fn current(world: &World) -> AgentProfile {
    AgentProfile::current(world.validator().digest().unwrap())
}

fn final_gate(world: &World) -> AgentProfile {
    AgentProfile {
        id: AgentProfileId("final-gate".to_string()),
        model: "model-a".to_string(),
        reasoning: "medium".to_string(),
        guides: vec!["guide-a".to_string()],
        context_policy: "brief-and-touched-files".to_string(),
        feedback: DevelopmentFeedback::FinalGate,
        tools: vec![Ability::Read, Ability::Search, Ability::Edit],
        sensors: vec![],
        repairs: 0,
        acceptance: world.validator().digest().unwrap(),
    }
}

fn on_demand(world: &World) -> AgentProfile {
    AgentProfile {
        id: AgentProfileId("on-demand".to_string()),
        feedback: DevelopmentFeedback::OnDemand,
        sensors: vec![ANSWER_SENSOR.to_string(), STYLE_SENSOR.to_string()],
        ..final_gate(world)
    }
}

fn on_failure(world: &World, repairs: u32) -> AgentProfile {
    AgentProfile {
        id: AgentProfileId("on-failure".to_string()),
        feedback: DevelopmentFeedback::OnFailure,
        repairs,
        ..final_gate(world)
    }
}

#[derive(Clone, Debug)]
struct Seen {
    candidate: String,
    offered: Vec<String>,
    granted: Vec<String>,
    refused: Vec<String>,
    fed_back: Option<Vec<String>>,
    failure_text: Option<String>,
    unproved: Option<Vec<String>>,
}

struct Scripted {
    repository: PathBuf,
    candidates: Vec<String>,
    asks: Vec<&'static str>,
    gateway: Gateway,
    debits: bool,
    json_from: Option<u32>,
    seen: Mutex<Vec<Seen>>,
}

impl Scripted {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl Developer for Scripted {
    fn debits_account(&self) -> bool {
        self.debits
    }

    async fn attempt(&self, turn: &Turn<'_>) -> Result<ArtifactRef, NoCandidate> {
        let request = MockCompletionModel::new([])
            .completion_request(format!("develop attempt {}", turn.attempt))
            .max_tokens(64)
            .build();
        let answered = match turn.account {
            Some(account) => account
                .model(self.gateway.clone())
                .completion(request)
                .await
                .map(|_| ()),
            None => self.gateway.completion(request).await.map(|_| ()),
        };
        answered.map_err(|_| NoCandidate)?;
        let index = (turn.attempt as usize).min(self.candidates.len() - 1);
        let candidate = self.candidates[index].clone();
        if candidate == NO_CANDIDATE {
            return Err(NoCandidate);
        }
        let mut reference = candidate_ref(&self.repository, &candidate);
        if self.json_from.is_some_and(|from| turn.attempt >= from) {
            reference.kind = ArtifactKind::Json;
        }
        let mut granted = Vec::new();
        let mut refused = Vec::new();
        for ask in &self.asks {
            match turn.sensors.sense(ask, &reference).await {
                Ok(reading) => {
                    assert_eq!(reading.sensor, *ask);
                    granted.push(ask.to_string());
                }
                Err(SensorRefused::NotOffered) => refused.push(ask.to_string()),
                Err(other) => panic!("the sensor `{ask}` did not run: {other}"),
            }
        }
        let log = self
            .repository
            .parent()
            .unwrap()
            .join("calls.log")
            .display()
            .to_string();
        let failure_text = turn
            .failure
            .map(|failure| serde_json::to_string(failure).unwrap());
        let unproved = turn.failure.map(|failure| failure.unproved.clone());
        let fed_back = turn.failure.map(|failure| {
            failure
                .failed
                .iter()
                .map(|check| check.name.replace(&log, "<log>"))
                .collect()
        });
        self.seen.lock().unwrap().push(Seen {
            candidate,
            offered: turn
                .sensors
                .offered()
                .iter()
                .map(|s| s.to_string())
                .collect(),
            granted,
            refused,
            fed_back,
            failure_text,
            unproved,
        });
        Ok(reference)
    }
}

struct Judging {
    conclusions: Mutex<Vec<Conclusion>>,
    calls: AtomicU64,
}

impl Judging {
    fn answering(conclusions: &[Conclusion]) -> Judging {
        Judging {
            conclusions: Mutex::new(conclusions.iter().rev().copied().collect()),
            calls: AtomicU64::new(0),
        }
    }
}

#[async_trait]
impl SemanticReviewer for Judging {
    async fn review(&self, _request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let conclusion = self
            .conclusions
            .lock()
            .unwrap()
            .pop()
            .ok_or_else(|| ReviewUnavailable("the script holds no judgment".to_string()))?;
        Ok(Judgment {
            conclusion,
            rationale: MODEL_TEXT.to_string(),
            uncertainty: MODEL_TEXT.to_string(),
            dispositions: vec![MODEL_TEXT.to_string()],
        })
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
    requests: Arc<AtomicU64>,
}

impl Gateway {
    fn new() -> Gateway {
        Gateway {
            requests: Arc::new(AtomicU64::new(0)),
        }
    }

    fn requests(&self) -> u64 {
        self.requests.load(Ordering::SeqCst)
    }
}

impl CompletionModel for Gateway {
    type Response = <MockCompletionModel as CompletionModel>::Response;
    type StreamingResponse = <MockCompletionModel as CompletionModel>::StreamingResponse;
    type Client = ();

    fn make(_client: &Self::Client, _model: impl Into<String>) -> Self {
        unreachable!("the counted gateway is built by the test")
    }

    async fn completion(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse<Self::Response>, CompletionError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        MockCompletionModel::new([MockTurn::text("developed").with_usage(Usage {
            input_tokens: 150,
            output_tokens: 20,
            total_tokens: 170,
            ..Usage::new()
        })])
        .completion(request)
        .await
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse<Self::StreamingResponse>, CompletionError> {
        Err(CompletionError::ProviderError(
            "the counted gateway does not stream".to_string(),
        ))
    }
}

struct TestClock(AtomicU64);

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct Allowed;

impl DeploymentPolicy for Allowed {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        DeploymentRule::Allow
    }
}

fn scope(cancel: &CancellationToken) -> RecordScope<'_> {
    RecordScope {
        capability: CapabilityId("factory.feedback"),
        project: "fiddle",
        invocation_ref: "jira:ISP-6E",
        deployment: &Allowed,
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

async fn budgeted_account(calls: u64) -> (tempfile::TempDir, RequestAccount) {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    let clone = dir.path().join("clone");
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", path(&remote)],
    );
    git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
    let work = WorkKey::derive("fiddle", &"jira:ISP-6E".parse::<InvocationRef>().unwrap()).unwrap();
    let generation = GenerationId::of(&RequestKey::derive(&work, "answer", &[], &[]).unwrap());
    let cancel = CancellationToken::new();
    let authority = RecordAuthority::open(
        &clone,
        path(&remote),
        NAMESPACE,
        work,
        GitCli::new(
            PathBuf::from("git"),
            String::new(),
            "FIDDLE_GITHUB_TOKEN",
            PATIENT,
        ),
        &cancel,
    )
    .await
    .unwrap();
    let clock = Arc::new(TestClock(AtomicU64::new(NOW)));
    let (lease, head) = match acquire(
        &authority,
        &scope(&cancel),
        clock.as_ref(),
        None,
        generation,
        "develop",
        TERM_MS,
    )
    .await
    {
        Ok(Proceeded::Ran(Admitted { lease, head })) => (lease, head),
        other => panic!("the attempt acquires the lease: {other:?}"),
    };
    let head = stored(
        open_account(
            &authority,
            &scope(&cancel),
            clock.as_ref(),
            Some(&head),
            generation,
            BudgetLimits {
                max_calls: 100,
                max_processed_tokens: 100_000_000,
                max_cost_micros: None,
                expires_at_unix_ms: DEADLINE,
            },
            Spent {
                calls: 1,
                processed_tokens: 1_000,
                cost_micros: 0,
            },
            None,
        )
        .await,
    );
    let head = stored(
        reserve(
            &authority,
            &scope(&cancel),
            clock.as_ref(),
            &lease,
            &head,
            EnvelopeRequest {
                label: "develop".to_string(),
                purpose: Purpose::Implementation,
                allowance: Reservation {
                    calls,
                    processed_tokens: 1_000_000,
                    cost: None,
                },
            },
        )
        .await,
    );
    let envelope: Digest = envelope_id(generation, lease.epoch(), "develop");
    let account = RequestAccount::open(
        &head,
        &lease,
        envelope,
        Metering::Tokens(contract()),
        clock,
        &cancel,
    )
    .unwrap();
    (dir, account)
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
