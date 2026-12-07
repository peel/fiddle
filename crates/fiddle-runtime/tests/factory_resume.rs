use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use fiddle_runtime::agent::account::{Metering, RequestAccount};
use fiddle_runtime::core::{
    BudgetLimits, CapabilityId, DefinitionDigest, DeploymentRule, Digest, EffectName, FactBinding,
    GenerationId, HumanDecisionRequirement, InvocationRef, ProducerProfile, RequestKey, Spent,
    WorkKey,
};
use fiddle_runtime::effect::{
    install, AdapterError, AuthorizedEffect, DeploymentPolicy, DynEffect, EffectContext,
    EffectDescriptor, EffectError, EffectOutcome, EffectPhase, EffectTrace, ExecutionStep,
    Executor, IntegrationOperation, ObservedState, StepParams,
};
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::agent_profile::{
    AgentProfile, Approval, DevelopmentFeedback, Profiles,
};
use fiddle_runtime::factory::artifact::{ArtifactKind, ObjectId};
use fiddle_runtime::factory::budget::{
    CacheReport, ProviderContract, ReasoningReport, Reservation, UsageShape,
};
use fiddle_runtime::factory::claim::{ClaimPhase, Delivery, Inspection};
use fiddle_runtime::factory::effect_delivery::{Barrier, ByClaim, Grant, GrantView};
use fiddle_runtime::factory::evaluation::{
    Conclusion, Draft as Drafted, Drafter, Judgment, Oracle, ReviewRequest, ReviewUnavailable,
    SemanticReview, SemanticReviewer, TrustedHost, Validator,
};
use fiddle_runtime::factory::fan_out::{FanOutError, JoinPolicy, Partial, Selection};
use fiddle_runtime::factory::lease::Clock;
use fiddle_runtime::factory::lease::{acquire, renew, Admitted, LeaseError};
use fiddle_runtime::factory::plan::{
    branch, fan_out, step, Given, Plan, PlanError, PureStep, StepFailure,
};
use fiddle_runtime::factory::record::Purpose;
use fiddle_runtime::factory::record::{
    ClaimEntry, CompareResult, GenerationEntry, LeaseEntry, OutputBinding, WorkRecord,
    RECORD_SCHEMA,
};
use fiddle_runtime::factory::record_authority::Proceeded;
use fiddle_runtime::factory::record_authority::{RecordAuthority, RecordScope};
use fiddle_runtime::factory::registry::{
    CapabilityDescriptor, ContractRequirements, EffectAuthority,
};
use fiddle_runtime::factory::reservation::{
    envelope_id, open_account, reserve, EnvelopeRequest, ReservationError,
};
use fiddle_runtime::factory::retain::{retain, supersede, RetainError, Retention};
use fiddle_runtime::factory::runner::{
    self, Acceptance, Admission, Blocking, Budget, BuildClaimed, BuildEffect, ClaimedDestination,
    Delivered, DeliveryClass, Lapse, Ran, RunError, Tail, TailEffect, TailStep, Work,
};
use fiddle_runtime::factory::scheduler::Pools;
use fiddle_runtime::factory::sources::Observed;
use fiddle_runtime::git::GitCli;
use fiddle_runtime::workspace::WorkspacePath;
use rig_core::completion::{
    CompletionError, CompletionModel, CompletionRequest, CompletionResponse, Usage,
};
use rig_core::streaming::StreamingCompletionResponse;
use rig_core::test_utils::{MockCompletionModel, MockTurn};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const NAMESPACE: &str = "fiddle/meta";
const INVOCATION: &str = "jira:ISP-86";
const CAPABILITY: &str = "fixture.resume";
const PUBLISH: &str = "fixture.resume_publish";
const LINK: &str = "fixture.resume_tracker_link";
const UNDECLARED: &str = "fixture.resume_undeclared";
const CLAIMED: &str = "fixture.resume_claimed_publish";
const UNREGISTERED: &str = "fixture.resume_claimed_unregistered";
const DISPLACING: &str = "fixture.resume_claimed_displacing";
const TOUCHING: &str = "fixture.resume_claimed_touching";
const ORACLE_ROOT: &str = "tests/acceptance";
const CHECK: &str = "tests/acceptance/check.sh";
const REQUIREMENT: &str = "answer the brief";
const CHANGED_REQUIREMENT: &str = "answer the brief in words";
const ANSWER: &str = "42";
const DRAFT: &str = "41";
const ISSUE: &str = "tracker/issue";
const PATIENT: Duration = Duration::from_secs(60);

const INSTALLED: &[EffectDescriptor] = &[
    EffectDescriptor {
        name: PUBLISH,
        minimum: HumanDecisionRequirement::Automatic,
        construct: unshipped,
    },
    EffectDescriptor {
        name: LINK,
        minimum: HumanDecisionRequirement::Automatic,
        construct: unshipped,
    },
    EffectDescriptor {
        name: UNDECLARED,
        minimum: HumanDecisionRequirement::Automatic,
        construct: unshipped,
    },
    EffectDescriptor {
        name: CLAIMED,
        minimum: HumanDecisionRequirement::Automatic,
        construct: unshipped,
    },
    EffectDescriptor {
        name: DISPLACING,
        minimum: HumanDecisionRequirement::Automatic,
        construct: unshipped,
    },
    EffectDescriptor {
        name: TOUCHING,
        minimum: HumanDecisionRequirement::Automatic,
        construct: unshipped,
    },
];

