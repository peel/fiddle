use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use fiddle_runtime::core::{
    BudgetLimits, CapabilityId, DeploymentRule, EffectName, GenerationId, InvocationRef, NodeId,
    RequestKey, Spent, WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::budget::Reservation;
use fiddle_runtime::factory::lease::{acquire, AdmissionLease, Admitted, Clock};
use fiddle_runtime::factory::record::{Amendment, Purpose, RecordHead, WorkRecord};
use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
use fiddle_runtime::factory::reservation::{
    amend, envelope_id, implementation_room, open_account, reserve, settle, EnvelopeRequest,
    EnvelopeUse, Settled,
};
use fiddle_runtime::factory::scheduler::{
    Access, Claim, Envelope, Funding, Gate, Node, NodeState, Outcome, Pool, Pools, Resource,
    ResourceGrant, ResourceKind, Scheduler, SchedulerError, Started,
};
use fiddle_runtime::git::GitCli;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const NAMESPACE: &str = "fiddle/meta";
const PATIENT: Duration = Duration::from_secs(60);
const TERM_MS: u64 = 10_000;
const ACQUIRED_AT: u64 = 1_000;
const DEADLINE: u64 = 1_000_000_000;
const OWNER: &str = "scheduler";
const SUCCESSOR: &str = "successor";
const FAILING: &str = "upstream";
const DEPENDENTS: [&str; 2] = ["downstream", "after-downstream"];
const RACE_ITERATIONS: usize = 200;
const RACE_ROUNDS: usize = 10_000;

#[test]
fn admit_nodes_under_resource_and_provider_limits() {
    let measured = exercise(
        json!({"model_limit":3,"command_limit":2,"provider_limit":1,"claims":["shared-read","shared-read","exclusive-write"]}),
    );
    assert_eq!(measured["reads_overlap"], json!(true));
    assert_eq!(measured["write_overlaps_other_claim"], json!(false));
    assert_eq!(measured["provider_peak"], json!(1));
    assert_eq!(measured["limits_never_exceeded"], json!(true));
    assert_eq!(measured["blocked_or_stale_nodes_started"], json!(0));
}

#[test]
fn each_ceiling_is_reached_and_the_refused_nodes_start_under_a_current_epoch_and_an_open_budget() {
    let measured = exercise(
        json!({"model_limit":3,"command_limit":2,"provider_limit":1,"claims":["shared-read","shared-read","exclusive-write"]}),
    );
    println!("{measured}");
    assert_eq!(measured["model_peak"], json!(3), "{measured}");
    assert_eq!(measured["command_peak"], json!(2), "{measured}");
    assert_eq!(measured["provider_peak"], json!(1), "{measured}");
    assert_eq!(measured["runnable_never_started"], json!([]), "{measured}");
    assert_eq!(
        measured["blocked"],
        json!([
            ["after-downstream", "downstream"],
            ["downstream", "upstream"]
        ]),
        "{measured}"
    );
    assert_eq!(measured["stale_refusal"], json!("stale"), "{measured}");
    assert_eq!(measured["successor_started"], json!(2), "{measured}");
    assert_eq!(
        measured["exhausted_refusal"],
        json!("exhausted"),
        "{measured}"
    );
    assert_eq!(measured["open_budget_started"], json!(2), "{measured}");
}

#[test]
fn a_cancelled_node_releases_its_claims_and_blocks_its_dependents() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S2");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let head = accounted(&authority, &clock, &head, lease.generation());
    let repo = resource(ResourceKind::Workspace, "repo");
    let grant = ResourceGrant::root(
        &[claim(&repo, Access::Write)],
        Pools::default(),
        phase_budget(),
    );
    let scheduler = Scheduler::new(
        grant,
        lease,
        vec![
            node(
                "a-writer",
                &[],
                vec![claim(&repo, Access::Write)],
                Pools::default(),
            ),
            node(
                "b-reader",
                &[],
                vec![claim(&repo, Access::Read)],
                Pools::default(),
            ),
            node("c-dependent", &["a-writer"], vec![], Pools::default()),
        ],
    )
    .unwrap();
    let gate = Gate {
        record: head.record(),
        clock: &clock,
    };

    let first = scheduler.admit(&gate).unwrap();
    assert_eq!(names(&first), vec!["a-writer"]);
    assert_eq!(
        names(&scheduler.admit(&gate).unwrap()),
        Vec::<String>::new()
    );
    drop(first);

    let second = scheduler.admit(&gate).unwrap();
    assert_eq!(names(&second), vec!["b-reader"]);
    let states = scheduler.states();
    assert_eq!(states[&id("a-writer")], NodeState::Cancelled);
    assert_eq!(
        states[&id("c-dependent")],
        NodeState::Blocked { by: id("a-writer") }
    );
    assert_eq!(
        states[&id("b-reader")],
        NodeState::Running { epoch: 1 },
        "{states:?}"
    );
}