#[test]
fn execute_only_missing_or_invalid_nodes_on_a_fresh_attempt() {
    let measured = exercise(
        json!({"first_tail_failure":"tracker-link","restart":true,"control_changes_requirement":true}),
    );
    assert_eq!(measured["retry_producer_calls"], json!(0), "{measured:#}");
    assert_eq!(measured["retry_evaluator_calls"], json!(0), "{measured:#}");
    assert_eq!(
        measured["retry_tail_completed"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["changed_requirement_new_generation"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["partial_transcript_reused"],
        json!(false),
        "{measured:#}"
    );
}

#[test]
fn a_fresh_attempt_counts_each_boundary_and_finishes_from_the_retained_candidate() {
    let measured = exercise(
        json!({"first_tail_failure":"tracker-link","restart":true,"control_changes_requirement":true}),
    );
    assert_eq!(
        measured["calls"],
        json!({
            "first": {"model": 1, "checks": 1, "reviews": 1, "publish": 1, "link": 1},
            "retry": {"model": 0, "checks": 0, "reviews": 0, "publish": 0, "link": 1},
            "changed": {"model": 1, "checks": 1, "reviews": 1, "publish": 1, "link": 1},
            "interrupted": {"model": 1, "checks": 0, "reviews": 0, "publish": 0, "link": 0},
            "restarted": {"model": 1, "checks": 1, "reviews": 1, "publish": 1, "link": 1},
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["first_outcome"],
        json!("effect:tracker-link"),
        "{measured:#}"
    );
    assert_eq!(
        measured["retry"],
        json!({
            "executed": [],
            "reused": ["implement"],
            "evaluation": {"node": "implement/acceptance", "reused": true},
            "effects": [
                {"node": "implement/publish", "reused": true},
                {"node": "implement/tracker-link", "reused": false},
            ],
            "same_generation": true,
            "candidate_is_the_published_one": true,
            "candidate_is_the_first_retained_one": true,
            "local_state_removed": true,
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["changed"],
        json!({
            "executed": ["implement"],
            "reused": [],
            "evaluation": {"node": "implement/acceptance", "reused": false},
            "generations_differ": true,
            "earlier_generation_kept": true,
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["interrupted"],
        json!({
            "outcome": "step",
            "record_refs": 0,
            "transcript_left": true,
            "restart_executed": ["implement"],
            "restart_answer": ANSWER,
        }),
        "{measured:#}"
    );
}

#[test]
fn retain_an_agent_output_before_a_later_step_fails() {
    let world = World::new();
    let switch = world.dir.path().join("later-step-fails");
    std::fs::write(&switch, "fail\n").unwrap();
    let before = world.calls();
    let first_attempt = world.attempt("first");
    let first = go(Order {
        world: &world,
        attempt: &first_attempt,
        requirement: REQUIREMENT,
        plan: implemented_then_flaky(&world.model(&first_attempt, Mode::Answer), &switch),
        accepted: true,
        tail: vec![],
        declared: vec![],
        labelled: None,
        facts: vec![],
        budget: None,
    });
    let after_first = world.calls();
    std::fs::remove_dir_all(&first_attempt.clone).unwrap();
    std::fs::remove_file(&switch).unwrap();
    let retry_attempt = world.attempt("retry");
    let retry = go(Order {
        world: &world,
        attempt: &retry_attempt,
        requirement: REQUIREMENT,
        plan: implemented_then_flaky(&world.model(&retry_attempt, Mode::Answer), &switch),
        accepted: true,
        tail: vec![],
        declared: vec![],
        labelled: None,
        facts: vec![],
        budget: None,
    });
    let after_retry = world.calls();
    assert_eq!(
        json!({
            "first": outcome(&first),
            "first_calls": after_first.since(before),
            "retry": outcome(&retry),
            "retry_calls": after_retry.since(after_first),
            "retry_executed": retry.as_ref().map(|ran| names(&ran.executed)).unwrap_or_default(),
            "retry_reused": retry.as_ref().map(|ran| names(&ran.reused)).unwrap_or_default(),
        }),
        json!({
            "first": "step",
            "first_calls": {"model": 1, "checks": 0, "reviews": 0, "publish": 0, "link": 0},
            "retry": "ran",
            "retry_calls": {"model": 0, "checks": 1, "reviews": 1, "publish": 0, "link": 0},
            "retry_executed": ["check"],
            "retry_reused": ["implement"],
        })
    );
}

#[test]
fn rerun_a_node_whose_required_fact_changed_and_keep_the_superseded_output_auditable() {
    let changed = rerun_with_fact(
        &|model: &Model| implemented_against_the_issue(model),
        issue_at("r1", "the issue asks for 42"),
        issue_at("r2", "the issue asks for 42 in words"),
    );
    assert_eq!(
        changed,
        json!({
            "first": "ran",
            "retry": "ran",
            "retry_model": 1,
            "retained_fact_is_current": true,
            "earlier_fact_in_history": true,
            "facts_on_other_nodes": 0,
            "bindings_per_node": 1,
        }),
        "{changed:#}"
    );
    let moved = rerun_with_fact(
        &|model: &Model| implemented_against_the_issue(model),
        issue_at("r1", "the issue asks for 42"),
        issue_at("r2", "the issue asks for 42"),
    );
    assert_eq!(
        moved,
        json!({
            "first": "ran",
            "retry": "ran",
            "retry_model": 0,
            "retained_fact_is_current": false,
            "earlier_fact_in_history": true,
            "facts_on_other_nodes": 0,
            "bindings_per_node": 1,
        }),
        "{moved:#}"
    );
    let after_branch = rerun_with_fact(
        &|_: &Model| read_after_branch(),
        issue_at("r1", "the issue asks for 42"),
        issue_at("r2", "the issue asks for 42"),
    );
    assert_eq!(after_branch["retry"], json!("ran"), "{after_branch:#}");
    assert_eq!(
        after_branch["bindings_per_node"],
        json!(1),
        "{after_branch:#}"
    );
    assert_eq!(
        after_branch["facts_on_other_nodes"],
        json!(0),
        "{after_branch:#}"
    );
}

fn rerun_with_fact(
    plan: &dyn Fn(&Model) -> Result<Plan<Value>, PlanError>,
    first_fact: FactBinding,
    retry_fact: FactBinding,
) -> Value {
    let world = World::new();
    let node = match plan(&world.model(&world.attempt("probe"), Mode::Answer)) {
        Ok(plan) => plan.nodes().last().unwrap().path.as_str().to_string(),
        Err(error) => panic!("{error}"),
    };
    let order = |attempt, fact: &FactBinding| Order {
        world: &world,
        attempt,
        requirement: REQUIREMENT,
        plan: plan(&world.model(attempt, Mode::Answer)),
        accepted: true,
        tail: vec![],
        declared: vec![],
        labelled: None,
        facts: vec![fact.clone()],
        budget: None,
    };
    let first_attempt = world.attempt("first");
    let first = go(order(&first_attempt, &first_fact));
    let before_retry = world.calls();
    let retry_attempt = world.attempt("retry");
    let retry = go(order(&retry_attempt, &retry_fact));
    let after_retry = world.calls();
    let history = world.record_history();
    let bound_facts = |record: &Value| -> Vec<Value> {
        record["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|output| output["key"]["node"] == json!(node))
            .flat_map(|output| output["facts"].as_array().unwrap().clone())
            .collect()
    };
    let current = bound_facts(&history[0]);
    let digest = |fact: &FactBinding| serde_json::to_value(fact).unwrap()["digest"].clone();
    let retry_value = serde_json::to_value(&retry_fact).unwrap();
    json!({
        "first": outcome(&first),
        "retry": outcome(&retry),
        "retry_model": after_retry.model - before_retry.model,
        "retained_fact_is_current": current == vec![retry_value],
        "earlier_fact_in_history": history
            .iter()
            .any(|record| bound_facts(record).iter().any(|fact| fact["digest"] == digest(&first_fact) && fact["revision"] == json!(first_fact.revision))),
        "facts_on_other_nodes": history[0]["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|output| output["key"]["node"] != json!(node))
            .map(|output| output["facts"].as_array().unwrap().len())
            .sum::<usize>(),
        "bindings_per_node": history[0]["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|output| output["key"]["node"] == json!(node))
            .count(),
    })
}

#[test]
fn rerun_a_dependent_node_when_its_upstream_output_changes() {
    let measured = |retry_fact: FactBinding| {
        let world = World::new();
        let order = |attempt, fact: &FactBinding| Order {
            world: &world,
            attempt,
            requirement: REQUIREMENT,
            plan: implemented_then_derived(&world.model(attempt, Mode::Numbered)),
            accepted: true,
            tail: vec![],
            declared: vec![],
            labelled: None,
            facts: vec![fact.clone()],
            budget: None,
        };
        let first_attempt = world.attempt("first");
        let first = go(order(
            &first_attempt,
            &issue_at("r1", "the issue asks for 42"),
        ));
        let before = world.calls();
        let retry_attempt = world.attempt("retry");
        let retry = go(order(&retry_attempt, &retry_fact));
        let answer = |node: &str| {
            let ran = retry.as_ref().ok()?;
            let binding = ran
                .outputs
                .iter()
                .find(|output| output.key.node.as_str() == node)?;
            let json = binding
                .artifacts
                .iter()
                .find(|artifact| artifact.kind == ArtifactKind::Json)?;
            let bytes = git_bytes(
                &retry_attempt.clone,
                &["cat-file", "blob", json.object.as_str()],
            );
            serde_json::from_slice::<Value>(&bytes).ok()
        };
        let draft = answer("implement");
        let derived = answer("derive");
        json!({
            "first": outcome(&first),
            "retry": outcome(&retry),
            "retry_model": world.calls().model - before.model,
            "retry_executed": retry.as_ref().map(|ran| names(&ran.executed)).unwrap_or_default(),
            "draft": draft.as_ref().map(|draft| draft["answer"].clone()),
            "derived_from_the_retained_draft": draft.is_some()
                && derived.as_ref().map(|derived| derived["from"].clone())
                    == draft.as_ref().map(|draft| draft["answer"].clone()),
        })
    };
    assert_eq!(
        json!({
            "changed": measured(issue_at("r2", "the issue asks for 42 in words")),
            "moved": measured(issue_at("r2", "the issue asks for 42")),
        }),
        json!({
            "changed": {
                "first": "ran",
                "retry": "ran",
                "retry_model": 1,
                "retry_executed": ["implement", "derive"],
                "draft": "42 draft 2",
                "derived_from_the_retained_draft": true,
            },
            "moved": {
                "first": "ran",
                "retry": "ran",
                "retry_model": 0,
                "retry_executed": [],
                "draft": "42 draft 1",
                "derived_from_the_retained_draft": true,
            },
        })
    );
}

#[test]
fn refreshing_only_a_fact_binding_reassesses_before_the_downstream_agent() {
    let world = World::new();
    let observed = |revision: &str, text: &str, note: &str| {
        let content = json!({"text": text, "note": note});
        Observed {
            binding: FactBinding::observe(ISSUE, revision, &serde_json::to_vec(&content).unwrap())
                .unwrap(),
            content,
            directions: vec![],
        }
    };
    let run = |attempt: &Attempt, mode: Mode, fact: &Observed| {
        let plan = step("read", ReadBrief).and_then(|read| {
            read.then("implement", Implement(world.model(attempt, mode)))
                .map(|flow| Plan::new(brief(), flow).erase())
        });
        go_observing(
            Order {
                world: &world,
                attempt,
                requirement: REQUIREMENT,
                plan,
                accepted: true,
                tail: vec![],
                declared: vec![],
                labelled: None,
                facts: vec![fact.binding.clone()],
                budget: None,
            },
            AgentProfile::current,
            None,
            std::slice::from_ref(fact),
        )
    };
    let first_attempt = world.attempt("first");
    let first = run(
        &first_attempt,
        Mode::Answer,
        &observed("r1", ANSWER, "first note"),
    );
    assert_eq!(outcome(&first), "ran", "{first:?}");
    let calls = world.calls().model;
    let retry_attempt = world.attempt("fact-only");
    let refreshed = observed("r2", ANSWER, "changed note, same answer");
    let retry = run(&retry_attempt, Mode::Interrupt, &refreshed);
    assert_eq!(outcome(&retry), "ran", "{retry:?}");
    assert_eq!(world.calls().model - calls, 0);
    let retry = retry.unwrap();
    assert_eq!(names(&retry.executed), vec!["read"]);
    assert_eq!(names(&retry.reused), vec!["implement"]);
    assert_eq!(retry.generation, first.unwrap().generation);
    let read = retry
        .outputs
        .iter()
        .find(|output| output.key.node.as_str() == "read")
        .unwrap();
    assert_eq!(read.facts, vec![refreshed.binding]);

    let changed_attempt = world.attempt("changed-answer");
    let changed = run(
        &changed_attempt,
        Mode::Answer,
        &observed("r3", "43", "new answer"),
    );
    assert_eq!(world.calls().model - calls, 1, "{changed:?}");
    assert_eq!(
        read_lines(&world.model(&changed_attempt, Mode::Answer).log)
            .last()
            .map(String::as_str),
        Some("43")
    );
}

struct ReadBrief;

impl PureStep for ReadBrief {
    type Input = Brief;
    type Output = Brief;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![ISSUE.to_string()],
            ..requirements("read the answer from the observed issue")
        }
    }

    fn run(&self, _input: Brief) -> Result<Brief, StepFailure> {
        Err(StepFailure("the read needs its observed issue".to_string()))
    }

    fn run_given(&self, _input: Brief, given: &Given<'_>) -> Result<Brief, StepFailure> {
        given.typed(ISSUE)
    }
}

fn retried_after_a_fact_change(plan: &dyn Fn(&Model) -> Result<Plan<Value>, PlanError>) -> Value {
    let world = World::new();
    let order = |attempt, fact: FactBinding| Order {
        world: &world,
        attempt,
        requirement: REQUIREMENT,
        plan: plan(&world.model(attempt, Mode::Numbered)),
        accepted: true,
        tail: vec![],
        declared: vec![],
        labelled: None,
        facts: vec![fact],
        budget: None,
    };
    let first_attempt = world.attempt("first");
    let first = go(order(
        &first_attempt,
        issue_at("r1", "the issue asks for 42"),
    ));
    let before = world.calls();
    let retry_attempt = world.attempt("retry");
    let retry = go(order(
        &retry_attempt,
        issue_at("r2", "the issue asks for 42 in words"),
    ));
    let mut outputs = serde_json::Map::new();
    for output in retry
        .as_ref()
        .map(|ran| ran.outputs.clone())
        .unwrap_or_default()
    {
        if let Some(json) = output
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == ArtifactKind::Json)
        {
            let bytes = git_bytes(
                &retry_attempt.clone,
                &["cat-file", "blob", json.object.as_str()],
            );
            outputs.insert(
                output.key.node.as_str().to_string(),
                serde_json::from_slice(&bytes).unwrap(),
            );
        }
    }
    let mut bindings = serde_json::Map::new();
    let current = generation(REQUIREMENT);
    for output in retained_bindings(&world, &retry_attempt.clone) {
        if output.key.generation == current {
            let count = bindings
                .entry(output.key.node.as_str().to_string())
                .or_insert(json!(0));
            *count = json!(count.as_u64().unwrap() + 1);
        }
    }
    json!({
        "first": outcome(&first),
        "retry": outcome(&retry),
        "retry_model": world.calls().model - before.model,
        "retry_executed": retry.as_ref().map(|ran| names(&ran.executed)).unwrap_or_default(),
        "retry_reused": retry.as_ref().map(|ran| names(&ran.reused)).unwrap_or_default(),
        "outputs": outputs,
        "bindings": bindings,
    })
}

#[test]
fn rerun_every_hop_after_an_upstream_change_and_stop_where_an_output_holds() {
    let chain = retried_after_a_fact_change(&|model: &Model| chained(model));
    assert_eq!(
        chain,
        json!({
            "first": "ran",
            "retry": "ran",
            "retry_model": 1,
            "retry_executed": ["implement", "derive", "finish"],
            "retry_reused": [],
            "outputs": {
                "implement": {"answer": "42 draft 2"},
                "derive": {"answer": "42", "from": "42 draft 2"},
                "finish": {"answer": "42", "from": "42 draft 2 finished"},
            },
            "bindings": {"implement": 1, "derive": 1, "finish": 1, "finish/acceptance": 1},
        }),
        "{chain:#}"
    );
    let cutoff = retried_after_a_fact_change(&|model: &Model| cut_off(model));
    assert_eq!(
        cutoff,
        json!({
            "first": "ran",
            "retry": "ran",
            "retry_model": 1,
            "retry_executed": ["implement", "settle"],
            "retry_reused": ["finish"],
            "outputs": {
                "implement": {"answer": "42 draft 2"},
                "settle": {"answer": "42", "from": "settled"},
                "finish": {"answer": "42", "from": "settled finished"},
            },
            "bindings": {"implement": 1, "settle": 1, "finish": 1, "finish/acceptance": 1},
        }),
        "{cutoff:#}"
    );
}

#[test]
fn rerun_fan_out_lanes_and_their_join_after_an_upstream_change() {
    let fan = retried_after_a_fact_change(&|model: &Model| fanned(model));
    assert_eq!(
        fan,
        json!({
            "first": "ran",
            "retry": "ran",
            "retry_model": 1,
            "retry_executed": ["implement", "lanes/0/polish", "lanes/1/polish", "join"],
            "retry_reused": [],
            "outputs": {
                "implement": [{"answer": "42 draft 2"}, {"answer": "42 fixed"}],
                "lanes/0/polish": {"answer": "42 draft 2 polished"},
                "lanes/1/polish": {"answer": "42 fixed polished"},
                "join": {"answer": "42", "from": "42 draft 2 polished | 42 fixed polished"},
            },
            "bindings": {
                "implement": 1,
                "lanes/0/polish": 1,
                "lanes/1/polish": 1,
                "join": 1,
                "join/acceptance": 1,
            },
        }),
        "{fan:#}"
    );
}

#[test]
fn name_whether_a_lost_or_an_unreadable_artifact_blocks_the_run() {
    let blocked = |damage: &str| {
        let world = World::new();
        let attempt = world.attempt("first");
        let order = || Order {
            world: &world,
            attempt: &attempt,
            requirement: REQUIREMENT,
            plan: echoed(),
            accepted: false,
            tail: vec![],
            declared: vec![],
            labelled: None,
            facts: vec![],
            budget: None,
        };
        let first = go(order());
        let json = retained_bindings(&world, &attempt.clone)
            .into_iter()
            .flat_map(|output| output.artifacts)
            .find(|artifact| artifact.kind == ArtifactKind::Json)
            .unwrap();
        let object = json.object.as_str();
        let loose = attempt
            .clone
            .join(".git/objects")
            .join(&object[..2])
            .join(&object[2..]);
        match damage {
            "lost" => std::fs::remove_file(&loose).unwrap(),
            "unreadable" => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
                std::fs::write(&loose, b"not a git object").unwrap();
            }
            _ => {}
        }
        let retry = go(order());
        json!({"first": outcome(&first), "retry": outcome(&retry)})
    };
    assert_eq!(
        json!({
            "lost": blocked("lost"),
            "unreadable": blocked("unreadable"),
            "intact": blocked("intact"),
        }),
        json!({
            "lost": {"first": "ran", "retry": "blocked:lost"},
            "unreadable": {"first": "ran", "retry": "blocked:unreadable"},
            "intact": {"first": "ran", "retry": "ran"},
        })
    );
}

#[test]
fn supersede_only_a_held_output_of_an_offered_node() {
    let world = World::new();
    let attempt = world.attempt("first");
    let first = go(Order {
        world: &world,
        attempt: &attempt,
        requirement: REQUIREMENT,
        plan: implemented_against_the_issue(&world.model(&attempt, Mode::Answer)),
        accepted: true,
        tail: vec![],
        declared: vec![],
        labelled: None,
        facts: vec![issue_at("r1", "the issue asks for 42")],
        budget: None,
    });
    assert_eq!(outcome(&first), "ran");
    let cancel = CancellationToken::new();
    let authority = block(RecordAuthority::open(
        &attempt.clone,
        path(&world.remote),
        NAMESPACE,
        work_key(),
        record_git(),
        &cancel,
    ))
    .unwrap();
    let scope = RecordScope {
        capability: CapabilityId(CAPABILITY),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: &Allowed,
        cancel: &cancel,
    };
    let observed = block(authority.read(&cancel)).unwrap().unwrap();
    let held = observed
        .record()
        .outputs
        .iter()
        .find(|output| output.key.node.as_str() == "implement")
        .unwrap()
        .clone();
    let replacement = OutputBinding {
        facts: vec![issue_at("r2", "the issue asks for 43")],
        ..held.clone()
    };
    let mut elsewhere = replacement.clone();
    elsewhere.key.node = fiddle_runtime::core::NodeId::parse("elsewhere").unwrap();
    let named = |retention: Result<Retention, RetainError>| match retention {
        Ok(Retention::Retained(_)) => "retained".to_string(),
        Ok(Retention::Conflict { .. }) => "conflict".to_string(),
        Err(RetainError::NotSuperseded { .. }) => "not_superseded".to_string(),
        Err(RetainError::ConflictingOutput { .. }) => "conflicting_output".to_string(),
        Err(other) => format!("other: {other}"),
    };
    let unheld = named(block(supersede(
        &authority,
        &scope,
        &observed,
        std::slice::from_ref(&replacement),
        std::slice::from_ref(&replacement),
    )));
    let unreplaced = named(block(supersede(
        &authority,
        &scope,
        &observed,
        std::slice::from_ref(&held),
        &[elsewhere],
    )));
    let unmarked = named(block(retain(
        &authority,
        &scope,
        Some(&observed),
        std::slice::from_ref(&replacement),
    )));
    let unchanged =
        block(authority.read(&cancel)).unwrap().unwrap().revision() == observed.revision();
    let twin = named(block(supersede(
        &authority,
        &scope,
        &observed,
        std::slice::from_ref(&held),
        std::slice::from_ref(&replacement),
    )));
    let after = block(authority.read(&cancel)).unwrap().unwrap();
    let stale = named(block(supersede(
        &authority,
        &scope,
        &observed,
        std::slice::from_ref(&held),
        std::slice::from_ref(&replacement),
    )));
    assert_eq!(
        json!({
            "unheld": unheld,
            "unreplaced": unreplaced,
            "unmarked": unmarked,
            "refusals_left_the_record": unchanged,
            "twin": twin,
            "twin_holds_only_the_replacement": after.record().outputs.contains(&replacement)
                && !after.record().outputs.contains(&held),
            "stale": stale,
        }),
        json!({
            "unheld": "not_superseded",
            "unreplaced": "not_superseded",
            "unmarked": "conflicting_output",
            "refusals_left_the_record": true,
            "twin": "retained",
            "twin_holds_only_the_replacement": true,
            "stale": "conflict",
        })
    );
}

#[test]
fn evaluate_again_when_a_host_check_program_changes() {
    let measured = |changed: bool| {
        let world = World::new();
        world.write_gate(&[]);
        std::fs::write(world.tracker_down(), "down\n").unwrap();
        let order = |attempt| Order {
            world: &world,
            attempt,
            requirement: REQUIREMENT,
            plan: implemented(&world.model(attempt, Mode::Answer)),
            accepted: true,
            tail: delivering(),
            declared: vec![PUBLISH, LINK],
            labelled: None,
            facts: vec![],
            budget: None,
        };
        let first_attempt = world.attempt("first");
        let first = go(order(&first_attempt));
        std::fs::remove_file(world.tracker_down()).unwrap();
        if changed {
            world.write_gate(&["true"]);
        }
        let before = world.calls();
        let retry_attempt = world.attempt("retry");
        let retry = go(order(&retry_attempt));
        json!({
            "first": outcome(&first),
            "retry": outcome(&retry),
            "retry_calls": world.calls().since(before),
            "evaluation_reused": retry.as_ref().ok().and_then(|ran| ran.evaluation.as_ref()).map(|stage| stage.reused),
        })
    };
    assert_eq!(
        json!({"changed": measured(true), "unchanged": measured(false)}),
        json!({
            "changed": {
                "first": "effect:tracker-link",
                "retry": "ran",
                "retry_calls": {"model": 0, "checks": 1, "reviews": 1, "publish": 0, "link": 1},
                "evaluation_reused": false,
            },
            "unchanged": {
                "first": "effect:tracker-link",
                "retry": "ran",
                "retry_calls": {"model": 0, "checks": 0, "reviews": 0, "publish": 0, "link": 1},
                "evaluation_reused": true,
            },
        })
    );
}

#[test]
fn a_profile_the_runner_cannot_honour_is_refused_before_any_step_runs() {
    fn pinned_elsewhere(_: DefinitionDigest) -> AgentProfile {
        AgentProfile::current(DefinitionDigest(Digest::of_fields("another.gate", &[])))
    }
    fn repairing(gate: DefinitionDigest) -> AgentProfile {
        AgentProfile {
            feedback: DevelopmentFeedback::OnFailure,
            repairs: 1,
            ..AgentProfile::current(gate)
        }
    }
    fn sensing(gate: DefinitionDigest) -> AgentProfile {
        AgentProfile {
            feedback: DevelopmentFeedback::OnDemand,
            ..AgentProfile::current(gate)
        }
    }
    let cases: [(&str, Chosen); 4] = [
        ("pinned-elsewhere", pinned_elsewhere),
        ("on-failure", repairing),
        ("on-demand", sensing),
        ("current", AgentProfile::current),
    ];
    let mut measured = serde_json::Map::new();
    for (case, chosen) in cases {
        let world = World::new();
        let attempt = world.attempt("first");
        let before = world.calls();
        let ran = go_as(
            Order {
                world: &world,
                attempt: &attempt,
                requirement: REQUIREMENT,
                plan: implemented(&world.model(&attempt, Mode::Answer)),
                accepted: true,
                tail: delivering(),
                declared: vec![PUBLISH, LINK],
                labelled: None,
                facts: vec![],
                budget: None,
            },
            chosen,
        );
        measured.insert(
            case.to_string(),
            json!({
                "outcome": outcome(&ran),
                "calls": world.calls().since(before),
                "record_refs": world.record_refs(),
            }),
        );
    }
    let untouched = json!({"model": 0, "checks": 0, "reviews": 0, "publish": 0, "link": 0});
    assert_eq!(
        Value::Object(measured),
        json!({
            "pinned-elsewhere": {"outcome": "profile", "calls": untouched, "record_refs": 0},
            "on-failure": {"outcome": "cadence:on_failure", "calls": untouched, "record_refs": 0},
            "on-demand": {"outcome": "cadence:on_demand", "calls": untouched, "record_refs": 0},
            "current": {
                "outcome": "ran",
                "calls": {"model": 1, "checks": 1, "reviews": 1, "publish": 1, "link": 1},
                "record_refs": 1,
            },
        })
    );
}

#[test]
fn a_known_rejection_is_not_paid_for_again() {
    let world = World::new();
    let order = |attempt| Order {
        world: &world,
        attempt,
        requirement: REQUIREMENT,
        plan: implemented(&world.model(attempt, Mode::Wrong)),
        accepted: true,
        tail: delivering(),
        declared: vec![PUBLISH, LINK],
        labelled: None,
        facts: vec![],
        budget: None,
    };
    let before = world.calls();
    let first_attempt = world.attempt("first");
    let first = go(order(&first_attempt));
    let after_first = world.calls();
    let retry_attempt = world.attempt("retry");
    let retry = go(order(&retry_attempt));
    assert_eq!(
        json!({
            "first": outcome(&first),
            "first_calls": after_first.since(before),
            "retry": outcome(&retry),
            "retry_calls": world.calls().since(after_first),
        }),
        json!({
            "first": "rejected",
            "first_calls": {"model": 1, "checks": 1, "reviews": 0, "publish": 0, "link": 0},
            "retry": "rejected",
            "retry_calls": {"model": 0, "checks": 0, "reviews": 0, "publish": 0, "link": 0},
        })
    );
}

#[test]
fn a_rejected_evaluation_retries_only_its_incomplete_rejection_tail() {
    let world = World::new();
    std::fs::write(world.tracker_down(), "down").unwrap();
    let order = |attempt| Order {
        world: &world,
        attempt,
        requirement: REQUIREMENT,
        plan: implemented(&world.model(attempt, Mode::Wrong)),
        accepted: true,
        tail: vec![("note", DeliveryClass::Convergent, LINK)],
        declared: vec![LINK],
        labelled: None,
        facts: vec![],
        budget: None,
    };
    let first_attempt = world.attempt("first");
    let first = go_noting(
        order(&first_attempt),
        AgentProfile::current,
        None,
        &[],
        true,
    );
    assert!(matches!(first, Err(RunError::Effect { .. })), "{first:?}");
    assert_eq!(world.calls().link, 1);
    std::fs::remove_file(world.tracker_down()).unwrap();
    let before = world.calls();
    let retry_attempt = world.attempt("retry");
    let retry = go_noting(
        order(&retry_attempt),
        AgentProfile::current,
        None,
        &[],
        true,
    );
    assert!(matches!(retry, Err(RunError::Rejected(..))), "{retry:?}");
    assert_eq!(
        world.calls().since(before),
        json!({"model": 0, "checks": 0, "reviews": 0, "publish": 0, "link": 1})
    );
    let before = world.calls();
    let final_attempt = world.attempt("final");
    let final_run = go_noting(
        order(&final_attempt),
        AgentProfile::current,
        None,
        &[],
        true,
    );
    assert!(
        matches!(final_run, Err(RunError::Rejected(..))),
        "{final_run:?}"
    );
    assert_eq!(
        world.calls().since(before),
        json!({"model": 0, "checks": 0, "reviews": 0, "publish": 0, "link": 0})
    );
}

#[test]
fn refuse_unsupported_execution_forms_before_dispatch() {
    let measured = exercise_refusals();
    assert_eq!(
        measured["outcomes"],
        json!({
            "agent-without-acceptance": "unsupported",
            "agent-without-acceptance-twin": "ran",
            "agent-after-branch": "agent_after_construct",
            "agent-before-branch-twin": "ran",
            "deterministic-after-branch-twin": "ran",
            "claimed-tail": "delivery",
            "native-key-tail": "delivery",
            "conditional-tail": "delivery",
            "convergent-tail-twin": "ran",
            "tail-named-acceptance": "segment",
            "tail-named-twice": "segment",
            "tail-renamed-twin": "ran",
            "leased-record": "admission",
            "unleased-record-twin": "ran",
            "unsettled-claim": "unsettled",
            "unknown-claim": "unsettled",
            "settled-claim-twin": "ran",
            "claimed-unregistered": "unregistered",
            "displaced-candidate": "displaced",
            "touched-record-twin": "ran",
            "claimed-held-lease": "lease",
            "claimed-expired-lease-twin": "ran",
            "undeclared-effect": "undeclared",
            "declared-effect-twin": "ran",
            "unobserved-fact": "blocked:facts",
            "observed-fact-twin": "ran",
            "rejected-candidate": "rejected",
            "diverged-effect": "diverged",
            "labelled-effect-twin": "ran",
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["refusals_called_the_model"],
        json!(["rejected-candidate"]),
        "{measured:#}"
    );
    assert_eq!(measured["refusals_dispatched"], json!(0), "{measured:#}");
    assert_eq!(
        measured["records_written_by_refusals"],
        json!([
            "displaced-candidate",
            "rejected-candidate",
            "diverged-effect"
        ]),
        "{measured:#}"
    );
    assert_eq!(
        measured["messages_name_no_local_path"],
        json!(true),
        "{measured:#}"
    );
}

#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Brief {
    text: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Draft {
    answer: String,
}

#[derive(Clone, Copy)]
enum Mode {
    Answer,
    Interrupt,
    Wrong,
    Numbered,
}

#[derive(Clone)]
struct Model {
    log: PathBuf,
    transcript: PathBuf,
    mode: Mode,
}

impl Model {
    fn call(&self, brief: &Brief) -> Result<Draft, StepFailure> {
        append(&self.log, &brief.text);
        match self.mode {
            Mode::Answer => Ok(Draft {
                answer: brief.text.clone(),
            }),
            Mode::Wrong => Ok(Draft {
                answer: DRAFT.to_string(),
            }),
            Mode::Numbered => Ok(Draft {
                answer: format!("{} draft {}", brief.text, lines(&self.log)),
            }),
            Mode::Interrupt => {
                std::fs::write(&self.transcript, format!("draft answer {DRAFT}\n")).unwrap();
                Err(StepFailure("the attempt was interrupted".to_string()))
            }
        }
    }
}

struct Implement(Model);

impl PureStep for Implement {
    type Input = Brief;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements("the draft answers the brief")
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: "model".into(),
            reasoning: "medium".into(),
            prompt: "implement".into(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".into(),
            feedback: "final_gate".into(),
        })
    }

    fn run(&self, input: Brief) -> Result<Draft, StepFailure> {
        self.0.call(&input)
    }
}

struct Restate;

impl PureStep for Restate {
    type Input = Brief;
    type Output = Brief;

    fn requirements(&self) -> ContractRequirements {
        requirements("the brief is restated")
    }

    fn run(&self, input: Brief) -> Result<Brief, StepFailure> {
        Ok(input)
    }
}

struct Echo;

impl PureStep for Echo {
    type Input = Brief;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements("the brief is echoed")
    }

    fn run(&self, input: Brief) -> Result<Draft, StepFailure> {
        Ok(Draft { answer: input.text })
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

fn brief() -> Brief {
    Brief {
        text: ANSWER.to_string(),
    }
}

fn implemented(model: &Model) -> Result<Plan<Value>, PlanError> {
    Ok(Plan::new(brief(), step("implement", Implement(model.clone()))?).erase())
}

struct ImplementIssue(Model);

impl PureStep for ImplementIssue {
    type Input = Brief;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![ISSUE.to_string()],
            ..requirements("the draft answers the brief and the issue")
        }
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Implement(self.0.clone()).producer()
    }

    fn run(&self, input: Brief) -> Result<Draft, StepFailure> {
        self.0.call(&input)
    }
}

#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Derived {
    answer: String,
    from: String,
}

struct Derive;

impl PureStep for Derive {
    type Input = Draft;
    type Output = Derived;

    fn requirements(&self) -> ContractRequirements {
        requirements("the answer is derived from the draft")
    }

    fn run(&self, input: Draft) -> Result<Derived, StepFailure> {
        Ok(Derived {
            answer: ANSWER.to_string(),
            from: input.answer,
        })
    }
}

struct Finish;

impl PureStep for Finish {
    type Input = Derived;
    type Output = Derived;

    fn requirements(&self) -> ContractRequirements {
        requirements("the derived answer is finished")
    }

    fn run(&self, input: Derived) -> Result<Derived, StepFailure> {
        Ok(Derived {
            answer: ANSWER.to_string(),
            from: format!("{} finished", input.from),
        })
    }
}

struct Settle;

impl PureStep for Settle {
    type Input = Draft;
    type Output = Derived;

    fn requirements(&self) -> ContractRequirements {
        requirements("the draft settles on the brief answer")
    }

    fn run(&self, _input: Draft) -> Result<Derived, StepFailure> {
        Ok(Derived {
            answer: ANSWER.to_string(),
            from: "settled".to_string(),
        })
    }
}

struct ImplementPair(Model);

impl PureStep for ImplementPair {
    type Input = Brief;
    type Output = Vec<Draft>;

    fn requirements(&self) -> ContractRequirements {
        ImplementIssue(self.0.clone()).requirements()
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Implement(self.0.clone()).producer()
    }

    fn run(&self, input: Brief) -> Result<Vec<Draft>, StepFailure> {
        let first = self.0.call(&input)?;
        Ok(vec![
            first,
            Draft {
                answer: format!("{ANSWER} fixed"),
            },
        ])
    }
}

struct Polish;

impl PureStep for Polish {
    type Input = Draft;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements("the lane polishes its draft")
    }

    fn run(&self, input: Draft) -> Result<Draft, StepFailure> {
        Ok(Draft {
            answer: format!("{} polished", input.answer),
        })
    }
}

struct Join;

impl PureStep for Join {
    type Input = Vec<Draft>;
    type Output = Derived;

    fn requirements(&self) -> ContractRequirements {
        requirements("the lanes join into one answer")
    }

    fn run(&self, input: Vec<Draft>) -> Result<Derived, StepFailure> {
        Ok(Derived {
            answer: ANSWER.to_string(),
            from: input
                .into_iter()
                .map(|draft| draft.answer)
                .collect::<Vec<_>>()
                .join(" | "),
        })
    }
}

fn chained(model: &Model) -> Result<Plan<Value>, PlanError> {
    let flow = step("implement", ImplementIssue(model.clone()))?
        .then("derive", Derive)?
        .then("finish", Finish)?;
    Ok(Plan::new(brief(), flow).erase())
}

fn cut_off(model: &Model) -> Result<Plan<Value>, PlanError> {
    let flow = step("implement", ImplementIssue(model.clone()))?
        .then("settle", Settle)?
        .then("finish", Finish)?;
    Ok(Plan::new(brief(), flow).erase())
}

fn fanned(model: &Model) -> Result<Plan<Value>, PlanError> {
    let lanes = fan_out("lanes", 2, step("polish", Polish)?)?.join("join", Join)?;
    let flow = step("implement", ImplementPair(model.clone()))?.sequence(lanes)?;
    Ok(Plan::new(brief(), flow).erase())
}

fn implemented_then_derived(model: &Model) -> Result<Plan<Value>, PlanError> {
    let flow = step("implement", ImplementIssue(model.clone()))?.then("derive", Derive)?;
    Ok(Plan::new(brief(), flow).erase())
}

fn implemented_against_the_issue(model: &Model) -> Result<Plan<Value>, PlanError> {
    Ok(Plan::new(brief(), step("implement", ImplementIssue(model.clone()))?).erase())
}

fn read_after_branch() -> Result<Plan<Value>, PlanError> {
    let chosen = branch(
        "choose",
        |_: &Brief| true,
        step("kept", Restate)?,
        step("dropped", Restate)?,
    )?;
    Ok(Plan::new(brief(), chosen.then("read", Read)?).erase())
}

fn issue_at(revision: &str, content: &str) -> FactBinding {
    FactBinding::observe(ISSUE, revision, content.as_bytes()).unwrap()
}

struct Read;

impl PureStep for Read {
    type Input = Brief;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![ISSUE.to_string()],
            ..requirements("the brief is read against the issue")
        }
    }

    fn run(&self, input: Brief) -> Result<Draft, StepFailure> {
        Ok(Draft { answer: input.text })
    }
}

fn read_issue() -> Result<Plan<Value>, PlanError> {
    Ok(Plan::new(brief(), step("read", Read)?).erase())
}

fn issue() -> FactBinding {
    FactBinding::observe(ISSUE, "r1", b"the issue asks for 42").unwrap()
}

struct Flaky(PathBuf);

impl PureStep for Flaky {
    type Input = Draft;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements("the draft is checked after the agent step")
    }

    fn run(&self, input: Draft) -> Result<Draft, StepFailure> {
        match self.0.exists() {
            true => Err(StepFailure("the later step failed".to_string())),
            false => Ok(input),
        }
    }
}

fn implemented_then_flaky(model: &Model, switch: &Path) -> Result<Plan<Value>, PlanError> {
    let flow =
        step("implement", Implement(model.clone()))?.then("check", Flaky(switch.to_path_buf()))?;
    Ok(Plan::new(brief(), flow).erase())
}

fn echoed() -> Result<Plan<Value>, PlanError> {
    Ok(Plan::new(brief(), step("echo", Echo)?).erase())
}

fn agent_after_branch(model: &Model) -> Result<Plan<Value>, PlanError> {
    let chosen = branch(
        "choose",
        |_: &Brief| true,
        step("kept", Restate)?,
        step("dropped", Restate)?,
    )?;
    let flow = chosen.then("implement", Implement(model.clone()))?;
    Ok(Plan::new(brief(), flow).erase())
}

fn deterministic_after_branch() -> Result<Plan<Value>, PlanError> {
    let chosen = branch(
        "choose",
        |_: &Brief| true,
        step("kept", Restate)?,
        step("dropped", Restate)?,
    )?;
    Ok(Plan::new(brief(), chosen.then("echo", Echo)?).erase())
}

fn agent_before_branch(model: &Model) -> Result<Plan<Value>, PlanError> {
    let flow = step("implement", Implement(model.clone()))?.sequence(branch(
        "choose",
        |_: &Draft| true,
        step("kept", Keep)?,
        step("dropped", Keep)?,
    )?)?;
    Ok(Plan::new(brief(), flow).erase())
}

struct Keep;

impl PureStep for Keep {
    type Input = Draft;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements("the draft is kept")
    }

    fn run(&self, input: Draft) -> Result<Draft, StepFailure> {
        Ok(input)
    }
}

fn descriptor(effects: &[&'static str]) -> CapabilityDescriptor {
    CapabilityDescriptor {
        id: CapabilityId(CAPABILITY),
        revision: 1,
        input_schema: json!({}),
        output_schema: json!({}),
        requirements: ContractRequirements {
            facts: vec![],
            authority: effects
                .iter()
                .map(|effect| EffectAuthority {
                    effect: EffectName::shipped(effect),
                    minimum: HumanDecisionRequirement::Automatic,
                })
                .collect(),
            resources: vec![],
            acceptance: "the brief is answered and the tracker links the published answer"
                .to_string(),
        },
        compose: |_, _| Err(PlanError::WiringMismatch(CAPABILITY.to_string())),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the tracker did not answer")]
struct TrackerDown;

impl AdapterError for TrackerDown {
    fn outcome(&self, _phase: EffectPhase) -> EffectOutcome {
        EffectOutcome::NotCommitted
    }
}

struct Seen(String);

impl ObservedState for Seen {
    type Value = String;

    fn describe(&self) -> String {
        format!("the destination holds {}", self.0)
    }

    fn reference(&self) -> Option<String> {
        Some(self.0.clone())
    }

    fn into_value(self) -> String {
        self.0
    }
}

struct Destination {
    kind: &'static str,
    state: PathBuf,
    log: PathBuf,
    down: Option<PathBuf>,
    payload: String,
    pacer: Option<Arc<Within>>,
}

#[async_trait]
impl IntegrationOperation for Destination {
    type State = Seen;
    type Error = TrackerDown;

    fn kind(&self) -> EffectName {
        EffectName::shipped(self.kind)
    }

    fn target(&self) -> String {
        format!("fixture:{}", self.kind)
    }

    fn minimum(&self) -> HumanDecisionRequirement {
        HumanDecisionRequirement::Automatic
    }

    fn payload(&self) -> String {
        self.payload.clone()
    }

    async fn inspect(&self, _ctx: &EffectContext) -> Result<Option<Seen>, TrackerDown> {
        Ok(std::fs::read_to_string(&self.state)
            .ok()
            .filter(|held| *held == self.payload)
            .map(Seen))
    }

    async fn apply(
        &self,
        _ctx: &EffectContext,
        _authorized: &AuthorizedEffect<Self>,
    ) -> Result<(), TrackerDown> {
        if let Some(pacer) = &self.pacer {
            if pacer.outlast_async(None).await.is_err() {
                return Err(TrackerDown);
            }
        }
        append(&self.log, &self.payload);
        if self.down.as_ref().is_some_and(|down| down.exists()) {
            return Err(TrackerDown);
        }
        std::fs::write(&self.state, &self.payload).unwrap();
        Ok(())
    }
}

struct Silent;

impl EffectTrace for Silent {
    fn step(&self, _kind: &EffectName, _step: ExecutionStep) {}
}

struct Allowed;

impl DeploymentPolicy for Allowed {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        DeploymentRule::Allow
    }
}

struct Reviewer {
    log: PathBuf,
    gateway: Option<Gateway>,
    pace: Pace,
    clock: Option<Arc<StepClock>>,
    remote: PathBuf,
    requirement: String,
    other: Option<Attempt>,
}

impl Reviewer {
    fn advance(&self, by_ms: u64) {
        if let Some(clock) = &self.clock {
            clock.advance(by_ms);
        }
    }

    async fn renewed(&self, account: &RequestAccount) -> bool {
        let Some(clock) = &self.clock else {
            return false;
        };
        let started = std::time::Instant::now();
        while started.elapsed() < RENEWAL_PATIENCE {
            if renewed_for(&self.remote, Some(account), clock.now_ms()) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    fn other(&self) -> &Attempt {
        self.other
            .as_ref()
            .expect("this pace names a second writer")
    }

    fn admit_successor(&self) {
        let clock = self
            .clock
            .clone()
            .expect("a successor reads the run's clock");
        let attempt = self.other();
        let generation = generation(&self.requirement);
        std::thread::scope(|threads| {
            threads
                .spawn(|| {
                    let cancel = CancellationToken::new();
                    let authority = block(RecordAuthority::open(
                        &attempt.clone,
                        path(&self.remote),
                        NAMESPACE,
                        work_key(),
                        record_git(),
                        &cancel,
                    ))
                    .unwrap();
                    let scope = RecordScope {
                        capability: CapabilityId(CAPABILITY),
                        project: "fiddle",
                        invocation_ref: INVOCATION,
                        deployment: &Allowed,
                        cancel: &cancel,
                    };
                    let head = block(authority.read(&cancel)).unwrap();
                    let admitted = block(acquire(
                        &authority,
                        &scope,
                        clock.as_ref(),
                        head.as_ref(),
                        generation,
                        "successor",
                        TERM_MS,
                    ));
                    assert!(
                        matches!(admitted, Ok(Proceeded::Ran(_))),
                        "the successor is admitted after the run's lease lapsed: {admitted:?}"
                    );
                })
                .join()
                .unwrap()
        });
    }

    fn touch(&self) {
        let attempt = self.other();
        std::thread::scope(|threads| {
            threads
                .spawn(|| interfere(&self.remote, attempt, false))
                .join()
                .unwrap()
        });
    }
}

#[async_trait]
impl SemanticReviewer for Reviewer {
    fn debits_account(&self) -> bool {
        self.gateway.is_some()
    }

    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        append(&self.log, request.binding.candidate.object.as_str());
        if let Some(gateway) = &self.gateway {
            let account = request.account.ok_or_else(|| {
                ReviewUnavailable("the budgeted review received no account".to_string())
            })?;
            match self.pace {
                Pace::Outlast => {
                    self.advance(SHORT_TERM_MS * 3 / 5);
                    if !self.renewed(account).await {
                        return Err(ReviewUnavailable(
                            "the run did not renew its lease while the review ran".to_string(),
                        ));
                    }
                    self.advance(SHORT_TERM_MS * 3 / 5);
                }
                Pace::Contend => {
                    self.touch();
                    self.advance(SHORT_TERM_MS * 3 / 5);
                    self.renewed(account).await;
                    append(&self.log, "the review outlived the renewal conflict");
                }
                _ => {}
            }
            let asked = MockCompletionModel::new([])
                .completion_request(format!("{REVIEW} {}", request.binding.candidate.object))
                .max_tokens(64)
                .build();
            account
                .model(gateway.clone())
                .completion(asked)
                .await
                .map_err(|error| ReviewUnavailable(error.to_string()))?;
            match self.pace {
                Pace::LapseAfterReview => self.advance(2 * TERM_MS),
                Pace::LapseAndLinger => {
                    self.advance(2 * SHORT_TERM_MS);
                    tokio::time::sleep(LINGER).await;
                }
                Pace::AbandonInRenewal => {
                    std::fs::write(gate_of(&self.remote), "gate").unwrap();
                    self.advance(SHORT_TERM_MS * 3 / 5);
                    tokio::time::sleep(RENEWAL_PATIENCE).await;
                    return Err(ReviewUnavailable(
                        "no renewal started while the review waited".to_string(),
                    ));
                }
                Pace::Supersede => {
                    self.advance(2 * TERM_MS);
                    self.admit_successor();
                    self.advance(2 * TERM_MS);
                }
                _ => {}
            }
        }
        Ok(Judgment {
            conclusion: Conclusion::Satisfied,
            rationale: "the draft names the answer".to_string(),
            uncertainty: "low".to_string(),
            dispositions: vec![],
        })
    }
}

struct World {
    dir: tempfile::TempDir,
    remote: PathBuf,
    base: String,
    logs: PathBuf,
    destination: PathBuf,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Calls {
    model: usize,
    checks: usize,
    reviews: usize,
    publish: usize,
    link: usize,
}

impl Calls {
    fn since(self, earlier: Calls) -> Value {
        json!({
            "model": self.model - earlier.model,
            "checks": self.checks - earlier.checks,
            "reviews": self.reviews - earlier.reviews,
            "publish": self.publish - earlier.publish,
            "link": self.link - earlier.link,
        })
    }
}

struct Attempt {
    clone: PathBuf,
    scratch: PathBuf,
    reports: PathBuf,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&remote)],
        );
        let logs = dir.path().join("logs");
        let destination = dir.path().join("destination");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let seed = dir.path().join("seed");
        git(dir.path(), &["clone", "-q", path(&remote), path(&seed)]);
        let script = format!(
            "#!/bin/sh\necho checked >> '{}'\ngrep -q '\"answer\":\"{ANSWER}\"' output.json\n",
            logs.join("checks.log").display()
        );
        std::fs::create_dir_all(seed.join(ORACLE_ROOT)).unwrap();
        std::fs::write(seed.join(CHECK), script).unwrap();
        git(&seed, &["add", CHECK]);
        git(&seed, &["commit", "-q", "-m", "acceptance"]);
        git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        let base = git(&seed, &["rev-parse", "HEAD"]);
        std::fs::remove_dir_all(&seed).unwrap();
        World {
            dir,
            remote,
            base,
            logs,
            destination,
        }
    }

    fn attempt(&self, name: &str) -> Attempt {
        let clone = self.dir.path().join(format!("{name}-clone"));
        git(
            self.dir.path(),
            &["clone", "-q", path(&self.remote), path(&clone)],
        );
        let scratch = self.dir.path().join(format!("{name}-scratch"));
        let reports = self.dir.path().join(format!("{name}-reports"));
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::create_dir_all(&reports).unwrap();
        Attempt {
            clone,
            scratch,
            reports,
        }
    }

    fn calls(&self) -> Calls {
        Calls {
            model: lines(&self.logs.join("model.log")),
            checks: lines(&self.logs.join("checks.log")),
            reviews: lines(&self.logs.join("reviews.log")),
            publish: lines(&self.destination.join("publish.log")),
            link: lines(&self.destination.join("link.log")),
        }
    }

    fn model(&self, attempt: &Attempt, mode: Mode) -> Model {
        Model {
            log: self.logs.join("model.log"),
            transcript: attempt.reports.join("transcript.log"),
            mode,
        }
    }

    fn gate(&self) -> PathBuf {
        self.dir.path().join("gate")
    }

    fn write_gate(&self, lines: &[&str]) {
        let mut script = "#!/bin/sh\n".to_string();
        for line in lines {
            script.push_str(line);
            script.push('\n');
        }
        script.push_str(&format!("exec sh {CHECK}\n"));
        std::fs::write(self.gate(), script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(self.gate(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn record_history(&self) -> Vec<Value> {
        let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work_key().as_str());
        git(&self.remote, &["rev-list", "--first-parent", &record_ref])
            .lines()
            .map(|revision| {
                let text = git(&self.remote, &["show", &format!("{revision}:record.json")]);
                serde_json::from_str(&text).unwrap()
            })
            .collect()
    }

    fn tracker_down(&self) -> PathBuf {
        self.destination.join("tracker-down")
    }

    fn record_refs(&self) -> usize {
        git(&self.remote, &["for-each-ref", "--format=%(refname)"])
            .lines()
            .filter(|line| line.starts_with(&format!("refs/fiddle/records/{NAMESPACE}/")))
            .count()
    }
}

impl<'a> Order<'a> {
    fn with_attempt(self, attempt: &'a Attempt) -> Order<'a> {
        Order { attempt, ..self }
    }
}

struct Order<'a> {
    world: &'a World,
    attempt: &'a Attempt,
    requirement: &'a str,
    plan: Result<Plan<Value>, PlanError>,
    accepted: bool,
    tail: Vec<(&'static str, DeliveryClass, &'static str)>,
    declared: Vec<&'static str>,
    labelled: Option<&'static str>,
    facts: Vec<FactBinding>,
    budget: Option<Budgeted>,
}

fn go(order: Order<'_>) -> Result<Ran, RunError> {
    go_as(order, AgentProfile::current)
}

type Chosen = fn(DefinitionDigest) -> AgentProfile;

fn go_as(order: Order<'_>, chosen: Chosen) -> Result<Ran, RunError> {
    go_with(order, chosen, None)
}

fn go_with(
    order: Order<'_>,
    chosen: Chosen,
    developer: Option<&dyn Drafter>,
) -> Result<Ran, RunError> {
    go_observing(order, chosen, developer, &[])
}

fn go_observing(
    order: Order<'_>,
    chosen: Chosen,
    developer: Option<&dyn Drafter>,
    contents: &[Observed],
) -> Result<Ran, RunError> {
    go_noting(order, chosen, developer, contents, false)
}

fn go_noting(
    order: Order<'_>,
    chosen: Chosen,
    developer: Option<&dyn Drafter>,
    contents: &[Observed],
    on_rejection: bool,
) -> Result<Ran, RunError> {
    registered();
    let Order {
        world,
        attempt,
        requirement,
        plan,
        accepted,
        tail,
        declared,
        labelled,
        facts,
        budget,
    } = order;
    let work = work_key();
    let request = RequestKey::derive(&work, requirement, &[], &[]).unwrap();
    let cancel = CancellationToken::new();
    let abandoning = budget
        .as_ref()
        .filter(|budgeted| budgeted.pace == Pace::AbandonInRenewal)
        .map(|_| slow_git(world));
    let failing = budget
        .as_ref()
        .filter(|budgeted| budgeted.pace == Pace::RefreshFails)
        .map(|_| wrapped_git(world, "exit 1"));
    let authority = block(RecordAuthority::open(
        &attempt.clone,
        path(&world.remote),
        NAMESPACE,
        work,
        abandoning
            .as_ref()
            .or(failing.as_ref())
            .map_or_else(record_git, |wrapped| {
                GitCli::new(wrapped.program.clone(), String::new(), "", PATIENT)
            }),
        &cancel,
    ))
    .unwrap();
    let scope = RecordScope {
        capability: CapabilityId(CAPABILITY),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: &Allowed,
        cancel: &cancel,
    };
    let oracle = Oracle {
        base: ObjectId::parse(&world.base).unwrap(),
        root: WorkspacePath::parse(ORACLE_ROOT).unwrap(),
    };
    let gate = world.gate();
    let (program, args) = match gate.exists() {
        true => (gate.display().to_string(), vec![]),
        false => ("sh".to_string(), vec![CHECK.to_string()]),
    };
    let validator = Validator {
        checks: vec![Check {
            program,
            args,
            success: Success::ExitZero,
        }],
        review: SemanticReview::Required {
            clauses: vec!["the draft answers the brief".to_string()],
        },
    };
    let chosen = chosen(validator.digest().unwrap());
    let profile = Profiles::register(
        &Approval {
            tools: vec![],
            sensors: vec![],
            acceptance: chosen.acceptance,
            repairs: chosen.repairs,
        },
        chosen.clone(),
        vec![],
    )
    .unwrap()
    .select(&chosen.id)
    .unwrap();
    let host = TrustedHost::new(&attempt.scratch, PATIENT, cancel.clone());
    let pace = budget
        .as_ref()
        .map_or(Pace::Steady, |budgeted| budgeted.pace);
    let pace_after_touch = budget
        .as_ref()
        .filter(|budgeted| budgeted.pace == Pace::TouchBeforeClaim)
        .map(|budgeted| (budgeted.clock.clone(), budgeted.term_ms * 3 / 5));
    let reviewer = Reviewer {
        log: world.logs.join("reviews.log"),
        gateway: budget.as_ref().map(|budgeted| budgeted.gateway.clone()),
        pace,
        clock: budget.as_ref().map(|budgeted| budgeted.clock.clone()),
        remote: world.remote.clone(),
        requirement: requirement.to_string(),
        other: matches!(pace, Pace::Supersede | Pace::Contend).then(|| world.attempt("other")),
    };
    let context = EffectContext {
        gh: None,
        git: None,
        jira: None,
        work: attempt.scratch.clone(),
        cancel: cancel.clone(),
    };
    let effect_pacer: Option<Arc<Within>> = budget.as_ref().and_then(|budgeted| {
        let midstep = match budgeted.pace {
            Pace::OutlastEffect => Midstep::Outlast,
            Pace::ContendEffect => Midstep::Contend,
            _ => return None,
        };
        Some(Arc::new(Within {
            midstep,
            clock: budgeted.clock.clone(),
            remote: world.remote.clone(),
            other: world.attempt("effect-other"),
        }))
    });
    let build_lapse: Option<Arc<StepClock>> = budget
        .as_ref()
        .filter(|budgeted| budgeted.pace == Pace::LapseInBuild)
        .map(|budgeted| budgeted.clock.clone());
    let builders: Vec<Box<BuildEffect>> = tail
        .iter()
        .map(|(_, _, kind)| destination(world, kind, effect_pacer.clone(), build_lapse.clone()))
        .collect();
    let claim_pacer: Option<Arc<ClaimPace>> = budget.as_ref().and_then(|budgeted| {
        let (hung, proposal_ms, window_ms, after_dispatch) = match budgeted.pace {
            Pace::SlowClaim => (false, 0, None, AfterDispatch::Nothing),
            Pace::HungClaim => (true, 0, None, AfterDispatch::Nothing),
            Pace::SlowProposal => (
                false,
                budgeted.term_ms * 3 / 5,
                None,
                AfterDispatch::Nothing,
            ),
            Pace::LateDispatch => (false, 0, Some(DISPATCH_WINDOW_MS), AfterDispatch::Nothing),
            Pace::RefreshConflicts => (
                false,
                0,
                Some(DISPATCH_WINDOW_MS),
                AfterDispatch::RivalWrite,
            ),
            Pace::RefreshFails => (false, 0, Some(DISPATCH_WINDOW_MS), AfterDispatch::GatePush),
            _ => return None,
        };
        Some(Arc::new(ClaimPace {
            within: Within {
                midstep: Midstep::Outlast,
                clock: budgeted.clock.clone(),
                remote: world.remote.clone(),
                other: world.attempt("claim-other"),
            },
            release: hung.then(|| release_of(world)),
            proposal_ms,
            window_ms,
            after_dispatch,
        }))
    });
    let claimants: Vec<Box<BuildClaimed>> = tail
        .iter()
        .map(|(_, _, kind)| match (&claim_pacer, *kind) {
            (Some(pacer), CLAIMED) => paced_claim(pacer.clone()),
            _ => {
                let late = pace_after_touch.clone();
                interfering(world, kind, late)
            }
        })
        .collect();
    let steps: Vec<TailStep<'_>> = tail
        .iter()
        .zip(builders.iter().zip(&claimants))
        .map(|((segment, delivery, kind), (build, claimant))| TailStep {
            segment,
            kind: EffectName::shipped(labelled.unwrap_or(kind)),
            delivery: *delivery,
            effect: match *kind {
                CLAIMED | UNREGISTERED | DISPLACING | TOUCHING => {
                    TailEffect::Claimed(claimant.as_ref())
                }
                _ => TailEffect::Applied(build.as_ref()),
            },
        })
        .collect();
    let input = serde_json::to_value(brief()).unwrap();
    let descriptor = descriptor(&declared);
    let (tail_clock, tail_term_ms): (Arc<dyn Clock + Send + Sync>, u64) = match &budget {
        Some(budgeted) => (budgeted.clock.clone(), budgeted.term_ms),
        None => (Arc::new(Unread), 60_000),
    };
    let ran = runner::run_reading(
        &authority,
        &scope,
        &attempt.clone,
        Work {
            descriptor: &descriptor,
            plan: plan.unwrap(),
            input: &input,
            request,
            facts: &facts,
            acceptance: accepted.then_some(Acceptance {
                subject: None,
                oracle: &oracle,
                validator: &validator,
                worker: &host,
                reviewer: &reviewer,
                profile: &profile,
                developer,
            }),
            tail: Some(Tail {
                no_change: &[],
                needs_input: &[],
                context: &context,
                trace: &Silent,
                steps: if on_rejection { &[] } else { &steps },
                rejected: if on_rejection { &steps } else { &[] },
                admission: Admission {
                    clock: tail_clock,
                    owner: "resume",
                    term_ms: tail_term_ms,
                },
                gate: None,
            }),
            budget: budget.map(|budgeted| Budget {
                owner: "resume",
                term_ms: budgeted.term_ms,
                clock: budgeted.clock.clone(),
                limits: BudgetLimits {
                    max_calls: budgeted.max_calls,
                    ..run_limits()
                },
                verification: run_verification(),
                allowance: Reservation {
                    calls: budgeted.calls,
                    processed_tokens: 1_000_000,
                    cost: None,
                },
                review: Reservation {
                    calls: budgeted.review,
                    processed_tokens: 1_000,
                    cost: None,
                },
                metering: Metering::Tokens(contract()),
                calls: None,
            }),
            context: None,
            resources: Pools::default(),
        },
        contents,
    );
    match abandoning {
        None => block(ran),
        Some(slow) => block(async {
            tokio::select! {
                ran = ran => ran,
                _ = appeared(&slow.started) => Err(RunError::Renewal(ABANDONED.to_string())),
            }
        }),
    }
}

struct SlowGit {
    program: PathBuf,
    started: PathBuf,
}

fn slow_git(world: &World) -> SlowGit {
    wrapped_git(world, &format!("sleep {}", PUSH_PAUSE.as_secs()))
}

fn wrapped_git(world: &World, action: &str) -> SlowGit {
    let program = world.dir.path().join("wrapped-git");
    let gate = gate_of(&world.remote);
    let started = world.dir.path().join("push-started");
    let git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = push ] && [ -f '{gate}' ]; then\n    rm -f '{gate}'\n    touch '{started}'\n    {action}\n    break\n  fi\ndone\nexec '{git}' \"$@\"\n",
            gate = gate.display(),
            started = started.display(),
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    SlowGit { program, started }
}

fn gate_of(remote: &Path) -> PathBuf {
    remote.with_file_name("push-gate")
}

async fn appeared(path: &Path) {
    while !path.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct Accepting;

#[async_trait::async_trait]
impl ClaimedDestination for Accepting {
    fn barrier(&self) -> Barrier {
        Barrier::Unbarred
    }

    fn resource(&self) -> String {
        "fixture:accepting".to_string()
    }

    fn payload(&self) -> String {
        "the accepted payload".to_string()
    }

    async fn dispatch(&self, _grant: &Grant<ByClaim>) -> Delivery {
        Delivery::Delivered {
            receipt: "accepted".to_string(),
        }
    }

    async fn inspect(&self, _grant: &GrantView<'_>) -> Inspection {
        Inspection::Unresolved {
            reason: "the fixture keeps no log".to_string(),
        }
    }
}

fn accepting(_delivered: &Delivered<'_>) -> Result<Box<dyn ClaimedDestination>, EffectError> {
    Ok(Box::new(Accepting))
}

fn interfering(
    world: &World,
    kind: &'static str,
    late: Option<(Arc<StepClock>, u64)>,
) -> Box<BuildClaimed> {
    let displace = match kind {
        DISPLACING => true,
        TOUCHING => false,
        _ => return Box::new(accepting),
    };
    let remote = world.remote.clone();
    let interferer = world.attempt("interferer");
    Box::new(move |delivered: &Delivered<'_>| {
        std::thread::scope(|threads| {
            threads
                .spawn(|| interfere(&remote, &interferer, displace))
                .join()
                .unwrap()
        });
        if let Some((clock, by_ms)) = &late {
            clock.advance(*by_ms);
        }
        accepting(delivered)
    })
}

fn interfere(remote: &Path, attempt: &Attempt, displace: bool) {
    let cancel = CancellationToken::new();
    let authority = block(RecordAuthority::open(
        &attempt.clone,
        path(remote),
        NAMESPACE,
        work_key(),
        record_git(),
        &cancel,
    ))
    .unwrap();
    let scope = RecordScope {
        capability: CapabilityId(CAPABILITY),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: &Allowed,
        cancel: &cancel,
    };
    let head = block(authority.read(&cancel)).unwrap().unwrap();
    let mut record = head.record().clone();
    match displace {
        true => record.outputs.clear(),
        false => {
            let request = RequestKey(Digest([5; 32]));
            record.generations.push(GenerationEntry {
                id: GenerationId::of(&request),
                request,
            });
        }
    }
    let stored = block(authority.update(&scope, Some(head.revision()), &record)).unwrap();
    assert!(matches!(stored, CompareResult::Stored(_)));
}

struct ClaimPace {
    within: Within,
    release: Option<PathBuf>,
    proposal_ms: u64,
    window_ms: Option<u64>,
    after_dispatch: AfterDispatch,
}

#[derive(Clone, Copy, PartialEq)]
enum AfterDispatch {
    Nothing,
    RivalWrite,
    GatePush,
}

struct PacedClaim(Arc<ClaimPace>);

#[async_trait::async_trait]
impl ClaimedDestination for PacedClaim {
    fn barrier(&self) -> Barrier {
        match self.0.window_ms {
            Some(window_ms) => Barrier::Deadline { window_ms },
            None => Barrier::Unbarred,
        }
    }

    fn resource(&self) -> String {
        self.0.within.clock.advance(self.0.proposal_ms);
        "fixture:accepting".to_string()
    }

    fn payload(&self) -> String {
        "the accepted payload".to_string()
    }

    async fn dispatch(&self, _grant: &Grant<ByClaim>) -> Delivery {
        if self.0.window_ms.is_some() {
            self.0.within.clock.advance(SHORT_TERM_MS * 3 / 5);
            match self.0.after_dispatch {
                AfterDispatch::Nothing => {}
                AfterDispatch::RivalWrite => self.0.within.touch(),
                AfterDispatch::GatePush => {
                    std::fs::write(gate_of(&self.0.within.remote), "gate").unwrap()
                }
            }
            return Delivery::Delivered {
                receipt: "accepted".to_string(),
            };
        }
        if self.0.proposal_ms > 0 {
            return Delivery::Delivered {
                receipt: "accepted".to_string(),
            };
        }
        if let Some(release) = &self.0.release {
            std::fs::write(release.with_extension("dispatching"), "dispatching").unwrap();
            appeared(release).await;
            return Delivery::Unknown {
                reason: "the hung dispatch was released without an answer".to_string(),
            };
        }
        match self.0.within.outlast_async(None).await {
            Ok(()) => Delivery::Delivered {
                receipt: "accepted".to_string(),
            },
            Err(reason) => Delivery::Unknown { reason },
        }
    }

    async fn inspect(&self, _grant: &GrantView<'_>) -> Inspection {
        Inspection::Unresolved {
            reason: "the fixture keeps no log".to_string(),
        }
    }
}

fn paced_claim(pacer: Arc<ClaimPace>) -> Box<BuildClaimed> {
    Box::new(move |_delivered: &Delivered<'_>| {
        Ok(Box::new(PacedClaim(pacer.clone())) as Box<dyn ClaimedDestination>)
    })
}

struct Released(PathBuf);

impl Drop for Released {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "release");
    }
}