#[test]
fn a_child_grant_cannot_exceed_its_parent() {
    let branch = resource(ResourceKind::Branch, "feature/scheduler");
    let workspace = resource(ResourceKind::Workspace, "repo");
    let tracker = resource(ResourceKind::Tracker, "ISP-1");
    let parent = || {
        ResourceGrant::root(
            &[
                claim(&branch, Access::Read),
                claim(&workspace, Access::Write),
            ],
            pools(1, 1, 1),
            spent(2, 200),
        )
    };
    let narrower = parent().child(
        &[
            claim(&branch, Access::Read),
            claim(&workspace, Access::Read),
        ],
        pools(1, 0, 1),
        spent(1, 100),
    );
    assert!(narrower.is_ok(), "{narrower:?}");

    let refused = [
        parent().child(
            &[claim(&branch, Access::Write)],
            pools(0, 0, 0),
            spent(0, 0),
        ),
        parent().child(
            &[claim(&tracker, Access::Read)],
            pools(0, 0, 0),
            spent(0, 0),
        ),
        parent().child(&[], pools(2, 0, 0), spent(0, 0)),
        parent().child(&[], pools(0, 0, 2), spent(0, 0)),
        parent().child(&[], pools(0, 0, 0), spent(3, 0)),
    ]
    .map(|outcome| refusal_of(&outcome));
    assert_eq!(
        refused,
        [
            "claim:read",
            "claim:none",
            "pool:model request",
            "pool:provider",
            "budget"
        ]
    );
}

#[test]
fn sibling_grants_together_stay_within_their_parent() {
    let workspace = resource(ResourceKind::Workspace, "repo");
    let cache = resource(ResourceKind::Cache, "tools");
    let mut parent = ResourceGrant::root(
        &[
            claim(&workspace, Access::Write),
            claim(&cache, Access::Write),
        ],
        pools(1, 1, 0),
        spent(2, 200),
    );
    let first = parent.child(
        &[
            claim(&workspace, Access::Write),
            claim(&cache, Access::Read),
        ],
        pools(1, 0, 0),
        spent(2, 100),
    );
    assert!(first.is_ok(), "{first:?}");
    let siblings = [
        parent.child(&[], pools(0, 0, 0), spent(1, 0)),
        parent.child(&[], pools(0, 0, 0), spent(0, 101)),
        parent.child(
            &[claim(&workspace, Access::Read)],
            pools(0, 0, 0),
            spent(0, 0),
        ),
        parent.child(&[claim(&cache, Access::Write)], pools(0, 0, 0), spent(0, 0)),
        parent.child(&[], pools(1, 0, 0), spent(0, 0)),
        parent.child(
            &[claim(&cache, Access::Read)],
            pools(0, 1, 0),
            spent(0, 100),
        ),
    ]
    .map(|outcome| refusal_of(&outcome));
    assert_eq!(
        siblings,
        [
            "budget",
            "budget",
            "claim:none",
            "claim:read",
            "pool:model request",
            "accepted"
        ]
    );
    assert_eq!(parent.pools(), pools(0, 0, 0));
    assert_eq!(parent.budget(), spent(0, 0));
}

#[test]
fn a_grant_budget_caps_every_node_that_runs_under_it_together() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S5");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let head = accounted(&authority, &clock, &head, lease.generation());
    let scheduler = Scheduler::new(
        ResourceGrant::root(&[], Pools::default(), node_cost()),
        lease,
        vec![
            costing("x", &[], Some(node_cost())),
            costing("y", &[], Some(node_cost())),
        ],
    )
    .unwrap();
    let gate = Gate {
        record: head.record(),
        clock: &clock,
    };
    let first = scheduler.admit(&gate).unwrap();
    assert_eq!(names(&first), vec!["x"]);
    assert_eq!(
        names(&scheduler.admit(&gate).unwrap()),
        Vec::<String>::new()
    );
    for started in first {
        started.finish(Outcome::Succeeded);
    }
    assert_eq!(
        names(&scheduler.admit(&gate).unwrap()),
        Vec::<String>::new()
    );
    assert!(
        matches!(scheduler.states()[&id("y")], NodeState::Exhausted { .. }),
        "{:?}",
        scheduler.states()
    );
}

#[test]
fn a_node_the_grant_can_never_pay_for_is_exhausted_and_blocks_its_dependents() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S8");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let head = accounted(&authority, &clock, &head, lease.generation());
    let scheduler = Scheduler::new(
        ResourceGrant::root(&[], Pools::default(), spent(2, 200)),
        lease,
        vec![
            costing("x", &[], Some(spent(1, 100))),
            costing("y", &[], Some(spent(2, 100))),
            costing("z", &["y"], Some(spent(1, 100))),
        ],
    )
    .unwrap();
    let gate = Gate {
        record: head.record(),
        clock: &clock,
    };
    let started = admitted(&scheduler, &gate);
    assert_eq!(names(&started), vec!["x"]);
    let states = scheduler.states();
    assert_eq!(
        states[&id("y")],
        NodeState::Exhausted {
            left: spent(1, 100),
            needs: spent(2, 100),
        }
    );
    assert_eq!(states[&id("z")], NodeState::Blocked { by: id("y") });
    assert_eq!(states[&id("x")], NodeState::Running { epoch: 1 });
}

#[test]
fn a_dependent_of_a_node_that_fits_its_grant_runs_after_it() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S11");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let head = accounted(&authority, &clock, &head, lease.generation());
    let gate = Gate {
        record: head.record(),
        clock: &clock,
    };
    let cases = [
        (spent(1, 100), spent(1, 100), None),
        (spent(3, 300), spent(2, 200), Some(spent(1, 100))),
    ];
    let traced = cases.map(|(budget, first, second)| {
        let scheduler = Scheduler::new(
            ResourceGrant::root(&[], Pools::default(), budget),
            lease.clone(),
            vec![costing("x", &[], Some(first)), costing("z", &["x"], second)],
        )
        .unwrap();
        let started = admitted(&scheduler, &gate);
        let before = (names(&started), scheduler.states()[&id("z")].clone());
        for started in started {
            started.finish(Outcome::Succeeded);
        }
        let after = names(&admitted(&scheduler, &gate));
        (before, after, scheduler.states()[&id("x")].clone())
    });
    let expected = || {
        (
            (vec!["x".to_string()], NodeState::Waiting),
            vec!["z".to_string()],
            NodeState::Succeeded,
        )
    };
    assert_eq!(traced, [expected(), expected()]);
}