fn release_of(world: &World) -> PathBuf {
    world.dir.path().join("release-dispatch")
}

struct Unread;

impl Clock for Unread {
    fn now_ms(&self) -> u64 {
        0
    }
}

fn destination(
    world: &World,
    kind: &'static str,
    pacer: Option<Arc<Within>>,
    lapse: Option<Arc<StepClock>>,
) -> Box<BuildEffect> {
    let (state, log, down) = match kind {
        PUBLISH => ("published", "publish.log", None),
        LINK => ("linked", "link.log", Some(world.tracker_down())),
        _ => ("undeclared", "undeclared.log", None),
    };
    let state = world.destination.join(state);
    let log = world.destination.join(log);
    Box::new(
        move |delivered: &Delivered<'_>| -> Result<Box<dyn DynEffect>, EffectError> {
            if let Some(clock) = &lapse {
                clock.advance(2 * SHORT_TERM_MS);
            }
            Ok(Box::new(Destination {
                kind,
                state: state.clone(),
                log: log.clone(),
                down: down.clone(),
                payload: delivered.candidate.object.as_str().to_string(),
                pacer: pacer.clone(),
            }))
        },
    )
}

fn delivering() -> Vec<(&'static str, DeliveryClass, &'static str)> {
    vec![
        ("publish", DeliveryClass::Convergent, PUBLISH),
        ("tracker-link", DeliveryClass::Convergent, LINK),
    ]
}

fn exercise(input: Value) -> Value {
    assert_eq!(input["first_tail_failure"], json!("tracker-link"));
    assert_eq!(input["restart"], json!(true));
    assert_eq!(input["control_changes_requirement"], json!(true));

    let world = World::new();
    std::fs::write(world.tracker_down(), "down\n").unwrap();
    let before = world.calls();
    let first_attempt = world.attempt("first");
    let first = go(Order {
        world: &world,
        attempt: &first_attempt,
        requirement: REQUIREMENT,
        plan: implemented(&world.model(&first_attempt, Mode::Answer)),
        accepted: true,
        tail: delivering(),
        declared: vec![PUBLISH, LINK],
        labelled: None,
        facts: vec![],
        budget: None,
    });
    let after_first = world.calls();
    let first_outcome = outcome(&first);
    let first_retained = retained_candidate(&world, &first_attempt.clone, REQUIREMENT);
    for local in [
        &first_attempt.clone,
        &first_attempt.scratch,
        &first_attempt.reports,
    ] {
        std::fs::remove_dir_all(local).unwrap();
    }
    let local_state_removed = [
        &first_attempt.clone,
        &first_attempt.scratch,
        &first_attempt.reports,
    ]
    .iter()
    .all(|local| !local.exists());
    drop(first);

    std::fs::remove_file(world.tracker_down()).unwrap();
    let retry_attempt = world.attempt("retry");
    let retry = go(Order {
        world: &world,
        attempt: &retry_attempt,
        requirement: REQUIREMENT,
        plan: implemented(&world.model(&retry_attempt, Mode::Answer)),
        accepted: true,
        tail: delivering(),
        declared: vec![PUBLISH, LINK],
        labelled: None,
        facts: vec![],
        budget: None,
    });
    let after_retry = world.calls();
    let published = std::fs::read_to_string(world.destination.join("published")).ok();
    let linked = std::fs::read_to_string(world.destination.join("linked")).ok();
    let retry_view = match &retry {
        Ok(ran) => {
            let candidate = ran
                .outputs
                .iter()
                .flat_map(|output| &output.artifacts)
                .find(|artifact| artifact.kind == ArtifactKind::Candidate)
                .map(|artifact| artifact.object.as_str().to_string());
            json!({
                "executed": names(&ran.executed),
                "reused": names(&ran.reused),
                "evaluation": ran.evaluation.as_ref().map(stage_view),
                "effects": ran.effects.iter().map(stage_view).collect::<Vec<_>>(),
                "same_generation": ran.generation == generation(REQUIREMENT),
                "candidate_is_the_published_one": candidate.is_some() && candidate == published,
                "candidate_is_the_first_retained_one": candidate.is_some() && candidate == first_retained,
                "local_state_removed": local_state_removed,
            })
        }
        Err(error) => json!({"error": error.to_string()}),
    };
    let retry_tail_completed = retry.is_ok()
        && linked.is_some()
        && linked == published
        && after_retry.link - after_first.link == 1;

    let changed_attempt = world.attempt("changed");
    let changed = go(Order {
        world: &world,
        attempt: &changed_attempt,
        requirement: CHANGED_REQUIREMENT,
        plan: implemented(&world.model(&changed_attempt, Mode::Answer)),
        accepted: true,
        tail: delivering(),
        declared: vec![PUBLISH, LINK],
        labelled: None,
        facts: vec![],
        budget: None,
    });
    let after_changed = world.calls();
    let changed_view = match &changed {
        Ok(ran) => json!({
            "executed": names(&ran.executed),
            "reused": names(&ran.reused),
            "evaluation": ran.evaluation.as_ref().map(stage_view),
            "generations_differ": ran.generation != generation(REQUIREMENT),
            "earlier_generation_kept": retained_candidate(&world, &changed_attempt.clone, REQUIREMENT).is_some()
                && retained_candidate(&world, &changed_attempt.clone, REQUIREMENT) == first_retained,
        }),
        Err(error) => json!({"error": error.to_string()}),
    };
    let changed_requirement_new_generation = changed
        .as_ref()
        .is_ok_and(|ran| ran.generation == generation(CHANGED_REQUIREMENT))
        && generation(CHANGED_REQUIREMENT) != generation(REQUIREMENT)
        && after_changed.model - after_retry.model == 1;

    let partial = World::new();
    let partial_before = partial.calls();
    let interrupted_attempt = partial.attempt("interrupted");
    let interrupted = go(Order {
        world: &partial,
        attempt: &interrupted_attempt,
        requirement: REQUIREMENT,
        plan: implemented(&partial.model(&interrupted_attempt, Mode::Interrupt)),
        accepted: true,
        tail: delivering(),
        declared: vec![PUBLISH, LINK],
        labelled: None,
        facts: vec![],
        budget: None,
    });
    let after_interrupt = partial.calls();
    let record_refs = partial.record_refs();
    let transcript = interrupted_attempt.reports.join("transcript.log");
    let transcript_left = transcript.exists();
    std::fs::remove_dir_all(&interrupted_attempt.clone).unwrap();
    let restarted_attempt = partial.attempt("restarted");
    let restarted = go(Order {
        world: &partial,
        attempt: &restarted_attempt,
        requirement: REQUIREMENT,
        plan: implemented(&partial.model(&restarted_attempt, Mode::Answer)),
        accepted: true,
        tail: delivering(),
        declared: vec![PUBLISH, LINK],
        labelled: None,
        facts: vec![],
        budget: None,
    });
    let after_restart = partial.calls();
    let restart_answer = retained_answer(&partial, &restarted_attempt.clone, REQUIREMENT);
    let partial_transcript_reused = restart_answer.as_deref() != Some(ANSWER)
        || after_restart.model - after_interrupt.model != 1
        || !transcript_left;

    json!({
        "retry_producer_calls": after_retry.model - after_first.model,
        "retry_evaluator_calls": (after_retry.checks - after_first.checks) + (after_retry.reviews - after_first.reviews),
        "retry_tail_completed": retry_tail_completed,
        "changed_requirement_new_generation": changed_requirement_new_generation,
        "partial_transcript_reused": partial_transcript_reused,
        "first_outcome": first_outcome,
        "calls": {
            "first": after_first.since(before),
            "retry": after_retry.since(after_first),
            "changed": after_changed.since(after_retry),
            "interrupted": after_interrupt.since(partial_before),
            "restarted": after_restart.since(after_interrupt),
        },
        "retry": retry_view,
        "changed": changed_view,
        "interrupted": {
            "outcome": outcome(&interrupted),
            "record_refs": record_refs,
            "transcript_left": transcript_left,
            "restart_executed": restarted.as_ref().map(|ran| names(&ran.executed)).unwrap_or_default(),
            "restart_answer": restart_answer,
        },
    })
}

fn exercise_refusals() -> Value {
    let mut outcomes = serde_json::Map::new();
    let mut messages = Vec::new();
    let mut refusals_called_the_model: Vec<String> = Vec::new();
    let mut refusals_dispatched = 0;
    let mut records_written_by_refusals: Vec<String> = Vec::new();
    let convergent = vec![("publish", DeliveryClass::Convergent, PUBLISH)];
    let mut case = |name: &str,
                    plan: &dyn Fn(&Model) -> Result<Plan<Value>, PlanError>,
                    accepted: bool,
                    tail: Vec<(&'static str, DeliveryClass, &'static str)>,
                    declared: Vec<&'static str>,
                    labelled: Option<&'static str>,
                    leased: bool| {
        let isolated = World::new();
        let attempt = isolated.attempt(name);
        let held = |expires_at_ms| {
            vec![LeaseEntry {
                generation: generation(REQUIREMENT),
                owner: "another worker".to_string(),
                epoch: 1,
                expires_at_ms,
            }]
        };
        let claimed = |phase| {
            vec![ClaimEntry {
                id: Digest([7; 32]),
                operation: PUBLISH.to_string(),
                resource: "destination".to_string(),
                payload: Digest([9; 32]),
                approval: None,
                epoch: 1,
                phase,
                receipt: (phase == ClaimPhase::Committed).then(|| "receipt".to_string()),
                bar: None,
            }]
        };
        let (leases, claims) = match name {
            "unsettled-claim" => (vec![], claimed(ClaimPhase::Applying)),
            "unknown-claim" => (vec![], claimed(ClaimPhase::Unknown)),
            "settled-claim-twin" => (vec![], claimed(ClaimPhase::Committed)),
            "claimed-held-lease" => (held(u64::MAX), vec![]),
            "claimed-expired-lease-twin" => (held(0), vec![]),
            _ if leased => (held(u64::MAX), vec![]),
            _ => (vec![], vec![]),
        };
        if !leases.is_empty() || !claims.is_empty() {
            seed(&isolated, &attempt, leases, claims);
        }
        let refs_before = isolated.record_refs();
        let before = isolated.calls();
        let model = isolated.model(
            &attempt,
            match name {
                "rejected-candidate" => Mode::Wrong,
                _ => Mode::Answer,
            },
        );
        let ran = go(Order {
            world: &isolated,
            attempt: &attempt,
            requirement: REQUIREMENT,
            plan: plan(&model),
            accepted,
            tail,
            declared,
            labelled,
            facts: match name {
                "observed-fact-twin" => vec![issue()],
                _ => vec![],
            },
            budget: None,
        });
        let after = isolated.calls();
        let named = outcome(&ran);
        if named != "ran" {
            if after.model != before.model {
                refusals_called_the_model.push(name.to_string());
            }
            refusals_dispatched += after.publish - before.publish + after.link - before.link
                + lines(&isolated.destination.join("undeclared.log"));
            if isolated.record_refs() != refs_before {
                records_written_by_refusals.push(name.to_string());
            }
            if let Err(error) = &ran {
                messages.push((
                    error.to_string(),
                    format!("{error:?}"),
                    isolated.dir.path().display().to_string(),
                ));
            }
        }
        outcomes.insert(name.to_string(), json!(named));
    };
    case(
        "agent-without-acceptance",
        &|model: &Model| implemented(model),
        false,
        vec![],
        vec![],
        None,
        false,
    );
    case(
        "agent-without-acceptance-twin",
        &|model: &Model| implemented(model),
        true,
        vec![],
        vec![],
        None,
        false,
    );
    case(
        "agent-after-branch",
        &|model: &Model| agent_after_branch(model),
        true,
        vec![],
        vec![],
        None,
        false,
    );
    case(
        "agent-before-branch-twin",
        &|model: &Model| agent_before_branch(model),
        true,
        vec![],
        vec![],
        None,
        false,
    );
    for (name, delivery) in [
        ("claimed-tail", DeliveryClass::Claimed),
        ("native-key-tail", DeliveryClass::NativeKey),
        ("conditional-tail", DeliveryClass::Conditional),
    ] {
        case(
            name,
            &|_| echoed(),
            false,
            vec![("publish", delivery, PUBLISH)],
            vec![PUBLISH],
            None,
            false,
        );
    }
    case(
        "convergent-tail-twin",
        &|_| echoed(),
        false,
        convergent.clone(),
        vec![PUBLISH],
        None,
        false,
    );
    case(
        "tail-named-acceptance",
        &|_| echoed(),
        false,
        vec![("acceptance", DeliveryClass::Convergent, PUBLISH)],
        vec![PUBLISH],
        None,
        false,
    );
    case(
        "tail-named-twice",
        &|_| echoed(),
        false,
        vec![
            ("publish", DeliveryClass::Convergent, PUBLISH),
            ("publish", DeliveryClass::Convergent, LINK),
        ],
        vec![PUBLISH, LINK],
        None,
        false,
    );
    case(
        "tail-renamed-twin",
        &|_| echoed(),
        false,
        vec![
            ("publish", DeliveryClass::Convergent, PUBLISH),
            ("tracker-link", DeliveryClass::Convergent, LINK),
        ],
        vec![PUBLISH, LINK],
        None,
        false,
    );
    case(
        "leased-record",
        &|model: &Model| implemented(model),
        true,
        convergent.clone(),
        vec![PUBLISH],
        None,
        true,
    );
    case(
        "unleased-record-twin",
        &|model: &Model| implemented(model),
        true,
        convergent.clone(),
        vec![PUBLISH],
        None,
        false,
    );
    for name in ["unsettled-claim", "unknown-claim", "settled-claim-twin"] {
        case(
            name,
            &|_| echoed(),
            false,
            convergent.clone(),
            vec![PUBLISH],
            None,
            false,
        );
    }
    case(
        "claimed-unregistered",
        &|_| echoed(),
        false,
        vec![("publish", DeliveryClass::Claimed, UNREGISTERED)],
        vec![UNREGISTERED],
        None,
        false,
    );
    for (name, kind) in [
        ("displaced-candidate", DISPLACING),
        ("touched-record-twin", TOUCHING),
    ] {
        case(
            name,
            &|_| echoed(),
            false,
            vec![("publish", DeliveryClass::Claimed, kind)],
            vec![kind],
            None,
            false,
        );
    }
    for name in ["claimed-held-lease", "claimed-expired-lease-twin"] {
        case(
            name,
            &|model: &Model| implemented(model),
            true,
            vec![("publish", DeliveryClass::Claimed, CLAIMED)],
            vec![CLAIMED],
            None,
            false,
        );
    }
    case(
        "undeclared-effect",
        &|_| echoed(),
        false,
        vec![("other", DeliveryClass::Convergent, UNDECLARED)],
        vec![PUBLISH],
        None,
        false,
    );
    case(
        "declared-effect-twin",
        &|_| echoed(),
        false,
        vec![("other", DeliveryClass::Convergent, UNDECLARED)],
        vec![UNDECLARED],
        None,
        false,
    );
    case(
        "deterministic-after-branch-twin",
        &|_| deterministic_after_branch(),
        false,
        convergent.clone(),
        vec![PUBLISH],
        None,
        false,
    );
    case(
        "unobserved-fact",
        &|_| read_issue(),
        false,
        convergent.clone(),
        vec![PUBLISH],
        None,
        false,
    );
    case(
        "observed-fact-twin",
        &|_| read_issue(),
        false,
        convergent.clone(),
        vec![PUBLISH],
        None,
        false,
    );
    case(
        "rejected-candidate",
        &|model: &Model| implemented(model),
        true,
        convergent.clone(),
        vec![PUBLISH],
        None,
        false,
    );
    case(
        "diverged-effect",
        &|_| echoed(),
        false,
        vec![("publish", DeliveryClass::Convergent, LINK)],
        vec![PUBLISH, LINK],
        Some(PUBLISH),
        false,
    );
    case(
        "labelled-effect-twin",
        &|_| echoed(),
        false,
        vec![("publish", DeliveryClass::Convergent, LINK)],
        vec![PUBLISH, LINK],
        Some(LINK),
        false,
    );
    let messages_name_no_local_path = !messages.is_empty()
        && messages
            .iter()
            .all(|(display, debug, root)| !display.contains(root) && !debug.contains(root));
    json!({
        "outcomes": outcomes,
        "refusals_called_the_model": refusals_called_the_model,
        "refusals_dispatched": refusals_dispatched,
        "records_written_by_refusals": records_written_by_refusals,
        "messages_name_no_local_path": messages_name_no_local_path,
    })
}

fn seed(world: &World, attempt: &Attempt, leases: Vec<LeaseEntry>, claims: Vec<ClaimEntry>) {
    let work = work_key();
    let cancel = CancellationToken::new();
    let authority = block(RecordAuthority::open(
        &attempt.clone,
        path(&world.remote),
        NAMESPACE,
        work.clone(),
        record_git(),
        &cancel,
    ))
    .unwrap();
    let scope = RecordScope {
        capability: CapabilityId(CAPABILITY),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: &Allowed,
        cancel: &cancel,
    };
    let record = WorkRecord {
        schema: RECORD_SCHEMA.to_string(),
        work,
        generations: vec![],
        outputs: vec![],
        leases,
        reservations: vec![],
        claims,
        accounts: vec![],
        slots: vec![],
    };
    block(authority.update(&scope, None, &record)).unwrap();
}