fn admitted(scheduler: &Scheduler, gate: &Gate<'_>) -> Vec<Started> {
    let started = scheduler.admit(gate).unwrap();
    let states = scheduler.states();
    for node in &started {
        assert_eq!(
            states[node.node()],
            NodeState::Running {
                epoch: node.epoch()
            },
            "{states:?}"
        );
    }
    started
}

#[test]
fn a_failed_or_cancelled_node_blocks_its_dependents_as_it_ends() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S12");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let head = accounted(&authority, &clock, &head, lease.generation());
    let gate = Gate {
        record: head.record(),
        clock: &clock,
    };
    let scheduler = Scheduler::new(
        ResourceGrant::root(&[], Pools::default(), phase_budget()),
        lease,
        vec![
            costing("k", &[], Some(node_cost())),
            costing("kd", &["k"], Some(node_cost())),
            costing("x", &[], Some(node_cost())),
            costing("y", &["z"], Some(node_cost())),
            costing("z", &["x"], Some(node_cost())),
        ],
    )
    .unwrap();
    let mut started = admitted(&scheduler, &gate).into_iter();
    let k = started.next().unwrap();
    let x = started.next().unwrap();
    assert_eq!((k.node().as_str(), x.node().as_str()), ("k", "x"));
    x.finish(Outcome::Failed);
    drop(k);
    let states = scheduler.states();
    assert_eq!(
        [&states[&id("z")], &states[&id("y")], &states[&id("kd")]],
        [
            &NodeState::Blocked { by: id("x") },
            &NodeState::Blocked { by: id("z") },
            &NodeState::Blocked { by: id("k") },
        ]
    );
}

#[test]
fn a_node_the_room_cannot_hold_yet_names_its_need_and_starts_when_the_room_grows() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S13");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let generation = lease.generation();
    let cancel = CancellationToken::new();
    let limits = |max_calls| BudgetLimits {
        max_calls,
        max_processed_tokens: 100_000,
        max_cost_micros: None,
        expires_at_unix_ms: DEADLINE,
    };
    let opened = match block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        limits(12),
        spent(2, 2_000),
        None,
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("the account opens: {other:?}"),
    };
    let scheduler = Scheduler::new(
        ResourceGrant::root(&[], Pools::default(), phase_budget()),
        lease,
        vec![costing("big", &[], Some(spent(11, 100)))],
    )
    .unwrap();
    let waiting = admitted(
        &scheduler,
        &Gate {
            record: opened.record(),
            clock: &clock,
        },
    );
    assert_eq!(names(&waiting), Vec::<String>::new());
    match scheduler.states()[&id("big")] {
        NodeState::WaitingForRoom { needs, left } => {
            assert_eq!((needs, left.calls), (spent(11, 100), 10))
        }
        ref other => panic!("big waits for room, and it is {other:?}"),
    }
    let amended = match block(amend(
        &authority,
        &scope(&cancel),
        &opened,
        generation,
        Amendment {
            operator: "operator".to_string(),
            reason: "the node needs eleven calls".to_string(),
            limits: limits(14),
        },
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("the operator amends the account: {other:?}"),
    };
    let started = admitted(
        &scheduler,
        &Gate {
            record: amended.record(),
            clock: &clock,
        },
    );
    assert_eq!(names(&started), vec!["big"]);
}

#[test]
fn two_threads_admitting_and_finishing_together_never_share_a_claim_or_pass_a_pool() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S14");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let head = accounted(&authority, &clock, &head, lease.generation());
    let repo = resource(ResourceKind::Workspace, "repo");
    let model_limit = 2;
    let mut failures = Vec::new();
    for iteration in 0..RACE_ITERATIONS {
        let scheduler = Scheduler::new(
            ResourceGrant::root(
                &[claim(&repo, Access::Write)],
                pools(model_limit, 0, 0),
                phase_budget(),
            ),
            lease.clone(),
            vec![
                node(
                    "r1",
                    &[],
                    vec![claim(&repo, Access::Read)],
                    Pools::default(),
                ),
                node(
                    "r2",
                    &[],
                    vec![claim(&repo, Access::Read)],
                    Pools::default(),
                ),
                node(
                    "w1",
                    &[],
                    vec![claim(&repo, Access::Write)],
                    Pools::default(),
                ),
                node(
                    "w2",
                    &[],
                    vec![claim(&repo, Access::Write)],
                    Pools::default(),
                ),
                node("m1", &[], vec![], pools(1, 0, 0)),
                node("m2", &[], vec![], pools(1, 0, 0)),
                node("m3", &[], vec![], pools(1, 0, 0)),
                node("f", &[], vec![], Pools::default()),
                node("fd", &["f"], vec![], Pools::default()),
                node("k", &[], vec![], Pools::default()),
                node("kd", &["k"], vec![], Pools::default()),
            ],
        )
        .unwrap();
        let observed = Mutex::new((0usize, 0u32, 0u32, Vec::<String>::new()));
        std::thread::scope(|threads| {
            for _ in 0..2 {
                threads.spawn(|| {
                    for _ in 0..RACE_ROUNDS {
                        let started = scheduler
                            .admit(&Gate {
                                record: head.record(),
                                clock: &clock,
                            })
                            .unwrap();
                        let named: Vec<String> = started
                            .iter()
                            .map(|node| node.node().as_str().to_string())
                            .collect();
                        {
                            let mut held = observed.lock().unwrap();
                            let (readers, writers, models, faults) = &mut *held;
                            for name in &named {
                                match name.chars().next() {
                                    Some('r') => *readers += 1,
                                    Some('w') => *writers += 1,
                                    Some('m') => *models += 1,
                                    _ => {}
                                }
                                if *writers > 1 || (*writers == 1 && *readers > 0) {
                                    faults.push(format!("{iteration}: {name} shares repo"));
                                }
                                if *models > model_limit {
                                    faults.push(format!("{iteration}: {name} passes the pool"));
                                }
                            }
                        }
                        std::thread::yield_now();
                        for (node, name) in started.into_iter().zip(named) {
                            {
                                let mut held = observed.lock().unwrap();
                                let (readers, writers, models, _) = &mut *held;
                                match name.chars().next() {
                                    Some('r') => *readers -= 1,
                                    Some('w') => *writers -= 1,
                                    Some('m') => *models -= 1,
                                    _ => {}
                                }
                            }
                            match name.as_str() {
                                "f" => node.finish(Outcome::Failed),
                                "k" => drop(node),
                                _ => node.finish(Outcome::Succeeded),
                            }
                        }
                        if scheduler.states().values().all(terminal) {
                            return;
                        }
                        std::thread::yield_now();
                    }
                });
            }
        });
        failures.extend(observed.into_inner().unwrap().3);
        let unfinished: Vec<String> = scheduler
            .states()
            .into_iter()
            .filter(|(_, state)| !terminal(state))
            .map(|(node, state)| format!("{iteration}: {} ends {state:?}", node.as_str()))
            .collect();
        failures.extend(unfinished);
    }
    println!("iterations {RACE_ITERATIONS}, failures {}", failures.len());
    assert_eq!(failures, Vec::<String>::new());
}

fn terminal(state: &NodeState) -> bool {
    matches!(
        state,
        NodeState::Succeeded
            | NodeState::Failed
            | NodeState::Cancelled
            | NodeState::Blocked { .. }
            | NodeState::Exhausted { .. }
    )
}

#[test]
fn a_node_cannot_name_an_envelope_of_the_runner() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S9");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, _) = leased(&authority, &clock, None, OWNER);
    let outcomes = ["run", "verify", "running", "verify-b"].map(|label| {
        schedule_outcome(
            &lease,
            vec![Node {
                cost: Some(Funding::Envelope(Envelope {
                    label: label.to_string(),
                    allowance: node_cost(),
                })),
                ..node("a", &[], vec![], Pools::default())
            }],
        )
    });
    assert_eq!(outcomes, ["reserved", "reserved", "accepted", "accepted"]);
}

#[test]
fn a_node_that_sends_paid_requests_names_its_envelope_and_a_command_may_be_free() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S10");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, _) = leased(&authority, &clock, None, OWNER);
    let outcomes = [
        pools(1, 0, 0),
        pools(0, 0, 1),
        pools(0, 1, 0),
        Pools::default(),
    ]
    .map(|demand| {
        schedule_outcome(
            &lease,
            vec![Node {
                demand,
                ..costing("a", &[], None)
            }],
        )
    });
    assert_eq!(
        outcomes,
        ["unbudgeted", "unbudgeted", "accepted", "accepted"]
    );
}

fn schedule_outcome(lease: &AdmissionLease, nodes: Vec<Node>) -> String {
    match Scheduler::new(
        ResourceGrant::root(&[], pools(1, 1, 1), phase_budget()),
        lease.clone(),
        nodes,
    ) {
        Ok(_) => "accepted".to_string(),
        Err(SchedulerError::ReservedEnvelope(_)) => "reserved".to_string(),
        Err(SchedulerError::Unbudgeted(_)) => "unbudgeted".to_string(),
        Err(other) => format!("unexpected:{other}"),
    }
}

#[test]
fn a_running_node_whose_envelope_the_record_holds_is_counted_once() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S6");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let generation = lease.generation();
    let cancel = CancellationToken::new();
    let opened = match block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        BudgetLimits {
            max_calls: 12,
            max_processed_tokens: 100_000,
            max_cost_micros: None,
            expires_at_unix_ms: DEADLINE,
        },
        spent(2, 2_000),
        None,
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("the account opens: {other:?}"),
    };
    let room = |head: &RecordHead| {
        implementation_room(head.record(), generation)
            .unwrap()
            .unwrap()
            .calls
    };
    assert_eq!(room(&opened), 10);
    let gate = |record| Gate {
        record,
        clock: &clock,
    };
    let scheduler = || {
        Scheduler::new(
            ResourceGrant::root(&[], Pools::default(), phase_budget()),
            lease.clone(),
            vec![
                costing("a", &[], Some(spent(6, 600))),
                costing("b", &["g"], Some(spent(4, 400))),
                costing("c", &["g"], Some(spent(1, 100))),
                costing("g", &[], None),
            ],
        )
        .unwrap()
    };
    let running = |scheduler: &Scheduler| {
        let first = scheduler.admit(&gate(opened.record())).unwrap();
        assert_eq!(names(&first), vec!["a", "g"]);
        assert_eq!(
            first[0].envelope(),
            Some(envelope_id(generation, lease.epoch(), "a"))
        );
        assert_eq!(first[1].envelope(), None);
        let mut first = first.into_iter();
        let held = first.next().unwrap();
        first.next().unwrap().finish(Outcome::Succeeded);
        held
    };
    let recorded = scheduler();
    let unrecorded = scheduler();
    let held = [running(&recorded), running(&unrecorded)];
    let reserved = match block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &opened,
        EnvelopeRequest {
            label: "a".to_string(),
            purpose: Purpose::Implementation,
            allowance: Reservation {
                calls: 6,
                processed_tokens: 600,
                cost: None,
            },
        },
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("node a reserves its envelope: {other:?}"),
    };
    assert_eq!(room(&reserved), 4);

    let counted = [
        names(&recorded.admit(&gate(reserved.record())).unwrap()),
        names(&unrecorded.admit(&gate(opened.record())).unwrap()),
    ];
    assert_eq!(counted, [vec!["b"], vec!["b"]]);
    let short = |scheduler: &Scheduler| match scheduler.states()[&id("c")] {
        NodeState::WaitingForRoom { needs, left } => (needs, left.calls),
        ref other => panic!("c waits for room, and it is {other:?}"),
    };
    assert_eq!(short(&recorded), (spent(1, 100), 0));
    assert_eq!(short(&unrecorded), (spent(1, 100), 0));
    drop(held);
}