fn outcome(ran: &Result<Ran, RunError>) -> String {
    match ran {
        Ok(_) => "ran".to_string(),
        Err(RunError::Unsupported(_)) => "unsupported".to_string(),
        Err(RunError::AgentAfterConstruct(_)) => "agent_after_construct".to_string(),
        Err(RunError::Delivery { .. }) => "delivery".to_string(),
        Err(RunError::Segment(_)) => "segment".to_string(),
        Err(RunError::Diverged { .. }) => "diverged".to_string(),
        Err(RunError::Blocked { cause, .. }) => format!(
            "blocked:{}",
            match cause {
                Blocking::Facts => "facts",
                Blocking::Lost => "lost",
                Blocking::Unreadable => "unreadable",
            }
        ),
        Err(RunError::Rejected(..)) => "rejected".to_string(),
        Err(RunError::Admission { .. }) => "admission".to_string(),
        Err(RunError::Unsettled { .. }) => "unsettled".to_string(),
        Err(RunError::Lease(_)) => "lease".to_string(),
        Err(RunError::Unregistered { .. }) => "unregistered".to_string(),
        Err(RunError::Displaced { .. }) => "displaced".to_string(),
        Err(RunError::Undeclared { .. }) => "undeclared".to_string(),
        Err(RunError::Step(_)) => "step".to_string(),
        Err(RunError::Effect { segment, .. }) => format!("effect:{segment}"),
        Err(RunError::Profile(_)) => "profile".to_string(),
        Err(RunError::Cadence(feedback)) => format!("cadence:{feedback}"),
        Err(other) => format!("other: {other}"),
    }
}

fn stage_view(stage: &runner::Stage) -> Value {
    json!({"node": stage.node.as_str(), "reused": stage.reused})
}

fn names(nodes: &[fiddle_runtime::core::NodeId]) -> Vec<String> {
    nodes.iter().map(|node| node.as_str().to_string()).collect()
}

fn retained_bindings(
    world: &World,
    clone: &Path,
) -> Vec<fiddle_runtime::factory::record::OutputBinding> {
    let authority = block(RecordAuthority::open(
        clone,
        path(&world.remote),
        NAMESPACE,
        work_key(),
        record_git(),
        &CancellationToken::new(),
    ))
    .unwrap();
    block(authority.read(&CancellationToken::new()))
        .unwrap()
        .map(|head| head.into_record().outputs)
        .unwrap_or_default()
}

fn retained_candidate(world: &World, clone: &Path, requirement: &str) -> Option<String> {
    retained_bindings(world, clone)
        .into_iter()
        .filter(|output| {
            output.key.generation == generation(requirement)
                && output.key.node.as_str() == "implement"
        })
        .flat_map(|output| output.artifacts)
        .find(|artifact| artifact.kind == ArtifactKind::Candidate)
        .map(|artifact| artifact.object.as_str().to_string())
}

fn retained_answer(world: &World, clone: &Path, requirement: &str) -> Option<String> {
    let json = retained_bindings(world, clone)
        .into_iter()
        .filter(|output| {
            output.key.generation == generation(requirement)
                && output.key.node.as_str() == "implement"
        })
        .flat_map(|output| output.artifacts)
        .find(|artifact| artifact.kind == ArtifactKind::Json)?;
    let bytes = git_bytes(clone, &["cat-file", "blob", json.object.as_str()]);
    let draft: Draft = serde_json::from_slice(&bytes).ok()?;
    Some(draft.answer)
}

fn generation(requirement: &str) -> GenerationId {
    GenerationId::of(&RequestKey::derive(&work_key(), requirement, &[], &[]).unwrap())
}

fn work_key() -> WorkKey {
    WorkKey::derive("fiddle", &INVOCATION.parse::<InvocationRef>().unwrap()).unwrap()
}

fn record_git() -> GitCli {
    GitCli::new(PathBuf::from("git"), String::new(), "", PATIENT)
}

fn registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| install(INSTALLED).expect("the fixture effects install once"));
}

fn unshipped(
    _executor: &Executor<'_>,
    _params: &StepParams,
) -> Result<Box<dyn DynEffect>, EffectError> {
    Err(EffectError::Unbuildable {
        kind: EffectName::shipped(PUBLISH),
        reason: "the runner builds these effects from the retained candidate".to_string(),
    })
}

fn append(log: &Path, line: &str) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn lines(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

fn block<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_bytes(dir, args))
        .unwrap()
        .trim()
        .to_string()
}

fn git_bytes(dir: &Path, args: &[&str]) -> Vec<u8> {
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
    assert!(output.status.success(), "git {args:?}: {output:?}");
    output.stdout
}

const TERM_MS: u64 = 60_000;
const SHORT_TERM_MS: u64 = 800;
const RENEWAL_PATIENCE: Duration = Duration::from_secs(10);
const OUTLAST: &str = "answer the brief for longer than one lease term";
const SUPERSEDED: &str = "answer the brief while a successor takes the lease";
const CONTENDED: &str = "answer the brief while another writer moves the record";
const ACCEPTANCE_NODE: &str = "linger/acceptance";
const LINGER: Duration = Duration::from_millis(600);
const PUSH_PAUSE: Duration = Duration::from_secs(2);
const AFTER_DROP: Duration = Duration::from_secs(4);
const ABANDONED: &str = "the test dropped the run while its renewal was in flight";
const CLAIM_LONG: &str = "answer the brief with a claimed delivery longer than the lease term";
const DISPATCH_WINDOW_MS: u64 = 100;
const SETTLE_CONTENDED: &str = "answer the brief while a rival writes before the claim settles";
const SETTLE_UNRENEWED: &str = "answer the brief while the renewal before the settle fails";
const CLAIM_LATE: &str = "answer the brief with a claim whose dispatch ends with the lease due";
const LAPSED_IN_BUILD: &str = "answer the brief with a lapse outside any renewal";
const CLAIM_PROPOSED: &str = "answer the brief with a claim whose proposal is slow";
const CLAIM_HUNG: &str = "answer the brief with a claimed delivery that hangs";
const ABANDONED_RUN: &str = "answer the brief and drop the run while it renews";
const LINGERED: &str = "answer the brief across a lapse the renewal sees";
const DEVELOPED_LONG: &str = "answer the brief through a developer longer than the lease term";
const DEVELOPED_CONTENDED: &str = "answer the brief through a developer while the record moves";
const EFFECT_LONG: &str = "answer the brief with a tail effect longer than the lease term";
const EFFECT_CONTENDED: &str = "answer the brief with a tail effect while the record moves";
const FOREIGN_ACCOUNT: &str = "answer the brief with an account of a lapsed epoch";
const CLAIM_CONTENDED: &str =
    "answer the brief while another writer moves the record before the claim";
const MIDSTEP: &str = "answer the brief in one step longer than the lease term";
const MIDSTEP_CONTENDED: &str =
    "answer the brief in one step while another writer moves the record";
const IMPLEMENT_ACCEPTANCE: &str = "implement/acceptance";
const WHOLE: &str = "answer the brief with the whole envelope";
const LAPSED: &str = "answer the brief across a lapse";
const SABOTAGED: &str = "answer the brief while the store fails";
const FOREIGN: &str = "answer the brief after a lost attempt";
const WHOLE_GREEDY: &str = "answer the brief with more than the free room";
const BEFORE_CHANGE: &str = "answer the brief before a requirement change";
const AFTER_CHANGE: &str = "answer the brief after a requirement change";
const IMPLEMENT: &str = "PATH:implement";
const REVIEW: &str = "PATH:review";

#[derive(Clone)]
struct Gateway {
    dispatched: Arc<Mutex<Vec<String>>>,
}