#[test]
fn a_node_whose_cost_cannot_be_added_leaves_the_batch_before_it_running() {
    let world = World::new();
    let authority = world.authority("jira:ISP-S7");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let cancel = CancellationToken::new();
    let head = match block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        lease.generation(),
        BudgetLimits {
            max_calls: 100,
            max_processed_tokens: u64::MAX,
            max_cost_micros: None,
            expires_at_unix_ms: DEADLINE,
        },
        spent(2, 2_000),
        None,
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("the account opens: {other:?}"),
    };
    let scheduler = Scheduler::new(
        ResourceGrant::root(&[], Pools::default(), spent(10, u64::MAX)),
        lease,
        vec![
            costing("a", &[], Some(spent(1, u64::MAX - 2_000))),
            costing("b", &[], Some(spent(1, 2_001))),
        ],
    )
    .unwrap();
    let admitted = scheduler.admit(&Gate {
        record: head.record(),
        clock: &clock,
    });
    let started = admitted.as_ref().map(|started| names(started));
    assert_eq!(started.ok(), Some(vec!["a".to_string()]));
    let states = scheduler.states();
    assert_eq!(
        states[&id("a")],
        NodeState::Running { epoch: 1 },
        "{states:?}"
    );
    assert!(
        matches!(states[&id("b")], NodeState::Exhausted { .. }),
        "{states:?}"
    );
}

#[test]
fn a_schedule_outside_its_grant_or_with_a_bad_dependency_is_refused_and_no_account_starts_nothing()
{
    let world = World::new();
    let authority = world.authority("jira:ISP-S4");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let repo = resource(ResourceKind::Workspace, "repo");
    let grant = || ResourceGrant::root(&[claim(&repo, Access::Read)], pools(1, 1, 1), node_cost());
    let refusal = |nodes: Vec<Node>| match Scheduler::new(grant(), lease.clone(), nodes) {
        Ok(_) => "accepted".to_string(),
        Err(SchedulerError::ClaimBeyondGrant { .. }) => "claim".to_string(),
        Err(SchedulerError::PoolBeyondGrant { .. }) => "pool".to_string(),
        Err(SchedulerError::DuplicateNode(_)) => "duplicate".to_string(),
        Err(SchedulerError::DuplicateEnvelope(_)) => "envelope".to_string(),
        Err(SchedulerError::BudgetBeyondGrant { .. }) => "budget".to_string(),
        Err(SchedulerError::UnknownDependency { .. }) => "unknown".to_string(),
        Err(SchedulerError::Cycle(_)) => "cycle".to_string(),
        Err(other) => format!("unexpected:{other}"),
    };
    let outcomes = [
        refusal(vec![node(
            "a",
            &[],
            vec![claim(&repo, Access::Write)],
            Pools::default(),
        )]),
        refusal(vec![node("a", &[], vec![], pools(0, 2, 0))]),
        refusal(vec![
            node("a", &[], vec![], Pools::default()),
            node("a", &[], vec![], Pools::default()),
        ]),
        refusal(vec![node("a", &["absent"], vec![], Pools::default())]),
        refusal(vec![
            node("a", &["b"], vec![], Pools::default()),
            node("b", &["a"], vec![], Pools::default()),
        ]),
        refusal(vec![
            node("a", &[], vec![], Pools::default()),
            Node {
                cost: Some(Funding::Envelope(Envelope {
                    label: "a".to_string(),
                    allowance: node_cost(),
                })),
                ..node("b", &[], vec![], Pools::default())
            },
        ]),
        refusal(vec![costing("a", &[], Some(spent(2, 100)))]),
        refusal(vec![
            node("a", &[], vec![claim(&repo, Access::Read)], pools(1, 1, 1)),
            node("b", &["a"], vec![], Pools::default()),
        ]),
    ];
    assert_eq!(
        outcomes,
        [
            "claim",
            "pool",
            "duplicate",
            "unknown",
            "cycle",
            "envelope",
            "budget",
            "accepted"
        ]
    );

    let scheduler = Scheduler::new(
        grant(),
        lease,
        vec![node("a", &[], vec![], Pools::default())],
    )
    .unwrap();
    let unaccounted = scheduler.admit(&Gate {
        record: head.record(),
        clock: &clock,
    });
    assert!(
        matches!(unaccounted, Err(SchedulerError::NoAccount { .. })),
        "{:?}",
        unaccounted.map(|started| names(&started))
    );
    assert_eq!(scheduler.states()[&id("a")], NodeState::Waiting);
}

#[test]
fn resource_identities_are_canonical_and_a_refusal_echoes_no_name() {
    let accepted = ["feature/scheduler", "ISP-1", "tools.v1", "repo"]
        .map(|name| Resource::new(ResourceKind::Branch, name).is_ok());
    assert_eq!(accepted, [true; 4]);
    let refused = [
        "",
        "a//b",
        "/abs",
        "a/",
        "..",
        "a/./b",
        "a b",
        "https://user:token@host/x",
    ]
    .map(|name| match Resource::new(ResourceKind::Workspace, name) {
        Err(error) => {
            let text = format!("{error} {error:?}");
            match text.contains("token") || text.contains("user") || text.contains("abs") {
                true => format!("echoed:{text}"),
                false => "refused".to_string(),
            }
        }
        Ok(resource) => format!("accepted:{resource}"),
    });
    assert_eq!(refused, ["refused"; 8].map(str::to_string));
}

fn exercise(input: Value) -> Value {
    let limit = |field: &str| u32::try_from(input[field].as_u64().unwrap()).unwrap();
    let limits = Pools {
        model: limit("model_limit"),
        command: limit("command_limit"),
        provider: limit("provider_limit"),
    };
    let accesses: Vec<Access> = input["claims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kind| match kind.as_str().unwrap() {
            "shared-read" => Access::Read,
            "exclusive-write" => Access::Write,
            other => panic!("no claim kind is named {other}"),
        })
        .collect();

    let world = World::new();
    let authority = world.authority("jira:ISP-S1");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let generation = lease.generation();
    accounted(&authority, &clock, &head, generation);
    let grant = || ResourceGrant::root(&shared(Access::Write), limits, phase_budget());

    let mut nodes = Vec::new();
    for (index, access) in accesses.iter().enumerate() {
        nodes.push(node(
            &format!("claim-{index}"),
            &[],
            shared(*access),
            Pools::default(),
        ));
    }
    for pool in [Pool::Model, Pool::Command, Pool::Provider] {
        for index in 0..=limits.of(pool) {
            nodes.push(node(
                &format!("{}-{index}", prefix(pool)),
                &[],
                vec![],
                demand(pool),
            ));
        }
    }
    nodes.push(node(FAILING, &[], vec![], Pools::default()));
    nodes.push(node(DEPENDENTS[0], &[FAILING], vec![], Pools::default()));
    nodes.push(node(
        DEPENDENTS[1],
        &[DEPENDENTS[0]],
        vec![],
        Pools::default(),
    ));
    let all: Vec<String> = nodes
        .iter()
        .map(|node| node.id.as_str().to_string())
        .collect();
    let scheduler = Scheduler::new(grant(), lease.clone(), nodes).unwrap();
    let observed = || observe(&authority).record().clone();
    let admitted = drive(&scheduler, &observed, &clock);
    let blocked: Vec<Value> = scheduler
        .states()
        .into_iter()
        .filter_map(|(node, state)| match state {
            NodeState::Blocked { by } => Some(json!([node.as_str(), by.as_str()])),
            _ => None,
        })
        .collect();

    clock.set(ACQUIRED_AT + TERM_MS + 1);
    let before = observe(&authority);
    let (successor, _) = leased(&authority, &clock, Some(&before), SUCCESSOR);
    let stale = drive(
        &Scheduler::new(grant(), lease, pair("stale")).unwrap(),
        &observed,
        &clock,
    );
    let current = drive(
        &Scheduler::new(grant(), successor.clone(), pair("stale")).unwrap(),
        &observed,
        &clock,
    );

    let open = observe(&authority);
    exhaust(&authority, &clock, &successor, &open);
    let exhausted = drive(
        &Scheduler::new(grant(), successor.clone(), pair("budget")).unwrap(),
        &observed,
        &clock,
    );
    let unspent = || open.record().clone();
    let open_budget = drive(
        &Scheduler::new(grant(), successor, pair("budget")).unwrap(),
        &unspent,
        &clock,
    );

    let reads: Vec<String> = numbered(&accesses, Access::Read);
    let writes: Vec<String> = numbered(&accesses, Access::Write);
    let claims: Vec<String> = reads.iter().chain(&writes).cloned().collect();
    let read_peak = peak(&admitted.log, |node| reads.contains(&node.to_string()));
    let write_overlaps = overlaps(&admitted.log, |running| {
        running.iter().any(|node| writes.contains(node))
            && running.iter().filter(|node| claims.contains(node)).count() > 1
    });
    let pool_peak = |pool: Pool| {
        peak(&admitted.log, |node| {
            node.starts_with(&format!("{}-", prefix(pool)))
        })
    };
    let (model_peak, command_peak, provider_peak) = (
        pool_peak(Pool::Model),
        pool_peak(Pool::Command),
        pool_peak(Pool::Provider),
    );
    let dependents_started = starts(&admitted.log)
        .iter()
        .filter(|node| DEPENDENTS.contains(&node.as_str()))
        .count();
    let started = starts(&admitted.log);
    let runnable_never_started: Vec<&String> = all
        .iter()
        .filter(|node| !DEPENDENTS.contains(&node.as_str()) && !started.contains(node))
        .collect();
    json!({
        "reads_overlap": read_peak > 1,
        "write_overlaps_other_claim": write_overlaps,
        "model_peak": model_peak,
        "command_peak": command_peak,
        "provider_peak": provider_peak,
        "limits_never_exceeded": model_peak <= limits.model as usize
            && command_peak <= limits.command as usize
            && provider_peak <= limits.provider as usize,
        "blocked_or_stale_nodes_started": dependents_started
            + starts(&stale.log).len()
            + starts(&exhausted.log).len(),
        "runnable_never_started": runnable_never_started,
        "blocked": blocked,
        "stale_refusal": stale.refusal,
        "successor_started": starts(&current.log).len(),
        "exhausted_refusal": exhausted.refusal,
        "open_budget_started": starts(&open_budget.log).len(),
        "log": admitted.log.iter().map(|(node, start)| json!([node, start])).collect::<Vec<_>>(),
    })
}