impl Gateway {
    fn new() -> Gateway {
        Gateway {
            dispatched: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn log(&self) -> Vec<String> {
        self.dispatched.lock().unwrap().clone()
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
        let sent = serde_json::to_string(&request).unwrap();
        let caller = [IMPLEMENT, REVIEW]
            .into_iter()
            .find(|mark| sent.contains(mark))
            .unwrap_or("unmarked");
        self.dispatched.lock().unwrap().push(caller.to_string());
        MockCompletionModel::new([MockTurn::text("satisfied").with_usage(turn_usage())])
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

struct Budgeted {
    gateway: Gateway,
    calls: u64,
    review: u64,
    max_calls: u64,
    clock: Arc<StepClock>,
    pace: Pace,
    term_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Pace {
    Steady,
    LapseAfterReview,
    Outlast,
    Supersede,
    Contend,
    TouchBeforeClaim,
    LapseAndLinger,
    OutlastEffect,
    ContendEffect,
    SlowClaim,
    HungClaim,
    SlowProposal,
    LateDispatch,
    LapseInBuild,
    RefreshConflicts,
    RefreshFails,
    AbandonInRenewal,
}

struct StepClock(std::sync::atomic::AtomicU64);

impl StepClock {
    fn now() -> Arc<StepClock> {
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        Arc::new(StepClock(std::sync::atomic::AtomicU64::new(wall)))
    }

    fn advance(&self, by_ms: u64) {
        self.0.fetch_add(by_ms, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Clock for StepClock {
    fn now_ms(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn turn_usage() -> Usage {
    Usage {
        input_tokens: 150,
        output_tokens: 20,
        total_tokens: 170,
        ..Usage::new()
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

fn run_limits() -> BudgetLimits {
    BudgetLimits {
        max_calls: 100,
        max_processed_tokens: 100_000_000,
        max_cost_micros: None,
        expires_at_unix_ms: u64::MAX / 2,
    }
}

fn run_verification() -> Spent {
    Spent {
        calls: 1,
        processed_tokens: 1_000,
        cost_micros: 0,
    }
}

struct Metered {
    gateway: Gateway,
    turns: u64,
    sabotage: Option<PathBuf>,
    linger: Option<Linger>,
    within: Option<Within>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Midstep {
    Outlast,
    Contend,
}

struct Within {
    midstep: Midstep,
    clock: Arc<StepClock>,
    remote: PathBuf,
    other: Attempt,
}

impl Within {
    async fn renewed_async(&self, account: Option<&RequestAccount>) -> bool {
        let started = std::time::Instant::now();
        while started.elapsed() < RENEWAL_PATIENCE {
            if renewed_for(&self.remote, account, self.clock.now_ms()) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    async fn outlast_async(&self, account: Option<&RequestAccount>) -> Result<(), String> {
        if self.midstep == Midstep::Contend {
            self.touch();
        }
        self.clock.advance(SHORT_TERM_MS * 3 / 5);
        let renewed = self.renewed_async(account).await;
        if self.midstep == Midstep::Outlast && !renewed {
            return Err("the run did not renew its lease while the phase ran".to_string());
        }
        if self.midstep == Midstep::Outlast {
            self.clock.advance(SHORT_TERM_MS * 3 / 5);
        }
        Ok(())
    }

    fn touch(&self) {
        std::thread::scope(|threads| {
            threads
                .spawn(|| interfere(&self.remote, &self.other, false))
                .join()
                .unwrap()
        });
    }

    fn renewed(&self, account: Option<&RequestAccount>) -> bool {
        let started = std::time::Instant::now();
        while started.elapsed() < RENEWAL_PATIENCE {
            if renewed_for(&self.remote, account, self.clock.now_ms()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn outlast(&self, account: &RequestAccount) -> Result<(), StepFailure> {
        if self.midstep == Midstep::Contend {
            self.touch();
        }
        self.clock.advance(SHORT_TERM_MS * 3 / 5);
        let renewed = self.renewed(Some(account));
        if self.midstep == Midstep::Outlast && !renewed {
            return Err(StepFailure(
                "the run did not renew its lease while the step ran".to_string(),
            ));
        }
        if self.midstep == Midstep::Outlast {
            self.clock.advance(SHORT_TERM_MS * 3 / 5);
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Linger {
    clock: Arc<StepClock>,
    by_ms: u64,
}

impl PureStep for Linger {
    type Input = Draft;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements("the draft is kept")
    }

    fn run(&self, input: Draft) -> Result<Draft, StepFailure> {
        self.clock.advance(self.by_ms);
        Ok(input)
    }
}

impl PureStep for Metered {
    type Input = Brief;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements("the draft answers the brief")
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: "model".into(),
            reasoning: "medium".into(),
            prompt: "implement".into(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".into(),
            feedback: "final_gate".into(),
        })
    }

    fn run(&self, _input: Brief) -> Result<Draft, StepFailure> {
        Err(StepFailure(
            "the agent step ran without an account, so it sends no request".to_string(),
        ))
    }

    fn run_given(&self, input: Brief, given: &Given<'_>) -> Result<Draft, StepFailure> {
        let Some(account) = given.account() else {
            return self.run(input);
        };
        for turn in 0..self.turns {
            if let Some(within) = self.within.as_ref().filter(|_| turn == 1) {
                within.outlast(account)?;
            }
            let model = account.model(self.gateway.clone());
            let request = MockCompletionModel::new([])
                .completion_request(format!("{IMPLEMENT} {}", input.text))
                .max_tokens(64)
                .build();
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .unwrap()
                            .block_on(model.completion(request))
                    })
                    .join()
                    .unwrap()
            })
            .map_err(|error| StepFailure(error.to_string()))?;
        }
        if let Some(linger) = &self.linger {
            linger.clock.advance(linger.by_ms);
        }
        if let Some(remote) = &self.sabotage {
            std::fs::rename(remote, remote.with_extension("gone")).unwrap();
            return Err(StepFailure("the step failed after it spent".to_string()));
        }
        Ok(Draft { answer: input.text })
    }
}

fn metered(
    gateway: &Gateway,
    turns: u64,
    sabotage: Option<PathBuf>,
) -> Result<Plan<Value>, PlanError> {
    Ok(Plan::new(
        brief(),
        step(
            "implement",
            Metered {
                gateway: gateway.clone(),
                turns,
                sabotage,
                linger: None,
                within: None,
            },
        )?,
    )
    .erase())
}

fn midstep(gateway: &Gateway, within: Within) -> Result<Plan<Value>, PlanError> {
    Ok(Plan::new(
        brief(),
        step(
            "implement",
            Metered {
                gateway: gateway.clone(),
                turns: 2,
                sabotage: None,
                linger: None,
                within: Some(within),
            },
        )?,
    )
    .erase())
}

fn lingering(gateway: &Gateway, linger: &Linger) -> Result<Plan<Value>, PlanError> {
    let flow = step(
        "implement",
        Metered {
            gateway: gateway.clone(),
            turns: 1,
            sabotage: None,
            linger: Some(linger.clone()),
            within: None,
        },
    )?
    .then("linger", linger.clone())?;
    Ok(Plan::new(brief(), flow).erase())
}

struct Run<'a> {
    world: &'a World,
    attempt: &'a Attempt,
    requirement: &'a str,
    gateway: &'a Gateway,
    clock: &'a Arc<StepClock>,
    turns: u64,
    calls: u64,
    review: u64,
    max_calls: u64,
}

impl Run<'_> {
    fn order(&self, lapse_after_review: bool, sabotage: Option<PathBuf>) -> Order<'_> {
        Order {
            world: self.world,
            attempt: self.attempt,
            requirement: self.requirement,
            plan: metered(self.gateway, self.turns, sabotage),
            accepted: true,
            tail: vec![],
            declared: vec![],
            labelled: None,
            facts: vec![],
            budget: Some(Budgeted {
                gateway: self.gateway.clone(),
                calls: self.calls,
                review: self.review,
                max_calls: self.max_calls,
                clock: self.clock.clone(),
                pace: match lapse_after_review {
                    true => Pace::LapseAfterReview,
                    false => Pace::Steady,
                },
                term_ms: TERM_MS,
            }),
        }
    }

    fn paced(&self, pace: Pace, term_ms: u64, plan: Result<Plan<Value>, PlanError>) -> Order<'_> {
        let mut order = self.order(false, None);
        order.plan = plan;
        if let Some(budgeted) = order.budget.as_mut() {
            budgeted.pace = pace;
            budgeted.term_ms = term_ms;
        }
        order
    }
}

fn reservations_of(record: &Value) -> Vec<Value> {
    record["reservations"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn envelope_of(record: &Value, label: &str, epoch: u64, requirement: &str) -> Value {
    let id = json!(envelope_id(generation(requirement), epoch, label).to_string());
    reservations_of(record)
        .into_iter()
        .find(|entry| entry["id"] == id)
        .unwrap_or(Value::Null)
}

fn settled_in(history: &[Value], id: &Value) -> usize {
    history
        .iter()
        .position(|record| {
            reservations_of(record)
                .iter()
                .any(|entry| entry["id"] == *id && !entry["settlement"].is_null())
        })
        .unwrap()
}

fn outputs_in(record: &Value) -> usize {
    record["outputs"].as_array().map_or(0, Vec::len)
}

fn unknown_at(allowance: &Value) -> Value {
    json!({
        "basis": "unknown",
        "charged": {
            "calls": allowance["calls"],
            "processed_tokens": allowance["processed_tokens"],
            "cost_micros": 0,
        },
        "overrun": null,
    })
}

fn charged(calls: u64) -> Value {
    json!({
        "basis": "measured",
        "charged": {"calls": calls, "processed_tokens": calls * 170, "cost_micros": 0},
        "overrun": null,
    })
}

#[test]
fn a_budgeted_run_debits_every_model_call_to_its_envelopes_settled_with_its_outputs() {
    let world = World::new();
    let attempt = world.attempt("budgeted");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: REQUIREMENT,
        gateway: &gateway,
        clock: &clock,
        turns: 3,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let ran = go(run.order(false, None));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(
        gateway.log(),
        [IMPLEMENT, IMPLEMENT, IMPLEMENT, REVIEW],
        "the gateway logs every dispatch of the agent step and of the semantic reviewer"
    );
    let history: Vec<Value> = world.record_history().into_iter().rev().collect();
    let last = history.last().unwrap();
    assert_eq!(
        reservations_of(last).len(),
        2,
        "{:?}",
        reservations_of(last)
    );
    let implementation = envelope_of(last, "run", 1, REQUIREMENT);
    let verification = envelope_of(last, "verify", 1, REQUIREMENT);
    assert_eq!(implementation["purpose"], json!("implementation"));
    assert_eq!(verification["purpose"], json!("verification"));
    assert_eq!(implementation["settlement"], charged(3));
    assert_eq!(verification["settlement"], charged(1));
    let implemented = settled_in(&history, &implementation["id"]);
    let verified = settled_in(&history, &verification["id"]);
    assert!(
        outputs_in(&history[implemented]) > outputs_in(&history[implemented - 1]),
        "the write that publishes the agent step's output settles the implementation envelope"
    );
    assert!(
        outputs_in(&history[verified]) > outputs_in(&history[verified - 1])
            && outputs_in(&history[verified]) == outputs_in(last),
        "the write that publishes the accepted evaluation settles the verification envelope"
    );
}

#[test]
fn an_implementation_that_spends_its_whole_envelope_still_gets_its_review() {
    let world = World::new();
    let attempt = world.attempt("whole");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: WHOLE,
        gateway: &gateway,
        clock: &clock,
        turns: 3,
        calls: 3,
        review: 1,
        max_calls: 4,
    };
    let ran = go(run.order(false, None));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(gateway.log(), [IMPLEMENT, IMPLEMENT, IMPLEMENT, REVIEW]);
    let last = world.record_history().into_iter().next().unwrap();
    let implementation = envelope_of(&last, "run", 1, WHOLE);
    assert_eq!(
        implementation["settlement"]["charged"]["calls"], implementation["allowance"]["calls"],
        "the agent step spent its whole implementation envelope"
    );
    assert_eq!(
        envelope_of(&last, "verify", 1, WHOLE)["settlement"],
        charged(1),
        "the review ran on the withheld verification allowance"
    );
    let greedy = world.attempt("greedy");
    let refused = go(Run {
        attempt: &greedy,
        requirement: WHOLE_GREEDY,
        calls: 4,
        ..run
    }
    .order(false, None));
    assert!(
        matches!(
            &refused,
            Err(RunError::Reservation(
                ReservationError::VerificationWithheld {
                    limit: fiddle_runtime::core::Limit::Calls,
                    withheld: 1,
                    ..
                }
            ))
        ),
        "with max_calls 4, an implementation envelope of 4 would take the withheld call: {:?}",
        refused.as_ref().err()
    );
    assert_eq!(
        gateway.log().len(),
        4,
        "the refused implementation envelope sends nothing"
    );
}

#[test]
fn a_budget_smaller_than_the_run_stops_it_before_the_excess_dispatch() {
    let world = World::new();
    let attempt = world.attempt("short");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let before = world.calls();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: CHANGED_REQUIREMENT,
        gateway: &gateway,
        clock: &clock,
        turns: 3,
        calls: 2,
        review: 1,
        max_calls: 100,
    };
    let ran = go(run.order(false, None));
    let refusal = match &ran {
        Err(RunError::Step(PlanError::Step { failure, .. })) => failure.0.clone(),
        other => panic!(
            "the third request is refused inside the step: {:?}",
            other.as_ref().err()
        ),
    };
    assert!(
        refusal.contains("max_calls is 2, and this request would bring the total to 3"),
        "{refusal}"
    );
    assert_eq!(
        gateway.log(),
        [IMPLEMENT, IMPLEMENT],
        "the gateway serves the two calls the envelope allows and never sees the third"
    );
    assert_eq!(world.calls().since(before)["reviews"], json!(0));
    let last = world.record_history().into_iter().next().unwrap();
    assert_eq!(
        reservations_of(&last).len(),
        1,
        "no review envelope is reserved"
    );
    assert_eq!(
        envelope_of(&last, "run", 1, CHANGED_REQUIREMENT)["settlement"],
        charged(2),
        "a failing run settles its envelope at the use it measured"
    );
}

#[test]
fn a_lease_that_lapses_between_the_review_and_the_publishing_write_settles_the_review_as_unknown() {
    let world = World::new();
    let attempt = world.attempt("lapsed");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: LAPSED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let started = clock.now_ms();
    let ran = go(run.order(true, None));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(
        ran.as_ref().unwrap().lapses,
        vec![Lapse {
            epoch: 1,
            expires_at_ms: started + TERM_MS,
            observed_at_ms: started + 2 * TERM_MS,
        }],
        "the lapse during the review is recorded, not dropped"
    );
    let last = world.record_history().into_iter().next().unwrap();
    let verification = envelope_of(&last, "verify", 1, LAPSED);
    assert_eq!(
        verification["settlement"],
        unknown_at(&verification["allowance"]),
        "a successor epoch cannot know the review's use, so it settles it at its full allowance"
    );
    assert!(
        last["leases"][0]["epoch"].as_u64().unwrap() >= 2,
        "the publishing write ran under a successor epoch: {}",
        last["leases"]
    );
    let open: Vec<Value> = reservations_of(&last)
        .into_iter()
        .filter(|entry| entry["settlement"].is_null())
        .collect();
    assert_eq!(
        (reservations_of(&last).len(), open),
        (2, vec![]),
        "the lapse leaves no open envelope behind"
    );
    let again = world.attempt("again");
    let rerun = go(run.order(false, None).with_attempt(&again));
    assert_eq!(outcome(&rerun), "ran", "{:?}", rerun.as_ref().err());
}

#[test]
fn a_failed_settlement_is_reported_beside_the_failure_and_a_later_run_settles_it_as_unknown() {
    let world = World::new();
    let attempt = world.attempt("sabotaged");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: SABOTAGED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let ran = go(run.order(false, Some(world.remote.clone())));
    std::fs::rename(world.remote.with_extension("gone"), &world.remote).unwrap();
    match &ran {
        Err(RunError::SettlementFailed {
            error, settlement, ..
        }) => {
            assert!(
                matches!(**error, RunError::Step(_)),
                "the original failure is kept: {error}"
            );
            assert!(
                !matches!(**settlement, RunError::Step(_)),
                "the settlement failure is reported beside it: {settlement}"
            );
        }
        other => panic!(
            "a failed settlement is not dropped: {:?}",
            other.as_ref().err()
        ),
    }
    let open = envelope_of(
        &world.record_history().into_iter().next().unwrap(),
        "run",
        1,
        SABOTAGED,
    );
    assert!(
        open["settlement"].is_null(),
        "the store refused the settlement"
    );
    clock.advance(2 * TERM_MS);
    let later = world.attempt("later");
    let rerun = go(run.order(false, None).with_attempt(&later));
    assert_eq!(outcome(&rerun), "ran", "{:?}", rerun.as_ref().err());
    let last = world.record_history().into_iter().next().unwrap();
    let lost = envelope_of(&last, "run", 1, SABOTAGED);
    assert_eq!(
        lost["settlement"],
        unknown_at(&lost["allowance"]),
        "a later run settles the lapsed envelope as unknown under its own lease before it reserves"
    );
}

#[test]
fn a_run_settles_another_epochs_lapsed_open_envelope_as_unknown_before_it_reserves() {
    let world = World::new();
    let prior = world.attempt("prior");
    let cancel = CancellationToken::new();
    let authority = block(RecordAuthority::open(
        &prior.clone,
        path(&world.remote),
        NAMESPACE,
        work_key(),
        record_git(),
        &cancel,
    ))
    .unwrap();
    let scope = RecordScope {
        capability: CapabilityId(CAPABILITY),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: &Allowed,
        cancel: &cancel,
    };
    let clock = StepClock::now();
    let generation = generation(FOREIGN);
    let (lease, head) = match block(acquire(
        &authority,
        &scope,
        clock.as_ref(),
        None,
        generation,
        "prior",
        TERM_MS,
    )) {
        Ok(Proceeded::Ran(Admitted { lease, head })) => (lease, head),
        other => panic!("the prior attempt acquires the lease: {other:?}"),
    };
    let head = match block(open_account(
        &authority,
        &scope,
        clock.as_ref(),
        Some(&head),
        generation,
        run_limits(),
        run_verification(),
        None,
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("the prior attempt opens the account: {other:?}"),
    };
    let head = match block(reserve(
        &authority,
        &scope,
        clock.as_ref(),
        &lease,
        &head,
        EnvelopeRequest {
            label: "lost".to_string(),
            purpose: Purpose::Implementation,
            allowance: Reservation {
                calls: 2,
                processed_tokens: 1_000,
                cost: None,
            },
        },
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("the prior attempt reserves an envelope: {other:?}"),
    };
    let gateway = Gateway::new();
    let held = world.attempt("held");
    let run = Run {
        world: &world,
        attempt: &held,
        requirement: FOREIGN,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let refused = go(run.order(false, None));
    assert_eq!(
        outcome(&refused),
        "lease",
        "a live lease keeps its envelope: {:?}",
        refused.as_ref().err()
    );
    assert!(
        gateway.log().is_empty(),
        "the refusal comes before any dispatch"
    );
    match block(renew(&authority, &scope, clock.as_ref(), &head, &lease, 0)) {
        Ok(Proceeded::Ran(_)) => {}
        other => panic!("the prior attempt releases its lease: {other:?}"),
    }
    let after = world.attempt("after");
    let ran = go(run.order(false, None).with_attempt(&after));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(gateway.log(), [IMPLEMENT, REVIEW]);
    let last = world.record_history().into_iter().next().unwrap();
    let lost = envelope_of(&last, "lost", lease.epoch(), FOREIGN);
    assert_eq!(
        lost["settlement"],
        json!({"basis": "unknown", "charged": {"calls": 2, "processed_tokens": 1000, "cost_micros": 0}, "overrun": null}),
        "the lapsed envelope is charged its full allowance"
    );
}

#[test]
fn an_unbudgeted_run_refuses_a_record_that_holds_an_open_envelope() {
    let world = World::new();
    let prior = world.attempt("prior");
    let cancel = CancellationToken::new();
    let authority = block(RecordAuthority::open(
        &prior.clone,
        path(&world.remote),
        NAMESPACE,
        work_key(),
        record_git(),
        &cancel,
    ))
    .unwrap();
    let scope = RecordScope {
        capability: CapabilityId(CAPABILITY),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: &Allowed,
        cancel: &cancel,
    };
    let clock = StepClock::now();
    let generation = generation(REQUIREMENT);
    let Ok(Proceeded::Ran(Admitted { lease, head })) = block(acquire(
        &authority,
        &scope,
        clock.as_ref(),
        None,
        generation,
        "prior",
        TERM_MS,
    )) else {
        panic!("the prior attempt acquires the lease");
    };
    let Ok(Proceeded::Ran(head)) = block(open_account(
        &authority,
        &scope,
        clock.as_ref(),
        Some(&head),
        generation,
        run_limits(),
        run_verification(),
        None,
    )) else {
        panic!("the prior attempt opens the account");
    };
    let Ok(Proceeded::Ran(head)) = block(reserve(
        &authority,
        &scope,
        clock.as_ref(),
        &lease,
        &head,
        EnvelopeRequest {
            label: "lost".to_string(),
            purpose: Purpose::Implementation,
            allowance: Reservation {
                calls: 2,
                processed_tokens: 1_000,
                cost: None,
            },
        },
    )) else {
        panic!("the prior attempt reserves an envelope");
    };
    let Ok(Proceeded::Ran(_)) = block(renew(&authority, &scope, clock.as_ref(), &head, &lease, 0))
    else {
        panic!("the prior attempt releases its lease");
    };
    let attempt = world.attempt("unbudgeted");
    let ran = go(Order {
        world: &world,
        attempt: &attempt,
        requirement: REQUIREMENT,
        plan: implemented(&world.model(&attempt, Mode::Answer)),
        accepted: true,
        tail: vec![],
        declared: vec![],
        labelled: None,
        facts: vec![],
        budget: None,
    });
    let lost = envelope_id(generation, lease.epoch(), "lost");
    match &ran {
        Err(RunError::OpenEnvelope { id, epoch }) => {
            assert_eq!((*id, *epoch), (lost, lease.epoch()))
        }
        other => panic!(
            "an unbudgeted run settles nothing: {:?}",
            other.as_ref().err()
        ),
    }
    assert_eq!(world.calls().model, 0, "the refusal comes before the model");
}

#[test]
fn a_dead_run_of_one_generation_does_not_block_a_budgeted_run_of_another() {
    let world = World::new();
    let dead = world.attempt("dead");
    let cancel = CancellationToken::new();
    let authority = block(RecordAuthority::open(
        &dead.clone,
        path(&world.remote),
        NAMESPACE,
        work_key(),
        record_git(),
        &cancel,
    ))
    .unwrap();
    let scope = RecordScope {
        capability: CapabilityId(CAPABILITY),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: &Allowed,
        cancel: &cancel,
    };
    let clock = StepClock::now();
    let before = generation(BEFORE_CHANGE);
    let Ok(Proceeded::Ran(Admitted { lease, head })) = block(acquire(
        &authority,
        &scope,
        clock.as_ref(),
        None,
        before,
        "dead",
        TERM_MS,
    )) else {
        panic!("the dead attempt acquires its lease");
    };
    let Ok(Proceeded::Ran(head)) = block(open_account(
        &authority,
        &scope,
        clock.as_ref(),
        Some(&head),
        before,
        run_limits(),
        run_verification(),
        None,
    )) else {
        panic!("the dead attempt opens its account");
    };
    let Ok(Proceeded::Ran(_)) = block(reserve(
        &authority,
        &scope,
        clock.as_ref(),
        &lease,
        &head,
        EnvelopeRequest {
            label: "run".to_string(),
            purpose: Purpose::Implementation,
            allowance: Reservation {
                calls: 2,
                processed_tokens: 1_000,
                cost: None,
            },
        },
    )) else {
        panic!("the dead attempt reserves its envelope and then dies");
    };
    let gateway = Gateway::new();
    let changed = world.attempt("changed");
    let run = Run {
        world: &world,
        attempt: &changed,
        requirement: AFTER_CHANGE,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let ran = go(run.order(false, None));
    assert_eq!(
        outcome(&ran),
        "ran",
        "the changed requirement is a generation of its own: {:?}",
        ran.as_ref().err()
    );
    assert_eq!(gateway.log(), [IMPLEMENT, REVIEW]);
    let last = world.record_history().into_iter().next().unwrap();
    assert!(
        envelope_of(&last, "run", lease.epoch(), BEFORE_CHANGE)["settlement"].is_null(),
        "a lease of the other generation neither settles nor spends the dead envelope"
    );
    assert_eq!(
        envelope_of(&last, "run", 1, AFTER_CHANGE)["settlement"],
        charged(1)
    );
    assert_eq!(
        envelope_of(&last, "verify", 1, AFTER_CHANGE)["settlement"],
        charged(1)
    );
    let accounts = last["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2, "each generation keeps its own account");
    clock.advance(2 * TERM_MS);
    let resumed = world.attempt("resumed");
    let rerun = go(Run {
        attempt: &resumed,
        requirement: BEFORE_CHANGE,
        ..run
    }
    .order(false, None));
    assert_eq!(outcome(&rerun), "ran", "{:?}", rerun.as_ref().err());
    let last = world.record_history().into_iter().next().unwrap();
    let lost = envelope_of(&last, "run", lease.epoch(), BEFORE_CHANGE);
    assert_eq!(
        lost["settlement"],
        unknown_at(&lost["allowance"]),
        "a lease of the dead generation settles its envelope as unknown"
    );
}

const DEVELOPED: &str = "answer the brief through a developer that spends its room";

struct Spending {
    gateway: Gateway,
}

#[async_trait]
impl Drafter for Spending {
    fn debits_account(&self) -> bool {
        true
    }

    async fn draft(&self, draft: &Drafted<'_>) -> Result<Value, String> {
        let account = draft
            .account
            .ok_or_else(|| "the developer received no account".to_string())?;
        for turn in 0..8 {
            let request = MockCompletionModel::new([])
                .completion_request(format!("{IMPLEMENT} {} {turn}", draft.attempt))
                .max_tokens(64)
                .build();
            if account
                .model(self.gateway.clone())
                .completion(request)
                .await
                .is_err()
            {
                break;
            }
        }
        serde_json::to_value(Draft {
            answer: ANSWER.to_string(),
        })
        .map_err(|error| error.to_string())
    }
}

fn demanding(acceptance: DefinitionDigest) -> AgentProfile {
    AgentProfile {
        id: fiddle_runtime::factory::agent_profile::AgentProfileId("on-demand".to_string()),
        feedback: DevelopmentFeedback::OnDemand,
        ..AgentProfile::current(acceptance)
    }
}

#[test]
fn a_developer_that_spends_its_room_still_gets_its_review() {
    let world = World::new();
    let attempt = world.attempt("developed");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: DEVELOPED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 3,
        review: 1,
        max_calls: 4,
    };
    let drafter = Spending {
        gateway: gateway.clone(),
    };
    let ran = go_with(run.order(false, None), demanding, Some(&drafter));
    assert_eq!(
        (outcome(&ran), gateway.log()),
        (
            "ran".to_string(),
            vec![
                IMPLEMENT.to_string(),
                IMPLEMENT.to_string(),
                REVIEW.to_string()
            ]
        ),
        "the developer spends the envelope less the review it withholds: {:?}",
        ran.as_ref().err()
    );
}

fn lease_expiries(remote: &Path) -> Vec<u64> {
    let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work_key().as_str());
    let shown = Command::new("git")
        .current_dir(remote)
        .args(["show", &format!("{record_ref}:record.json")])
        .output()
        .unwrap();
    serde_json::from_slice::<Value>(&shown.stdout)
        .ok()
        .and_then(|record| record["leases"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|lease| lease["expires_at_ms"].as_u64())
        .collect()
}

fn renewed_for(remote: &Path, account: Option<&RequestAccount>, now_ms: u64) -> bool {
    let wanted = now_ms + SHORT_TERM_MS / 2;
    account.is_none_or(|account| account.lease_expires_at_ms() > wanted)
        && lease_expiries(remote).iter().any(|expiry| *expiry > wanted)
}

fn lease_history(history: &[Value]) -> Vec<(u64, String, u64)> {
    let mut seen: Vec<(u64, String, u64)> = Vec::new();
    for record in history {
        for lease in record["leases"].as_array().into_iter().flatten() {
            let entry = (
                lease["epoch"].as_u64().unwrap(),
                lease["owner"].as_str().unwrap().to_string(),
                lease["expires_at_ms"].as_u64().unwrap(),
            );
            if seen.last() != Some(&entry) {
                seen.push(entry);
            }
        }
    }
    seen
}

fn holds_output(record: &Value, node: &str) -> bool {
    record["outputs"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|output| output["key"]["node"] == json!(node))
}

#[test]
fn a_run_longer_than_its_lease_term_renews_the_lease_and_ends_at_its_admitted_epoch() {
    let world = World::new();
    let attempt = world.attempt("outlast");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: OUTLAST,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let linger = Linger {
        clock: clock.clone(),
        by_ms: SHORT_TERM_MS * 3 / 5,
    };
    let ran = go(run.paced(Pace::Outlast, SHORT_TERM_MS, lingering(&gateway, &linger)));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    let elapsed = clock.now_ms() - started;
    assert_eq!(
        elapsed,
        4 * (SHORT_TERM_MS * 3 / 5),
        "two steps and the review each outlast part of the term"
    );
    assert!(
        elapsed > 2 * SHORT_TERM_MS,
        "the run outlasts two lease terms"
    );
    assert_eq!(gateway.log(), [IMPLEMENT, REVIEW]);
    let history: Vec<Value> = world.record_history().into_iter().rev().collect();
    let leases: Vec<(u64, String, u64)> = lease_history(&history)
        .into_iter()
        .map(|(epoch, owner, expires)| (epoch, owner, expires - started))
        .collect();
    let step = SHORT_TERM_MS * 3 / 5;
    assert_eq!(
        leases,
        vec![
            (1, "resume".to_string(), SHORT_TERM_MS),
            (1, "resume".to_string(), step + SHORT_TERM_MS),
            (1, "resume".to_string(), 2 * step + SHORT_TERM_MS),
            (1, "resume".to_string(), 3 * step + SHORT_TERM_MS),
            (1, "resume".to_string(), 4 * step + SHORT_TERM_MS),
            (1, "resume".to_string(), 4 * step),
        ],
        "each write and the review renew the one lease before it lapses, and the run releases it"
    );
    let last = history.last().unwrap();
    assert_eq!(
        envelope_of(last, "run", 1, OUTLAST)["settlement"],
        charged(1)
    );
    assert_eq!(
        envelope_of(last, "verify", 1, OUTLAST)["settlement"],
        charged(1),
        "the review was paid from an envelope its own epoch settles at the measured use"
    );
    assert!(holds_output(last, ACCEPTANCE_NODE));
}

#[test]
fn a_superseded_owner_is_refused_its_next_write_after_its_successor_lapses() {
    let world = World::new();
    let attempt = world.attempt("superseded");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: SUPERSEDED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let ran = go(run.paced(Pace::Supersede, TERM_MS, metered(&gateway, 1, None)));
    match &ran {
        Err(RunError::SettlementFailed {
            error, settlement, ..
        }) => {
            assert!(
                matches!(
                    error.as_ref(),
                    RunError::Lease(LeaseError::Superseded {
                        held: 1,
                        current: Some(2),
                        ..
                    })
                ),
                "{error}"
            );
            assert!(
                matches!(
                    settlement.as_ref(),
                    RunError::Lease(LeaseError::Superseded {
                        held: 1,
                        current: Some(2),
                        ..
                    })
                ),
                "{settlement}"
            );
        }
        other => panic!(
            "the superseded owner is refused: {:?}",
            other.as_ref().err()
        ),
    }
    assert_eq!(gateway.log(), [IMPLEMENT, REVIEW]);
    let last = world.record_history().into_iter().next().unwrap();
    assert_eq!(
        lease_history(std::slice::from_ref(&last)),
        vec![(
            2,
            "successor".to_string(),
            last["leases"][0]["expires_at_ms"].as_u64().unwrap()
        )],
        "the record holds the successor's lease and no later epoch"
    );
    assert!(
        !holds_output(&last, IMPLEMENT_ACCEPTANCE),
        "the superseded owner writes no evaluation"
    );
    assert_eq!(
        envelope_of(&last, "verify", 1, SUPERSEDED)["settlement"],
        Value::Null,
        "the superseded owner does not settle its envelope; a successor settles it as unknown"
    );
}

#[test]
fn a_renewal_that_conflicts_stops_the_run_before_its_next_paid_request_or_output() {
    let world = World::new();
    let attempt = world.attempt("contended");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: CONTENDED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let ran = go(run.paced(Pace::Contend, SHORT_TERM_MS, metered(&gateway, 1, None)));
    assert!(
        matches!(&ran, Err(RunError::Moved { .. })),
        "the renewal conflict stops the run: {:?}",
        ran.as_ref().err()
    );
    assert_eq!(
        gateway.log(),
        [IMPLEMENT],
        "the review is not paid for after the renewal conflict"
    );
    assert_eq!(
        world.calls().reviews,
        1,
        "the review is stopped while it waits, before it can go on"
    );
    let last = world.record_history().into_iter().next().unwrap();
    assert!(
        !holds_output(&last, IMPLEMENT_ACCEPTANCE),
        "the run writes no evaluation after the renewal conflict"
    );
    assert_eq!(
        last["leases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|lease| lease["epoch"].clone())
            .collect::<Vec<_>>(),
        vec![json!(1)]
    );
}

#[test]
fn one_synchronous_step_longer_than_the_lease_term_keeps_the_admitted_epoch() {
    let world = World::new();
    let attempt = world.attempt("midstep");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: MIDSTEP,
        gateway: &gateway,
        clock: &clock,
        turns: 2,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let within = Within {
        midstep: Midstep::Outlast,
        clock: clock.clone(),
        remote: world.remote.clone(),
        other: world.attempt("midstep-other"),
    };
    let ran = go(run.paced(Pace::Steady, SHORT_TERM_MS, midstep(&gateway, within)));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    let step = SHORT_TERM_MS * 3 / 5;
    assert_eq!(clock.now_ms() - started, 2 * step);
    assert!(
        2 * step > SHORT_TERM_MS,
        "the one step outlasts the lease term"
    );
    assert_eq!(
        gateway.log(),
        [IMPLEMENT, IMPLEMENT, REVIEW],
        "the second request of the step is paid after the first term ended"
    );
    let history: Vec<Value> = world.record_history().into_iter().rev().collect();
    let leases: Vec<(u64, String, u64)> = lease_history(&history)
        .into_iter()
        .map(|(epoch, owner, expires)| (epoch, owner, expires - started))
        .collect();
    assert_eq!(
        leases,
        vec![
            (1, "resume".to_string(), SHORT_TERM_MS),
            (1, "resume".to_string(), step + SHORT_TERM_MS),
            (1, "resume".to_string(), 2 * step + SHORT_TERM_MS),
            (1, "resume".to_string(), 2 * step),
        ],
        "the lease is renewed while the step runs, and the run releases it at its admitted epoch"
    );
    let last = history.last().unwrap();
    assert_eq!(
        envelope_of(last, "run", 1, MIDSTEP)["settlement"],
        charged(2)
    );
    assert!(holds_output(last, IMPLEMENT_ACCEPTANCE));
}

#[test]
fn a_renewal_conflict_inside_a_synchronous_step_stops_its_next_paid_request_and_write() {
    let world = World::new();
    let attempt = world.attempt("midstep-contended");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: MIDSTEP_CONTENDED,
        gateway: &gateway,
        clock: &clock,
        turns: 2,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let within = Within {
        midstep: Midstep::Contend,
        clock: clock.clone(),
        remote: world.remote.clone(),
        other: world.attempt("midstep-toucher"),
    };
    let ran = go(run.paced(Pace::Steady, SHORT_TERM_MS, midstep(&gateway, within)));
    assert!(
        matches!(&ran, Err(RunError::Moved { .. })),
        "the renewal conflict stops the run: {:?}",
        ran.as_ref().err()
    );
    assert_eq!(
        gateway.log(),
        [IMPLEMENT],
        "the step's request after the renewal conflict is not paid"
    );
    let last = world.record_history().into_iter().next().unwrap();
    assert!(
        !holds_output(&last, "implement"),
        "the run writes no output after the renewal conflict"
    );
    assert_eq!(
        last["leases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|lease| lease["epoch"].clone())
            .collect::<Vec<_>>(),
        vec![json!(1)]
    );
}

#[test]
fn a_renewal_that_conflicts_at_a_claim_stops_the_run_before_it_claims() {
    let world = World::new();
    let attempt = world.attempt("claim-contended");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: CLAIM_CONTENDED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let mut order = run.paced(
        Pace::TouchBeforeClaim,
        SHORT_TERM_MS,
        metered(&gateway, 1, None),
    );
    order.tail = vec![("publish", DeliveryClass::Claimed, TOUCHING)];
    order.declared = vec![TOUCHING];
    let ran = go(order);
    assert!(
        matches!(&ran, Err(RunError::Moved { .. })),
        "the renewal before the claim conflicts and stops the run: {:?}",
        ran.as_ref().err()
    );
    assert_eq!(gateway.log(), [IMPLEMENT, REVIEW]);
    let last = world.record_history().into_iter().next().unwrap();
    assert_eq!(
        last["claims"],
        json!([]),
        "the run claims nothing after the renewal conflict"
    );
    assert_eq!(
        last["leases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|lease| lease["epoch"].clone())
            .collect::<Vec<_>>(),
        vec![json!(1)]
    );
}

struct Pacing {
    gateway: Gateway,
    within: Within,
}

async fn paid(account: &RequestAccount, gateway: &Gateway, turn: u32) -> Result<(), String> {
    let request = MockCompletionModel::new([])
        .completion_request(format!("{IMPLEMENT} paced {turn}"))
        .max_tokens(64)
        .build();
    account
        .model(gateway.clone())
        .completion(request)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[async_trait]
impl Drafter for Pacing {
    fn debits_account(&self) -> bool {
        true
    }

    async fn draft(&self, draft: &Drafted<'_>) -> Result<Value, String> {
        let account = draft
            .account
            .ok_or_else(|| "the developer received no account".to_string())?;
        paid(account, &self.gateway, 0).await?;
        self.within.outlast_async(Some(account)).await?;
        paid(account, &self.gateway, 1).await?;
        serde_json::to_value(Draft {
            answer: ANSWER.to_string(),
        })
        .map_err(|error| error.to_string())
    }
}

fn epochs_of(record: &Value) -> Vec<Value> {
    record["leases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|lease| lease["epoch"].clone())
        .collect()
}

fn relative(history: &[Value], started: u64) -> Vec<(u64, String, u64)> {
    lease_history(history)
        .into_iter()
        .map(|(epoch, owner, expires)| (epoch, owner, expires - started))
        .collect()
}

fn renewed_once_and_released(step: u64) -> Vec<(u64, String, u64)> {
    vec![
        (1, "resume".to_string(), SHORT_TERM_MS),
        (1, "resume".to_string(), step + SHORT_TERM_MS),
        (1, "resume".to_string(), 2 * step + SHORT_TERM_MS),
        (1, "resume".to_string(), 2 * step),
    ]
}

fn short_run<'a>(
    world: &'a World,
    attempt: &'a Attempt,
    requirement: &'a str,
    gateway: &'a Gateway,
    clock: &'a Arc<StepClock>,
) -> Run<'a> {
    Run {
        world,
        attempt,
        requirement,
        gateway,
        clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    }
}

#[test]
fn a_developer_longer_than_the_lease_term_keeps_the_admitted_epoch() {
    let world = World::new();
    let attempt = world.attempt("developed-long");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = short_run(&world, &attempt, DEVELOPED_LONG, &gateway, &clock);
    let drafter = Pacing {
        gateway: gateway.clone(),
        within: Within {
            midstep: Midstep::Outlast,
            clock: clock.clone(),
            remote: world.remote.clone(),
            other: world.attempt("developed-long-other"),
        },
    };
    let ran = go_with(
        run.paced(Pace::Steady, SHORT_TERM_MS, metered(&gateway, 1, None)),
        demanding,
        Some(&drafter),
    );
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    let step = SHORT_TERM_MS * 3 / 5;
    assert_eq!(clock.now_ms() - started, 2 * step);
    assert!(2 * step > SHORT_TERM_MS, "the developer outlasts the term");
    assert_eq!(gateway.log(), [IMPLEMENT, IMPLEMENT, REVIEW]);
    let history: Vec<Value> = world.record_history().into_iter().rev().collect();
    assert_eq!(
        relative(&history, started),
        renewed_once_and_released(step),
        "the developer keeps the one lease it was admitted at"
    );
    assert!(holds_output(history.last().unwrap(), IMPLEMENT_ACCEPTANCE));
}

#[test]
fn a_renewal_conflict_while_the_developer_runs_stops_its_next_paid_request_and_write() {
    let world = World::new();
    let attempt = world.attempt("developed-contended");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = short_run(&world, &attempt, DEVELOPED_CONTENDED, &gateway, &clock);
    let drafter = Pacing {
        gateway: gateway.clone(),
        within: Within {
            midstep: Midstep::Contend,
            clock: clock.clone(),
            remote: world.remote.clone(),
            other: world.attempt("developed-toucher"),
        },
    };
    let ran = go_with(
        run.paced(Pace::Steady, SHORT_TERM_MS, metered(&gateway, 1, None)),
        demanding,
        Some(&drafter),
    );
    assert!(
        matches!(&ran, Err(RunError::Moved { .. })),
        "the renewal conflict stops the developer: {:?}",
        ran.as_ref().err()
    );
    assert_eq!(gateway.log(), [IMPLEMENT]);
    let last = world.record_history().into_iter().next().unwrap();
    assert!(!holds_output(&last, "implement"));
    assert_eq!(epochs_of(&last), vec![json!(1)]);
}

#[test]
fn a_convergent_tail_effect_longer_than_the_lease_term_keeps_the_admitted_epoch() {
    let world = World::new();
    let attempt = world.attempt("effect-long");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = short_run(&world, &attempt, EFFECT_LONG, &gateway, &clock);
    let mut order = run.paced(
        Pace::OutlastEffect,
        SHORT_TERM_MS,
        metered(&gateway, 1, None),
    );
    order.tail = vec![("publish", DeliveryClass::Convergent, PUBLISH)];
    order.declared = vec![PUBLISH];
    let ran = go(order);
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    let step = SHORT_TERM_MS * 3 / 5;
    assert_eq!(clock.now_ms() - started, 2 * step);
    assert_eq!(world.calls().publish, 1, "the effect applied once");
    let history: Vec<Value> = world.record_history().into_iter().rev().collect();
    assert_eq!(
        relative(&history, started),
        renewed_once_and_released(step),
        "the tail effect keeps the one lease the run was admitted at"
    );
    assert!(holds_output(history.last().unwrap(), "implement/publish"));
}

#[test]
fn a_renewal_conflict_while_a_convergent_tail_effect_runs_stops_it_before_it_applies() {
    let world = World::new();
    let attempt = world.attempt("effect-contended");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = short_run(&world, &attempt, EFFECT_CONTENDED, &gateway, &clock);
    let mut order = run.paced(
        Pace::ContendEffect,
        SHORT_TERM_MS,
        metered(&gateway, 1, None),
    );
    order.tail = vec![("publish", DeliveryClass::Convergent, PUBLISH)];
    order.declared = vec![PUBLISH];
    let ran = go(order);
    assert!(
        matches!(&ran, Err(RunError::Moved { .. })),
        "the renewal conflict stops the tail effect: {:?}",
        ran.as_ref().err()
    );
    assert_eq!(world.calls().publish, 0, "the effect never applied");
    let last = world.record_history().into_iter().next().unwrap();
    assert!(!holds_output(&last, "implement/publish"));
    assert_eq!(epochs_of(&last), vec![json!(1)]);
}

#[test]
fn a_lapse_the_renewal_sees_during_the_review_is_recorded_and_the_review_goes_on() {
    let world = World::new();
    let attempt = world.attempt("lingered");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = short_run(&world, &attempt, LINGERED, &gateway, &clock);
    let ran = go(run.paced(
        Pace::LapseAndLinger,
        SHORT_TERM_MS,
        metered(&gateway, 1, None),
    ));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(
        ran.as_ref().unwrap().lapses,
        vec![Lapse {
            epoch: 1,
            expires_at_ms: started + SHORT_TERM_MS,
            observed_at_ms: started + 2 * SHORT_TERM_MS,
        }]
    );
    assert_eq!(gateway.log(), [IMPLEMENT, REVIEW]);
    let last = world.record_history().into_iter().next().unwrap();
    assert!(holds_output(&last, IMPLEMENT_ACCEPTANCE));
    assert_eq!(epochs_of(&last), vec![json!(2)]);
}

struct Lapsing {
    gateway: Gateway,
    clock: Arc<StepClock>,
}

impl PureStep for Lapsing {
    type Input = Brief;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements("the draft answers the brief")
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Metered {
            gateway: self.gateway.clone(),
            turns: 0,
            sabotage: None,
            linger: None,
            within: None,
        }
        .producer()
    }

    fn run(&self, _input: Brief) -> Result<Draft, StepFailure> {
        Err(StepFailure(
            "the step runs only with an account".to_string(),
        ))
    }

    fn run_given(&self, input: Brief, given: &Given<'_>) -> Result<Draft, StepFailure> {
        let Some(account) = given.account() else {
            return self.run(input);
        };
        blocking_paid(account, &self.gateway, 0)?;
        self.clock.advance(2 * SHORT_TERM_MS);
        Ok(Draft { answer: input.text })
    }
}

struct Following {
    gateway: Gateway,
    clock: Arc<StepClock>,
}

impl PureStep for Following {
    type Input = Draft;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements("the draft is checked again")
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Metered {
            gateway: self.gateway.clone(),
            turns: 0,
            sabotage: None,
            linger: None,
            within: None,
        }
        .producer()
    }

    fn run(&self, _input: Draft) -> Result<Draft, StepFailure> {
        Err(StepFailure(
            "the step runs only with an account".to_string(),
        ))
    }

    fn run_given(&self, input: Draft, given: &Given<'_>) -> Result<Draft, StepFailure> {
        let Some(account) = given.account() else {
            return self.run(input);
        };
        self.clock.advance(SHORT_TERM_MS * 3 / 5);
        let started = std::time::Instant::now();
        while started.elapsed() < RENEWAL_PATIENCE && !account.is_cancelled() {
            std::thread::sleep(Duration::from_millis(10));
        }
        blocking_paid(account, &self.gateway, 1)?;
        Ok(input)
    }
}

fn blocking_paid(
    account: &RequestAccount,
    gateway: &Gateway,
    turn: u32,
) -> Result<(), StepFailure> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(paid(account, gateway, turn))
            })
            .join()
            .unwrap()
    })
    .map_err(StepFailure)
}

#[test]
fn an_account_of_a_lapsed_epoch_is_cancelled_when_the_new_epoch_renews() {
    let world = World::new();
    let attempt = world.attempt("foreign-account");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = short_run(&world, &attempt, FOREIGN_ACCOUNT, &gateway, &clock);
    let flow = step(
        "implement",
        Lapsing {
            gateway: gateway.clone(),
            clock: clock.clone(),
        },
    )
    .and_then(|flow| {
        flow.then(
            "follow",
            Following {
                gateway: gateway.clone(),
                clock: clock.clone(),
            },
        )
    })
    .map(|flow| Plan::new(brief(), flow).erase());
    let ran = go(run.paced(Pace::Steady, SHORT_TERM_MS, flow));
    let failure = match &ran {
        Err(RunError::Step(PlanError::Step { failure, .. })) => failure.0.clone(),
        other => panic!(
            "the second step's request is refused: {:?}",
            other.as_ref().err()
        ),
    };
    assert!(
        failure.contains("is cancelled, so the request was not sent"),
        "the account of epoch 1 is cancelled when epoch 2 renews: {failure}"
    );
    assert_eq!(gateway.log(), [IMPLEMENT]);
    let history: Vec<Value> = world.record_history().into_iter().rev().collect();
    let epoch_two: Vec<u64> = lease_history(&history)
        .into_iter()
        .filter(|(epoch, _, _)| *epoch == 2)
        .map(|(_, _, expires)| expires)
        .collect();
    assert!(
        epoch_two.len() >= 2,
        "the run re-acquired at epoch 2 and then renewed it: {epoch_two:?}"
    );
}

fn record_revision(remote: &Path) -> String {
    let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work_key().as_str());
    git(remote, &["rev-parse", &record_ref])
}

fn claim_phases(remote: &Path) -> Vec<Value> {
    let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work_key().as_str());
    let shown = Command::new("git")
        .current_dir(remote)
        .args(["show", &format!("{record_ref}:record.json")])
        .output()
        .unwrap();
    serde_json::from_slice::<Value>(&shown.stdout)
        .ok()
        .and_then(|record| record["claims"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .map(|claim| claim["phase"].clone())
        .collect()
}

fn claimed_order<'a>(run: &'a Run<'a>, pace: Pace) -> Order<'a> {
    let mut order = run.paced(pace, SHORT_TERM_MS, metered(run.gateway, 1, None));
    order.tail = vec![("publish", DeliveryClass::Claimed, CLAIMED)];
    order.declared = vec![CLAIMED];
    order
}

#[test]
fn a_claimed_delivery_longer_than_the_lease_term_keeps_the_admitted_epoch() {
    let world = World::new();
    let attempt = world.attempt("claim-long");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = short_run(&world, &attempt, CLAIM_LONG, &gateway, &clock);
    let ran = go(claimed_order(&run, Pace::SlowClaim));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    let ran = ran.unwrap();
    assert_eq!(
        ran.suspended, None,
        "the slow delivery was renewed and delivered"
    );
    let step = SHORT_TERM_MS * 3 / 5;
    assert_eq!(clock.now_ms() - started, 2 * step);
    let history: Vec<Value> = world.record_history().into_iter().rev().collect();
    assert_eq!(
        relative(&history, started),
        renewed_once_and_released(step),
        "the claimed delivery keeps the one lease the run was admitted at"
    );
    assert_eq!(claim_phases(&world.remote), vec![json!("committed")]);
}

#[test]
fn a_hung_claimed_delivery_lets_the_lease_lapse_after_its_bound_and_a_recovery_takes_over() {
    let world = World::new();
    let hung_attempt = world.attempt("claim-hung");
    let recovery_attempt = world.attempt("claim-recovery");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let step = SHORT_TERM_MS * 3 / 5;
    std::thread::scope(|threads| {
        let _release = Released(release_of(&world));
        let hung = threads.spawn(|| {
            let run = short_run(&world, &hung_attempt, CLAIM_HUNG, &gateway, &clock);
            go(claimed_order(&run, Pace::HungClaim))
        });
        let patience = std::time::Instant::now();
        while !release_of(&world).with_extension("dispatching").exists() {
            assert!(
                patience.elapsed() < PATIENT,
                "the hung run never dispatched"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(claim_phases(&world.remote), vec![json!("applying")]);
        clock.advance(step);
        let renewed = std::time::Instant::now();
        while !lease_expiries(&world.remote)
            .iter()
            .any(|expiry| *expiry == started + step + SHORT_TERM_MS)
        {
            assert!(
                renewed.elapsed() < RENEWAL_PATIENCE,
                "the dispatch was not renewed inside its bound: {:?}",
                lease_expiries(&world.remote)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        clock.advance(step);
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(
            lease_expiries(&world.remote),
            vec![started + step + SHORT_TERM_MS],
            "past the bound of one term from the dispatch, the hung run renews no more"
        );
        clock.advance(step);
        let run = short_run(&world, &recovery_attempt, CLAIM_HUNG, &gateway, &clock);
        let recovered = go(claimed_order(&run, Pace::Steady));
        assert_eq!(outcome(&recovered), "ran", "{:?}", recovered.as_ref().err());
        let suspension = recovered.unwrap().suspended.expect("the recovery suspends");
        assert_eq!(suspension.reason, "unresolved_effect");
        let last = world.record_history().into_iter().next().unwrap();
        assert_eq!(
            epochs_of(&last),
            vec![json!(2)],
            "the recovery took epoch 2"
        );
        assert_eq!(claim_phases(&world.remote), vec![json!("unknown")]);
        let before_release = record_revision(&world.remote);
        std::fs::write(release_of(&world), "release").unwrap();
        let hung = hung.join().unwrap();
        assert_eq!(
            record_revision(&world.remote),
            before_release,
            "the released hung run writes nothing under the successor: {:?}",
            hung.as_ref().err()
        );
        assert_eq!(
            hung.ok().map(|ran| ran
                .lapses
                .iter()
                .map(|lapse| lapse.epoch)
                .collect::<Vec<_>>()),
            Some(vec![1]),
            "the hung run records its own lapse"
        );
    });
}

#[test]
fn a_run_dropped_while_its_renewal_is_in_flight_leaves_no_write_behind() {
    let world = World::new();
    let attempt = world.attempt("abandoned");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = short_run(&world, &attempt, ABANDONED_RUN, &gateway, &clock);
    let ran = go(run.paced(
        Pace::AbandonInRenewal,
        SHORT_TERM_MS,
        metered(&gateway, 1, None),
    ));
    assert!(
        matches!(&ran, Err(RunError::Renewal(reason)) if reason == ABANDONED),
        "{:?}",
        ran.as_ref().err()
    );
    let at_drop = (
        record_revision(&world.remote),
        lease_expiries(&world.remote),
    );
    std::thread::sleep(AFTER_DROP);
    let later = (
        record_revision(&world.remote),
        lease_expiries(&world.remote),
    );
    assert_eq!(
        at_drop, later,
        "no renewal of the dropped run lands after the drop returned"
    );
    assert_eq!(
        at_drop.1,
        vec![started + SHORT_TERM_MS * 3 / 5 + SHORT_TERM_MS],
        "the renewal in flight at the drop landed before the drop returned"
    );
}

#[test]
fn a_claim_renews_a_lease_that_is_due_before_it_writes_the_claim() {
    let world = World::new();
    let attempt = world.attempt("claim-proposed");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = short_run(&world, &attempt, CLAIM_PROPOSED, &gateway, &clock);
    let ran = go(claimed_order(&run, Pace::SlowProposal));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    let history: Vec<Value> = world.record_history().into_iter().rev().collect();
    let first_claim = history
        .iter()
        .find(|record| {
            record["claims"]
                .as_array()
                .is_some_and(|claims| !claims.is_empty())
        })
        .expect("the run claims the delivery");
    assert_eq!(
        lease_expiries_of(first_claim)
            .iter()
            .map(|expiry| expiry - started)
            .collect::<Vec<_>>(),
        vec![SHORT_TERM_MS * 3 / 5 + SHORT_TERM_MS],
        "the claim renewed the lease before it wrote the claim"
    );
    assert_eq!(epochs_of(history.last().unwrap()), vec![json!(1)]);
}

fn lease_expiries_of(record: &Value) -> Vec<u64> {
    record["leases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|lease| lease["expires_at_ms"].as_u64())
        .collect()
}

#[test]
fn the_settle_after_a_dispatch_carries_a_lease_renewed_when_the_dispatch_ended_due() {
    let world = World::new();
    let attempt = world.attempt("claim-late");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = short_run(&world, &attempt, CLAIM_LATE, &gateway, &clock);
    let ran = go(claimed_order(&run, Pace::LateDispatch));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(ran.unwrap().suspended, None);
    let history: Vec<Value> = world.record_history().into_iter().rev().collect();
    let settled = history
        .iter()
        .find(|record| {
            record["claims"]
                .as_array()
                .is_some_and(|claims| claims.iter().any(|claim| claim["phase"] == "committed"))
        })
        .expect("the run settles the claim");
    assert_eq!(
        lease_expiries_of(settled)
            .iter()
            .map(|expiry| expiry - started)
            .collect::<Vec<_>>(),
        vec![SHORT_TERM_MS * 3 / 5 + SHORT_TERM_MS],
        "the record that settles the claim carries the lease renewed after the dispatch"
    );
    assert_eq!(epochs_of(history.last().unwrap()), vec![json!(1)]);
}

#[test]
fn a_lease_that_lapses_outside_a_renewal_phase_is_recorded_when_the_run_admits_again() {
    let world = World::new();
    let attempt = world.attempt("lapsed-in-build");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = short_run(&world, &attempt, LAPSED_IN_BUILD, &gateway, &clock);
    let mut order = run.paced(
        Pace::LapseInBuild,
        SHORT_TERM_MS,
        metered(&gateway, 1, None),
    );
    order.tail = vec![("publish", DeliveryClass::Convergent, PUBLISH)];
    order.declared = vec![PUBLISH];
    let ran = go(order);
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(
        ran.unwrap().lapses,
        vec![Lapse {
            epoch: 1,
            expires_at_ms: started + SHORT_TERM_MS,
            observed_at_ms: started + 2 * SHORT_TERM_MS,
        }],
        "the lapse is recorded when the run re-acquires the lease"
    );
    let last = world.record_history().into_iter().next().unwrap();
    assert_eq!(epochs_of(&last), vec![json!(2)]);
}

fn settled_claims(remote: &Path) -> Vec<Value> {
    let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work_key().as_str());
    let shown = Command::new("git")
        .current_dir(remote)
        .args(["show", &format!("{record_ref}:record.json")])
        .output()
        .unwrap();
    serde_json::from_slice::<Value>(&shown.stdout)
        .ok()
        .and_then(|record| record["claims"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .map(|claim| json!({"phase": claim["phase"], "epoch": claim["epoch"], "receipt": claim["receipt"]}))
        .collect()
}

fn assert_settled_and_stopped(world: &World, started: u64) {
    assert_eq!(
        settled_claims(&world.remote),
        vec![json!({"phase": "committed", "epoch": 1, "receipt": "accepted"})],
        "the settle records the delivered outcome under the claim's epoch"
    );
    let last = world.record_history().into_iter().next().unwrap();
    assert!(
        !holds_output(&last, "implement/publish"),
        "the run writes no tail output after the failed renewal"
    );
    assert_eq!(
        lease_expiries_of(&last)
            .iter()
            .map(|expiry| expiry - started)
            .collect::<Vec<_>>(),
        vec![SHORT_TERM_MS],
        "the lease was not renewed"
    );
}

#[test]
fn a_renewal_that_conflicts_before_the_settle_still_settles_and_stops_the_run() {
    let world = World::new();
    let attempt = world.attempt("settle-contended");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = short_run(&world, &attempt, SETTLE_CONTENDED, &gateway, &clock);
    let ran = go(claimed_order(&run, Pace::RefreshConflicts));
    assert!(
        matches!(&ran, Err(RunError::Moved { .. })),
        "the conflict before the settle stops the run: {:?}",
        ran.as_ref().err()
    );
    assert_settled_and_stopped(&world, started);
}

#[test]
fn a_renewal_that_fails_before_the_settle_still_settles_and_stops_the_run() {
    let world = World::new();
    let attempt = world.attempt("settle-unrenewed");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let started = clock.now_ms();
    let run = short_run(&world, &attempt, SETTLE_UNRENEWED, &gateway, &clock);
    let ran = go(claimed_order(&run, Pace::RefreshFails));
    let source = match &ran {
        Err(RunError::Claim { source, .. }) => source.to_string(),
        other => panic!(
            "the failed renewal before the settle stops the run: {:?}",
            other.as_ref().err()
        ),
    };
    assert!(
        source.contains("git"),
        "the run returns the renewal's git failure: {source}"
    );
    assert_settled_and_stopped(&world, started);
}

const FANNED: &str = "answer the brief through a fan-out of variants";

#[test]
fn a_capability_fan_out_through_the_runner_retains_each_slot_and_a_restart_reuses_them() {
    let world = World::new();
    let first = world.attempt("fanned-first");
    let restart = world.attempt("fanned-restart");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let lanes = world.logs.join("lanes.log");
    let run = |attempt| Run {
        world: &world,
        attempt,
        requirement: FANNED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let (first_run, restart_run) = (run(&first), run(&restart));
    let plan = || spread(&lanes, &["good", "fine"], None);
    let ran = go(first_run.paced(Pace::Steady, TERM_MS, plan()));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    let after_first = slot_states(&world, FANNED);
    assert_eq!(
        after_first,
        json!([["variants/0", "accepted", 1], ["variants/1", "accepted", 1]]),
        "each lane of the capability's own fan-out is a recorded slot"
    );
    assert_eq!(lines(&lanes), 2);

    let rerun = go(restart_run.paced(Pace::Steady, TERM_MS, plan()));
    assert_eq!(outcome(&rerun), "ran", "{:?}", rerun.as_ref().err());
    assert_eq!(lines(&lanes), 2, "the restart reuses both settled slots");
    assert_eq!(slot_states(&world, FANNED), after_first);
}

const FANNED_BY_POLICY: &str = "answer the brief from two of three variants";
const FANNED_STRICTLY: &str = "answer the brief from all three variants";

#[test]
fn a_join_policy_through_the_runner_keeps_a_rejected_sibling_out_and_reuses_every_settled_slot() {
    let world = World::new();
    let first = world.attempt("policy-first");
    let restart = world.attempt("policy-restart");
    let strict = world.attempt("policy-strict");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let lanes = world.logs.join("lanes.log");
    let run = |attempt, requirement| Run {
        world: &world,
        attempt,
        requirement,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let two = JoinPolicy::new(2, Partial::Sufficient, Selection::Every).unwrap();
    let three = JoinPolicy::new(3, Partial::Sufficient, Selection::Every).unwrap();
    let variants = ["good", "bad", "fine"];
    let (first_run, restart_run, strict_run) = (
        run(&first, FANNED_BY_POLICY),
        run(&restart, FANNED_BY_POLICY),
        run(&strict, FANNED_STRICTLY),
    );

    let ran = go(first_run.paced(Pace::Steady, TERM_MS, spread(&lanes, &variants, Some(two))));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(
        output_of(&ran, &first, "join"),
        json!({"answer": ANSWER, "from": "good | fine"})
    );
    let settled = slot_states(&world, FANNED_BY_POLICY);
    assert_eq!(
        settled,
        json!([
            ["variants/0", "accepted", 1],
            ["variants/1", "rejected", 1],
            ["variants/2", "accepted", 1]
        ])
    );
    assert_eq!(lines(&lanes), 3);

    let rerun = go(restart_run.paced(Pace::Steady, TERM_MS, spread(&lanes, &variants, Some(two))));
    assert_eq!(outcome(&rerun), "ran", "{:?}", rerun.as_ref().err());
    assert_eq!(
        lines(&lanes),
        3,
        "no settled slot runs again, the rejected one included"
    );
    assert_eq!(slot_states(&world, FANNED_BY_POLICY), settled);

    let refused = go(strict_run.paced(
        Pace::Steady,
        TERM_MS,
        spread(&lanes, &variants, Some(three)),
    ));
    match &refused {
        Err(RunError::FanOutUnreachable {
            required,
            accepted,
            rejected,
            ..
        }) => assert_eq!(
            (*required, *accepted, rejected.clone()),
            (3, 2, vec!["variants/1".to_string()])
        ),
        other => panic!("a join that three successes cannot reach is refused: {other:?}"),
    }
    assert_eq!(
        slot_states(&world, FANNED_STRICTLY),
        json!([
            ["variants/0", "accepted", 1],
            ["variants/1", "rejected", 1],
            ["variants/2", "accepted", 1]
        ]),
        "the refused join still retains every slot it settled"
    );
}

fn output_of(ran: &Result<Ran, RunError>, attempt: &Attempt, node: &str) -> Value {
    let binding = ran
        .as_ref()
        .unwrap()
        .outputs
        .iter()
        .find(|output| output.key.node.as_str() == node)
        .cloned()
        .unwrap();
    let json = binding
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == ArtifactKind::Json)
        .unwrap();
    serde_json::from_slice(&git_bytes(
        &attempt.clone,
        &["cat-file", "blob", json.object.as_str()],
    ))
    .unwrap()
}

fn slot_states(world: &World, requirement: &str) -> Value {
    let current = generation(requirement);
    let record = world.record_history().into_iter().next().unwrap();
    let mut states: Vec<Value> = record["slots"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| serde_json::to_value(current.0).unwrap() == entry["key"]["generation"])
        .map(|entry| {
            let state = entry["outcome"]
                .as_object()
                .and_then(|outcome| outcome.keys().next().cloned())
                .unwrap_or_default();
            json!([entry["key"]["node"], state, entry["epoch"]])
        })
        .collect();
    states.sort_by_key(|state| state[0].as_str().unwrap_or_default().to_string());
    json!(states)
}

fn spread(
    log: &Path,
    variants: &[&'static str],
    policy: Option<JoinPolicy>,
) -> Result<Plan<Value>, PlanError> {
    let lanes = fan_out(
        "variants",
        3,
        step(
            "attempt",
            Attempted {
                log: log.to_path_buf(),
            },
        )?,
    )?;
    let lanes = match policy {
        Some(policy) => lanes.join_with("join", policy, Gather)?,
        None => lanes.join("join", Gather)?,
    };
    let flow = step(
        "spread",
        Spread {
            variants: variants.iter().map(|variant| variant.to_string()).collect(),
        },
    )?
    .sequence(lanes)?;
    Ok(Plan::new(brief(), flow).erase())
}

struct Spread {
    variants: Vec<String>,
}

impl PureStep for Spread {
    type Input = Brief;
    type Output = Vec<String>;

    fn requirements(&self) -> ContractRequirements {
        requirements(&format!(
            "the brief spreads into the variants {}",
            self.variants.join(", ")
        ))
    }

    fn run(&self, _input: Brief) -> Result<Vec<String>, StepFailure> {
        Ok(self.variants.clone())
    }
}

struct Attempted {
    log: PathBuf,
}

impl PureStep for Attempted {
    type Input = String;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements("the variant is attempted")
    }

    fn run(&self, variant: String) -> Result<Draft, StepFailure> {
        use std::io::Write;
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .map_err(|error| StepFailure(error.to_string()))?;
        writeln!(log, "{variant}").map_err(|error| StepFailure(error.to_string()))?;
        match variant.as_str() {
            "bad" => Err(StepFailure(format!(
                "the variant `{variant}` failed its check"
            ))),
            _ => Ok(Draft { answer: variant }),
        }
    }
}

struct Gather;

impl PureStep for Gather {
    type Input = Vec<Draft>;
    type Output = Derived;

    fn requirements(&self) -> ContractRequirements {
        requirements("the accepted variants gather into one answer")
    }

    fn run(&self, input: Vec<Draft>) -> Result<Derived, StepFailure> {
        Ok(Derived {
            answer: ANSWER.to_string(),
            from: input
                .into_iter()
                .map(|draft| draft.answer)
                .collect::<Vec<_>>()
                .join(" | "),
        })
    }
}

const FANNED_THEN_REMARKED: &str = "answer the brief from variants and remark on the result";

#[test]
fn a_paid_step_after_a_fanned_join_runs_once_and_a_restart_reuses_it() {
    let world = World::new();
    let first = world.attempt("remark-first");
    let restart = world.attempt("remark-restart");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let lanes = world.logs.join("lanes.log");
    let run = |attempt| Run {
        world: &world,
        attempt,
        requirement: FANNED_THEN_REMARKED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let (first_run, restart_run) = (run(&first), run(&restart));
    let plan = || remarked(&lanes, &gateway);
    let ran = go(first_run.paced(Pace::Steady, TERM_MS, plan()));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    let remarks = || {
        gateway
            .log()
            .iter()
            .filter(|entry| entry.as_str() == IMPLEMENT)
            .count()
    };
    assert_eq!(remarks(), 1, "the paid step after the join runs once");
    assert_eq!(
        output_of(&ran, &first, "finish"),
        json!({"answer": ANSWER, "from": "good | fine remarked finished"})
    );
    assert_eq!(lines(&lanes), 2);

    let rerun = go(restart_run.paced(Pace::Steady, TERM_MS, plan()));
    assert_eq!(outcome(&rerun), "ran", "{:?}", rerun.as_ref().err());
    assert_eq!(
        remarks(),
        1,
        "the restart reuses the paid step's accepted output"
    );
    assert_eq!(lines(&lanes), 2, "the restart reuses both settled slots");
}

fn remarked(log: &Path, gateway: &Gateway) -> Result<Plan<Value>, PlanError> {
    let lanes = fan_out(
        "variants",
        3,
        step(
            "attempt",
            Attempted {
                log: log.to_path_buf(),
            },
        )?,
    )?
    .join("join", Gather)?;
    let flow = step(
        "spread",
        Spread {
            variants: vec!["good".to_string(), "fine".to_string()],
        },
    )?
    .sequence(lanes)?
    .then(
        "remark",
        Remark {
            gateway: gateway.clone(),
        },
    )?
    .then("finish", Finish)?;
    Ok(Plan::new(brief(), flow).erase())
}

struct Remark {
    gateway: Gateway,
}

impl PureStep for Remark {
    type Input = Derived;
    type Output = Derived;

    fn requirements(&self) -> ContractRequirements {
        requirements("the gathered answer is remarked on through a paid request")
    }

    fn run(&self, _input: Derived) -> Result<Derived, StepFailure> {
        Err(StepFailure(
            "the remark ran without an account, so it sends no request".to_string(),
        ))
    }

    fn run_given(&self, input: Derived, given: &Given<'_>) -> Result<Derived, StepFailure> {
        let Some(account) = given.account() else {
            return self.run(input);
        };
        let model = account.model(self.gateway.clone());
        let request = MockCompletionModel::new([])
            .completion_request(format!("{IMPLEMENT} {}", input.from))
            .max_tokens(64)
            .build();
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(model.completion(request))
                })
                .join()
                .unwrap()
        })
        .map_err(|error| StepFailure(error.to_string()))?;
        Ok(Derived {
            answer: input.answer,
            from: format!("{} remarked", input.from),
        })
    }
}

const FANNED_BY_AGENT: &str = "answer the brief through lanes that an agent produces";

#[test]
fn a_fan_out_lane_produced_by_an_agent_is_refused_before_any_node_runs() {
    let world = World::new();
    let attempt = world.attempt("produced-lane");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: FANNED_BY_AGENT,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let ran = go(run.paced(Pace::Steady, TERM_MS, produced_lanes(&gateway)));
    match &ran {
        Err(RunError::FanOut(FanOutError::ProducedLane(path))) => {
            assert_eq!(path, "variants/0/attempt")
        }
        other => panic!(
            "a lane an agent produces is refused: {:?}",
            other.as_ref().err()
        ),
    }
    assert!(gateway.log().is_empty(), "{:?}", gateway.log());
    assert_eq!(
        world.record_refs(),
        0,
        "nothing was written before the refusal"
    );
}

fn produced_lanes(gateway: &Gateway) -> Result<Plan<Value>, PlanError> {
    let lanes = fan_out(
        "variants",
        2,
        step(
            "attempt",
            Metered {
                gateway: gateway.clone(),
                turns: 1,
                sabotage: None,
                linger: None,
                within: None,
            },
        )?,
    )?
    .join("join", Gather)?;
    let flow = step("spread", Briefs)?.sequence(lanes)?;
    Ok(Plan::new(brief(), flow).erase())
}

struct Briefs;

impl PureStep for Briefs {
    type Input = Brief;
    type Output = Vec<Brief>;

    fn requirements(&self) -> ContractRequirements {
        requirements("the brief is copied for each lane")
    }

    fn run(&self, input: Brief) -> Result<Vec<Brief>, StepFailure> {
        Ok(vec![
            Brief {
                text: input.text.clone(),
            },
            Brief { text: input.text },
        ])
    }
}

const FANNED_THEN_CHANGED: &str = "answer the brief from variants that change between runs";

#[test]
fn a_changed_lane_outcome_runs_the_join_again() {
    let world = World::new();
    let first = world.attempt("changed-first");
    let second = world.attempt("changed-second");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let lanes = world.logs.join("lanes.log");
    let run = |attempt| Run {
        world: &world,
        attempt,
        requirement: FANNED_THEN_CHANGED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let (first_run, second_run) = (run(&first), run(&second));
    let ran = go(first_run.paced(
        Pace::Steady,
        TERM_MS,
        spread(&lanes, &["good", "fine"], None),
    ));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(
        output_of(&ran, &first, "join"),
        json!({"answer": ANSWER, "from": "good | fine"})
    );
    let changed = go(second_run.paced(
        Pace::Steady,
        TERM_MS,
        spread(&lanes, &["good", "other"], None),
    ));
    assert_eq!(outcome(&changed), "ran", "{:?}", changed.as_ref().err());
    assert_eq!(
        output_of(&changed, &second, "join"),
        json!({"answer": ANSWER, "from": "good | other"}),
        "the join reads the new lane outcomes, not its earlier output"
    );
}

const FANNED_WITH_FACT: &str = "answer the brief from variants that read the issue";

#[test]
fn a_changed_fact_runs_a_settled_lane_that_reads_it_again() {
    let world = World::new();
    let first = world.attempt("fact-first");
    let second = world.attempt("fact-second");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let lanes = world.logs.join("lanes.log");
    let run = |attempt| Run {
        world: &world,
        attempt,
        requirement: FANNED_WITH_FACT,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let (first_run, second_run) = (run(&first), run(&second));
    let ordered = |run, fact| reading_order(run, &lanes, fact);
    let ran = go(ordered(&first_run, issue_at("r1", "the issue asks for 42")));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(lines(&lanes), 2);
    let unchanged = go(ordered(
        &second_run,
        issue_at("r1", "the issue asks for 42"),
    ));
    assert_eq!(outcome(&unchanged), "ran", "{:?}", unchanged.as_ref().err());
    assert_eq!(
        lines(&lanes),
        2,
        "an unchanged fact reuses both settled lanes"
    );
    let third = world.attempt("fact-third");
    let third_run = run(&third);
    let changed = go(ordered(
        &third_run,
        issue_at("r2", "the issue asks for 42 in words"),
    ));
    assert_eq!(outcome(&changed), "ran", "{:?}", changed.as_ref().err());
    assert_eq!(
        lines(&lanes),
        4,
        "a changed fact runs both lanes that read it again"
    );
}

fn reading_order<'a>(run: &'a Run<'a>, log: &Path, fact: FactBinding) -> Order<'a> {
    let mut order = run.paced(Pace::Steady, TERM_MS, reading_lanes(log));
    order.facts = vec![fact];
    order
}

fn reading_lanes(log: &Path) -> Result<Plan<Value>, PlanError> {
    let lanes = fan_out(
        "variants",
        2,
        step(
            "attempt",
            ReadingIssue {
                log: log.to_path_buf(),
            },
        )?,
    )?
    .join("join", Gather)?;
    let flow = step(
        "spread",
        Spread {
            variants: vec!["good".to_string(), "fine".to_string()],
        },
    )?
    .sequence(lanes)?;
    Ok(Plan::new(brief(), flow).erase())
}

struct ReadingIssue {
    log: PathBuf,
}

impl PureStep for ReadingIssue {
    type Input = String;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![ISSUE.to_string()],
            ..requirements("the variant is attempted against the issue")
        }
    }

    fn run(&self, variant: String) -> Result<Draft, StepFailure> {
        Attempted {
            log: self.log.clone(),
        }
        .run(variant)
    }
}

const STUDIED: &str = "answer the brief from the content of the issue";

#[test]
fn an_agent_step_under_an_account_reads_the_issue_content_it_declares() {
    let world = World::new();
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let read = world.logs.join("studied.log");
    let run = |attempt| Run {
        world: &world,
        attempt,
        requirement: STUDIED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let studied = |run: &Run<'_>, observed: &Observed| {
        let mut order = run.paced(Pace::Steady, TERM_MS, studying(&read, true));
        order.facts = vec![observed.binding.clone()];
        go_observing(
            order,
            AgentProfile::current,
            None,
            std::slice::from_ref(observed),
        )
    };
    let first = world.attempt("studied-first");
    let ran = studied(&run(&first), &issue_content("r1", "the issue asks for 42"));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(
        read_lines(&read),
        ["accounted: the issue asks for 42"],
        "the agent step reads the issue under its account"
    );
    let second = world.attempt("studied-second");
    let ran = studied(&run(&second), &issue_content("r1", "the issue asks for 42"));
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(
        read_lines(&read).len(),
        1,
        "an unchanged issue reuses the agent step"
    );
    let third = world.attempt("studied-third");
    let ran = studied(
        &run(&third),
        &issue_content("r2", "the issue asks for 42 in words"),
    );
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(
        read_lines(&read),
        [
            "accounted: the issue asks for 42",
            "accounted: the issue asks for 42 in words"
        ],
        "a changed issue runs the agent step again, and it reads the new content"
    );
}

const REFUSED_READ: &str = "answer the brief from content the agent step may not read";

#[test]
fn an_agent_step_under_an_account_reads_no_undeclared_or_unbound_content() {
    let refused = |declares: bool, tampered: bool| {
        let world = World::new();
        let gateway = Gateway::new();
        let clock = StepClock::now();
        let read = world.logs.join("studied.log");
        let attempt = world.attempt("refused");
        let run = Run {
            world: &world,
            attempt: &attempt,
            requirement: REFUSED_READ,
            gateway: &gateway,
            clock: &clock,
            turns: 1,
            calls: 10,
            review: 1,
            max_calls: 100,
        };
        let observed = issue_content("r1", "the issue asks for 42");
        let mut given = observed.clone();
        if tampered {
            given.content["description"] = json!("the issue asks for 99");
        }
        let mut order = run.paced(Pace::Steady, TERM_MS, studying(&read, declares));
        order.facts = vec![observed.binding.clone()];
        let ran = go_observing(order, AgentProfile::current, None, &[given]);
        (
            outcome(&ran),
            ran.err().map(|error| error.to_string()).unwrap_or_default(),
            read_lines(&read),
        )
    };
    let (undeclared, reason, read) = refused(false, false);
    assert_eq!(undeclared, "step", "{reason}");
    assert!(
        reason.contains("does not declare the fact `tracker/issue`"),
        "{reason}"
    );
    assert!(read.is_empty(), "{read:?}");
    let (tampered, reason, read) = refused(true, true);
    assert_eq!(tampered, "blocked:facts", "{reason}");
    assert!(read.is_empty(), "{read:?}");
}

const QUOTED: &str = "answer the brief from variants that quote the issue";

#[test]
fn a_fan_out_lane_reads_the_content_of_a_declared_fact() {
    let world = World::new();
    let attempt = world.attempt("quoted");
    let gateway = Gateway::new();
    let clock = StepClock::now();
    let run = Run {
        world: &world,
        attempt: &attempt,
        requirement: QUOTED,
        gateway: &gateway,
        clock: &clock,
        turns: 1,
        calls: 10,
        review: 1,
        max_calls: 100,
    };
    let observed = issue_content("r1", "the issue asks for 42");
    let mut order = run.paced(Pace::Steady, TERM_MS, quoting_lanes());
    order.facts = vec![observed.binding.clone()];
    let ran = go_observing(order, AgentProfile::current, None, &[observed]);
    assert_eq!(outcome(&ran), "ran", "{:?}", ran.as_ref().err());
    assert_eq!(
        output_of(&ran, &attempt, "join"),
        json!({
            "answer": ANSWER,
            "from": "good on the issue asks for 42 | fine on the issue asks for 42",
        }),
        "each lane reads the bound content of the issue it declares"
    );
}

fn issue_content(revision: &str, description: &str) -> Observed {
    let content = json!({"description": description});
    Observed {
        binding: FactBinding::observe(ISSUE, revision, &serde_json::to_vec(&content).unwrap())
            .unwrap(),
        content,
        directions: vec![],
    }
}

fn read_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn studying(log: &Path, declares: bool) -> Result<Plan<Value>, PlanError> {
    Ok(Plan::new(
        brief(),
        step(
            "study",
            Studied {
                log: log.to_path_buf(),
                declares,
            },
        )?,
    )
    .erase())
}

struct Studied {
    log: PathBuf,
    declares: bool,
}

impl PureStep for Studied {
    type Input = Brief;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: match self.declares {
                true => vec![ISSUE.to_string()],
                false => vec![],
            },
            ..requirements("the draft answers the brief from the issue")
        }
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: "model".into(),
            reasoning: "medium".into(),
            prompt: "implement from the issue".into(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".into(),
            feedback: "final_gate".into(),
        })
    }

    fn run(&self, _input: Brief) -> Result<Draft, StepFailure> {
        Err(StepFailure(
            "the agent step ran without an account".to_string(),
        ))
    }

    fn run_given(&self, input: Brief, given: &Given<'_>) -> Result<Draft, StepFailure> {
        if given.account().is_none() {
            return self.run(input);
        }
        let issue: Value = given.typed(ISSUE)?;
        let description = issue["description"]
            .as_str()
            .ok_or_else(|| StepFailure("the issue has no description".to_string()))?;
        appended(&self.log, &format!("accounted: {description}"))?;
        Ok(Draft { answer: input.text })
    }
}

fn quoting_lanes() -> Result<Plan<Value>, PlanError> {
    let lanes = fan_out("variants", 2, step("quote", QuotingIssue)?)?.join("join", Gather)?;
    let flow = step(
        "spread",
        Spread {
            variants: vec!["good".to_string(), "fine".to_string()],
        },
    )?
    .sequence(lanes)?;
    Ok(Plan::new(brief(), flow).erase())
}

struct QuotingIssue;

impl PureStep for QuotingIssue {
    type Input = String;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![ISSUE.to_string()],
            ..requirements("the variant quotes the issue")
        }
    }

    fn run(&self, _variant: String) -> Result<Draft, StepFailure> {
        Err(StepFailure("this lane reads its fact".to_string()))
    }

    fn run_given(&self, variant: String, given: &Given<'_>) -> Result<Draft, StepFailure> {
        let issue: Value = given.typed(ISSUE)?;
        let description = issue["description"]
            .as_str()
            .ok_or_else(|| StepFailure("the issue has no description".to_string()))?;
        Ok(Draft {
            answer: format!("{variant} on {description}"),
        })
    }
}

fn appended(log: &Path, line: &str) -> Result<(), StepFailure> {
    use std::io::Write;
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .map_err(|error| StepFailure(error.to_string()))?;
    writeln!(log, "{line}").map_err(|error| StepFailure(error.to_string()))
}