struct Driven {
    log: Vec<(String, bool)>,
    refusal: Option<String>,
}

fn drive(scheduler: &Scheduler, observe: &dyn Fn() -> WorkRecord, clock: &TestClock) -> Driven {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut running: Vec<(mpsc::Sender<()>, JoinHandle<()>)> = Vec::new();
    let mut refusal = None;
    loop {
        let record = observe();
        match scheduler.admit(&Gate {
            record: &record,
            clock,
        }) {
            Ok(admitted) => {
                for started in admitted {
                    let node = started.node().as_str().to_string();
                    let outcome = match node == FAILING {
                        true => Outcome::Failed,
                        false => Outcome::Succeeded,
                    };
                    let (release, held) = mpsc::channel::<()>();
                    let (began, ack) = mpsc::channel::<()>();
                    let log = log.clone();
                    let task = std::thread::spawn(move || {
                        log.lock().unwrap().push((node.clone(), true));
                        began.send(()).unwrap();
                        held.recv().unwrap();
                        log.lock().unwrap().push((node, false));
                        started.finish(outcome);
                    });
                    ack.recv_timeout(PATIENT).unwrap();
                    running.push((release, task));
                }
            }
            Err(refused) => {
                refusal = Some(refusal_name(&refused));
                break;
            }
        }
        if running.is_empty() {
            break;
        }
        let (release, task) = running.remove(0);
        release.send(()).unwrap();
        task.join().unwrap();
    }
    for (release, task) in running {
        release.send(()).unwrap();
        task.join().unwrap();
    }
    let log = log.lock().unwrap().clone();
    Driven { log, refusal }
}

fn refusal_of(outcome: &Result<ResourceGrant, SchedulerError>) -> String {
    match outcome {
        Ok(_) => "accepted".to_string(),
        Err(SchedulerError::ClaimBeyondGrant { granted, .. }) => {
            format!("claim:{}", granted.map_or("none", Access::as_str))
        }
        Err(SchedulerError::PoolBeyondGrant { pool, .. }) => format!("pool:{}", pool.as_str()),
        Err(SchedulerError::BudgetBeyondGrant { .. }) => "budget".to_string(),
        Err(other) => format!("unexpected:{other:?}"),
    }
}

fn refusal_name(error: &SchedulerError) -> String {
    match error {
        SchedulerError::Stale(_) => "stale",
        SchedulerError::Exhausted { .. } => "exhausted",
        SchedulerError::NoAccount { .. } => "no_account",
        _ => "other",
    }
    .to_string()
}

fn peak(log: &[(String, bool)], counted: impl Fn(&str) -> bool) -> usize {
    let mut running = 0usize;
    let mut highest = 0usize;
    for (node, start) in log {
        if counted(node) {
            running = match start {
                true => running + 1,
                false => running - 1,
            };
            highest = highest.max(running);
        }
    }
    highest
}

fn overlaps(log: &[(String, bool)], conflict: impl Fn(&BTreeSet<String>) -> bool) -> bool {
    let mut running = BTreeSet::new();
    let mut seen = false;
    for (node, start) in log {
        match start {
            true => running.insert(node.clone()),
            false => running.remove(node),
        };
        seen |= conflict(&running);
    }
    seen
}

fn starts(log: &[(String, bool)]) -> Vec<String> {
    log.iter()
        .filter(|(_, start)| *start)
        .map(|(node, _)| node.clone())
        .collect()
}

fn numbered(accesses: &[Access], wanted: Access) -> Vec<String> {
    accesses
        .iter()
        .enumerate()
        .filter(|(_, access)| **access == wanted)
        .map(|(index, _)| format!("claim-{index}"))
        .collect()
}

fn exhaust(
    authority: &RecordAuthority,
    clock: &TestClock,
    lease: &AdmissionLease,
    open: &RecordHead,
) {
    let generation = lease.generation();
    let room = implementation_room(open.record(), generation)
        .unwrap()
        .unwrap();
    let cancel = CancellationToken::new();
    let head = match block(reserve(
        authority,
        &scope(&cancel),
        clock,
        lease,
        open,
        EnvelopeRequest {
            label: "spend".to_string(),
            purpose: Purpose::Implementation,
            allowance: Reservation {
                calls: room.calls,
                processed_tokens: room.processed_tokens,
                cost: None,
            },
        },
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("the whole room is reserved: {other:?}"),
    };
    let settled = block(settle(
        authority,
        &scope(&cancel),
        clock,
        lease,
        &head,
        envelope_id(generation, lease.epoch(), "spend"),
        EnvelopeUse::Measured(Spent {
            calls: room.calls,
            processed_tokens: room.processed_tokens,
            cost_micros: 0,
        }),
    ));
    assert!(
        matches!(settled, Ok(Proceeded::Ran(Settled::Stored(_)))),
        "the whole room is spent: {settled:?}"
    );
    let left = implementation_room(observe(authority).record(), generation)
        .unwrap()
        .unwrap();
    assert_eq!(left.calls, 0, "{left:?}");
}

fn accounted(
    authority: &RecordAuthority,
    clock: &TestClock,
    head: &RecordHead,
    generation: GenerationId,
) -> RecordHead {
    let cancel = CancellationToken::new();
    match block(open_account(
        authority,
        &scope(&cancel),
        clock,
        Some(head),
        generation,
        BudgetLimits {
            max_calls: 100,
            max_processed_tokens: 100_000,
            max_cost_micros: None,
            expires_at_unix_ms: DEADLINE,
        },
        spent(2, 2_000),
        None,
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("the account opens: {other:?}"),
    }
}

fn shared(access: Access) -> Vec<Claim> {
    [
        (ResourceKind::Workspace, "repo"),
        (ResourceKind::Branch, "feature/scheduler"),
        (ResourceKind::Tracker, "ISP-1"),
        (ResourceKind::Cache, "tools"),
    ]
    .map(|(kind, name)| claim(&resource(kind, name), access))
    .to_vec()
}

fn pair(prefix: &str) -> Vec<Node> {
    (0..2)
        .map(|index| {
            node(
                &format!("{prefix}-{index}"),
                &[],
                vec![],
                demand(Pool::Model),
            )
        })
        .collect()
}

fn prefix(pool: Pool) -> &'static str {
    match pool {
        Pool::Model => "model",
        Pool::Command => "command",
        Pool::Provider => "provider",
    }
}

fn demand(pool: Pool) -> Pools {
    match pool {
        Pool::Model => pools(1, 0, 0),
        Pool::Command => pools(0, 1, 0),
        Pool::Provider => pools(0, 0, 1),
    }
}

fn pools(model: u32, command: u32, provider: u32) -> Pools {
    Pools {
        model,
        command,
        provider,
    }
}

fn spent(calls: u64, processed_tokens: u64) -> Spent {
    Spent {
        calls,
        processed_tokens,
        cost_micros: 0,
    }
}

fn node_cost() -> Spent {
    spent(1, 100)
}

fn node(name: &str, depends_on: &[&str], claims: Vec<Claim>, demand: Pools) -> Node {
    Node {
        id: id(name),
        depends_on: depends_on.iter().map(|name| id(name)).collect(),
        claims,
        demand,
        cost: Some(Funding::Envelope(Envelope {
            label: name.to_string(),
            allowance: node_cost(),
        })),
    }
}

fn costing(name: &str, depends_on: &[&str], allowance: Option<Spent>) -> Node {
    Node {
        cost: allowance.map(|allowance| {
            Funding::Envelope(Envelope {
                label: name.to_string(),
                allowance,
            })
        }),
        ..node(name, depends_on, vec![], Pools::default())
    }
}

fn phase_budget() -> Spent {
    spent(20, 2_000)
}

fn claim(resource: &Resource, access: Access) -> Claim {
    Claim {
        resource: resource.clone(),
        access,
    }
}

fn resource(kind: ResourceKind, name: &str) -> Resource {
    Resource::new(kind, name).unwrap()
}

fn id(name: &str) -> NodeId {
    NodeId::parse(name).unwrap()
}

fn names(started: &[fiddle_runtime::factory::scheduler::Started]) -> Vec<String> {
    started
        .iter()
        .map(|started| started.node().as_str().to_string())
        .collect()
}

fn leased(
    authority: &RecordAuthority,
    clock: &TestClock,
    observed: Option<&RecordHead>,
    owner: &str,
) -> (AdmissionLease, RecordHead) {
    let generation = GenerationId::of(
        &RequestKey::derive(authority.work(), "answer the brief", &[], &[]).unwrap(),
    );
    match block(acquire(
        authority,
        &scope(&CancellationToken::new()),
        clock,
        observed,
        generation,
        owner,
        TERM_MS,
    )) {
        Ok(Proceeded::Ran(Admitted { lease, head })) => (lease, head),
        other => panic!("{owner} acquires the lease: {other:?}"),
    }
}

struct TestClock(AtomicU64);

impl TestClock {
    fn at(now_ms: u64) -> TestClock {
        TestClock(AtomicU64::new(now_ms))
    }

    fn set(&self, now_ms: u64) {
        self.0.store(now_ms, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct World {
    dir: tempfile::TempDir,
    remote: PathBuf,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&remote)],
        );
        git(
            dir.path(),
            &["clone", "-q", path(&remote), path(&dir.path().join("a"))],
        );
        World { dir, remote }
    }

    fn authority(&self, invocation: &str) -> RecordAuthority {
        let git = GitCli::new(
            PathBuf::from("git"),
            String::new(),
            "FIDDLE_GITHUB_TOKEN",
            PATIENT,
        );
        let invocation = invocation.parse::<InvocationRef>().unwrap();
        block(RecordAuthority::open(
            &self.dir.path().join("a"),
            path(&self.remote),
            NAMESPACE,
            WorkKey::derive("fiddle", &invocation).unwrap(),
            git,
            &CancellationToken::new(),
        ))
        .unwrap()
    }
}

fn observe(authority: &RecordAuthority) -> RecordHead {
    block(authority.read(&CancellationToken::new()))
        .unwrap()
        .unwrap()
}

fn scope(cancel: &CancellationToken) -> RecordScope<'_> {
    RecordScope {
        capability: CapabilityId("record.scheduler"),
        project: "fiddle",
        invocation_ref: "jira:ISP-S",
        deployment: &Allowed,
        cancel,
    }
}

struct Allowed;

impl DeploymentPolicy for Allowed {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        DeploymentRule::Allow
    }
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
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}
