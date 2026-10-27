use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use fiddle_runtime::agent::account::{Metering, RequestAccount};
use fiddle_runtime::core::{
    BudgetLimits, CapabilityId, DeploymentRule, Digest, EffectName, GenerationId,
    HumanDecisionRequirement, InvocationRef, NodeId, RequestKey, Spent, WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::budget::{
    CacheReport, ProviderContract, ReasoningReport, Reservation, UsageShape,
};
use fiddle_runtime::factory::fan_out::{
    Attempt, Bounds, Children, FanOutError, Fanned, JoinPolicy, Joined, Parent, Partial, Selection,
    SharedEnvelope, SlotOutcome, SlotResult,
};
use fiddle_runtime::factory::lease::{acquire, AdmissionLease, Admitted, Clock};
use fiddle_runtime::factory::plan::{
    fan_out, step, FanOut, Plan, PlanError, PureStep, StepFailure,
};
use fiddle_runtime::factory::record::{Purpose, RecordHead, SlotRecord};
use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
use fiddle_runtime::factory::registry::{
    CapabilityDefinition, CapabilityDescriptor, ContractRequirements, EffectAuthority,
};
use fiddle_runtime::factory::reservation::{
    envelope_id, open_account, reserve, settle, EnvelopeRequest, EnvelopeUse,
};
use fiddle_runtime::factory::scheduler::{
    Access, Claim, Envelope, Funding, Gate, Node, NodeState, Pools, Resource, ResourceGrant,
    ResourceKind, Scheduler, SchedulerError, Share,
};
use fiddle_runtime::factory::sources::FactContents;
use fiddle_runtime::git::GitCli;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const NAMESPACE: &str = "fiddle/meta";
const PATIENT: Duration = Duration::from_secs(60);
const MEETING: Duration = Duration::from_secs(20);
const TERM_MS: u64 = 600_000;
const ACQUIRED_AT: u64 = 1_000;
const RESTARTED_AT: u64 = ACQUIRED_AT + TERM_MS + 1;
const DEADLINE: u64 = 1_000_000_000;
const OWNER: &str = "fan-out";
const SUCCESSOR: &str = "restarted";
const SEGMENT: &str = "variants";
const ENVELOPE: &str = "fan-out";
const ORDER: &str = "FIDDLE_FAN_OUT_ORDER";
const TRACKER_COMMENT: &str = "tracker.comment";
const INVOCATION: &str = "jira:ISP-F1";

#[test]
fn retain_typed_fan_out_results_and_apply_declared_join_policy() {
    let measured = exercise(
        json!({"variants":["accepted","rejected","cancelled"],"required_successes":[1,2],"restart":true}),
    );
    assert_eq!(measured["accepted_sibling_retained"], json!(true));
    assert_eq!(measured["all_results_visible"], json!(true));
    assert_eq!(measured["one_success_join_passes"], json!(true));
    assert_eq!(measured["two_success_join_suspends"], json!(true));
    assert_eq!(measured["child_authority_expansion_refused"], json!(true));
}

#[test]
fn the_restart_reruns_only_the_cancelled_slot_and_reads_back_the_exact_outcomes() {
    let measured = exercise(
        json!({"variants":["accepted","rejected","cancelled"],"required_successes":[1,2],"restart":true}),
    );
    println!("{measured:#}");
    assert_eq!(
        measured["first"]["admitted"],
        json!(["variants/0", "variants/1", "variants/2"]),
        "{measured:#}"
    );
    assert_eq!(
        measured["restart"]["admitted"],
        json!(["variants/2"]),
        "{measured:#}"
    );
    assert_eq!(
        measured["restart"]["slots"],
        json!([
            {"slot": "variants/0", "accepted": {"variant": "accepted", "score": 8}},
            {"slot": "variants/1", "rejected": "the step at `variants/1/variant` failed: the candidate `rejected` failed its acceptance check"},
            {"slot": "variants/2", "cancelled": "the slot was cancelled before its outcome was accepted"},
        ]),
        "{measured:#}"
    );
    assert_eq!(
        measured["first"]["slots"], measured["restart"]["slots"],
        "{measured:#}"
    );
    assert_eq!(
        measured["record"],
        json!([
            ["variants/0", "accepted", 1],
            ["variants/1", "rejected", 1],
            ["variants/2", "cancelled", 2],
        ]),
        "{measured:#}"
    );
    assert_eq!(
        measured["accepted_output_retained"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["restart"]["joins"],
        json!({
            "1": {"passed": [["variants/0", {"variant": "accepted", "score": 8}]]},
            "2": {"suspended": {"required": 2, "accepted": 1, "open": ["variants/2"]}},
        }),
        "{measured:#}"
    );
}

#[test]
fn a_child_broader_than_its_parent_or_past_the_declared_bound_is_refused() {
    let measured = exercise(
        json!({"variants":["accepted","rejected","cancelled"],"required_successes":[1,2],"restart":false}),
    );
    assert_eq!(
        measured["refusals"],
        json!({
            "within_parent": "accepted",
            "absent_effect": "authority:absent",
            "weaker_human_decision": "authority:broader",
            "broader_resource": "grant:claim",
            "broader_pool": "grant:pool",
            "broader_budget": "grant:budget",
            "past_the_bound": "bound",
            "beyond_the_envelope": "envelope",
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["refusals_echo_no_path"],
        json!(true),
        "{measured:#}"
    );
}

#[test]
fn a_join_never_counts_a_rejected_or_open_slot_as_a_success() {
    let accepted = |index: u32, score: u32| SlotResult {
        slot: slot(index),
        outcome: SlotOutcome::Accepted(Scored {
            variant: format!("v{index}"),
            score,
        }),
    };
    let rejected = |index: u32| SlotResult {
        slot: slot(index),
        outcome: SlotOutcome::Rejected {
            reason: "failed".to_string(),
        },
    };
    let cancelled = |index: u32| SlotResult {
        slot: slot(index),
        outcome: SlotOutcome::Cancelled {
            reason: "cancelled".to_string(),
        },
    };
    let unstarted = |index: u32| SlotResult::<Scored> {
        slot: slot(index),
        outcome: SlotOutcome::Unstarted(NodeState::Waiting),
    };
    let policy =
        |required, partial, selection| JoinPolicy::new(required, partial, selection).unwrap();
    let all_rejected = [rejected(0), rejected(1), rejected(2)];
    assert_eq!(
        summary(&policy(1, Partial::Sufficient, Selection::Every).join(&all_rejected)),
        json!({"unreachable": {"required": 1, "accepted": 0, "rejected": ["variants/0", "variants/1", "variants/2"]}})
    );
    let one_of_each = [accepted(0, 5), rejected(1), cancelled(2)];
    assert_eq!(
        summary(&policy(3, Partial::Sufficient, Selection::Every).join(&one_of_each)),
        json!({"unreachable": {"required": 3, "accepted": 1, "rejected": ["variants/1"]}})
    );
    assert_eq!(
        summary(&policy(2, Partial::Sufficient, Selection::Every).join(&one_of_each)),
        json!({"suspended": {"required": 2, "accepted": 1, "open": ["variants/2"]}})
    );
    let two_and_open = [accepted(0, 5), unstarted(1), accepted(2, 9)];
    assert_eq!(
        summary(&policy(1, Partial::AwaitAll, Selection::Every).join(&two_and_open)),
        json!({"suspended": {"required": 1, "accepted": 2, "open": ["variants/1"]}})
    );
    assert_eq!(
        summary(&policy(1, Partial::Sufficient, Selection::Every).join(&two_and_open)),
        json!({"passed": [["variants/0", {"variant": "v0", "score": 5}], ["variants/2", {"variant": "v2", "score": 9}]]})
    );
    assert_eq!(
        summary(&policy(1, Partial::Sufficient, Selection::Required).join(&two_and_open)),
        json!({"passed": [["variants/0", {"variant": "v0", "score": 5}]]})
    );
    let settled = [accepted(0, 5), rejected(1), accepted(2, 9)];
    assert_eq!(
        summary(&policy(2, Partial::AwaitAll, Selection::Every).join(&settled)),
        json!({"passed": [["variants/0", {"variant": "v0", "score": 5}], ["variants/2", {"variant": "v2", "score": 9}]]})
    );
    assert!(matches!(
        JoinPolicy::new(0, Partial::Sufficient, Selection::Every),
        Err(FanOutError::NoSuccessRequired)
    ));
}

#[test]
fn two_costed_children_run_together_on_the_one_attempt_envelope() {
    let world = World::new();
    let authority = world.authority("a");
    let clock = Arc::new(TestClock::at(ACQUIRED_AT));
    let (lease, head) = leased(&authority, clock.as_ref(), None, OWNER);
    let head = accounted(&authority, clock.as_ref(), &head, lease.generation());
    let head = reserved_as(
        &authority,
        clock.as_ref(),
        &lease,
        &head,
        spent(4, 400),
        "pair",
    );
    let envelope = envelope_id(lease.generation(), lease.epoch(), "pair");
    let shared = SharedEnvelope::open(head.record(), &lease, envelope).unwrap();
    let cancel = CancellationToken::new();
    let account = RequestAccount::open(
        &head,
        &lease,
        envelope,
        Metering::Tokens(contract()),
        clock.clone(),
        &cancel,
    )
    .unwrap();
    let meeting = Arc::new(Meeting::new(2, account.clone()));
    let lanes = fan_out(SEGMENT, 2, step("variant", Meet(meeting.clone())).unwrap()).unwrap();
    let mut children = Children::new(parent(&tournament(), spent(4, 400), shared), lanes).unwrap();
    for name in ["left", "right"] {
        children
            .add(
                name.to_string(),
                bounds(spent(2, 200)),
                CancellationToken::new(),
            )
            .unwrap();
    }
    let scope = scope(&cancel);
    let repository = world.clone_of("a");
    let fanned = block(children.run(&Attempt {
        authority: &authority,
        scope: &scope,
        repository: &repository,
        clock: clock.as_ref(),
        lease: &lease,
        account: Some(&account),
        term_ms: TERM_MS,
        contents: &FactContents::default(),
    }))
    .unwrap();

    assert_eq!(
        outcomes(&fanned),
        json!([
            {"slot": "variants/0", "accepted": {"variant": "left", "score": 2}},
            {"slot": "variants/1", "accepted": {"variant": "right", "score": 2}},
        ])
    );
    assert_eq!(
        meeting.held(),
        vec![spent(4, 400), spent(4, 400)],
        "each child saw both shares held on the one envelope while they ran together"
    );
    assert_eq!(account.statement().held, spent(0, 0));
    let record = observe(&authority);
    let open: Vec<Digest> = record
        .record()
        .reservations
        .iter()
        .filter(|entry| entry.settlement.is_none())
        .map(|entry| entry.id)
        .collect();
    assert_eq!(
        open,
        vec![envelope],
        "no child reserved an envelope of its own"
    );
}

#[test]
fn children_that_together_exceed_the_shared_envelope_never_start_past_it() {
    let world = World::new();
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let head = accounted(&authority, &clock, &head, lease.generation());
    let head = reserved(&authority, &clock, &lease, &head, spent(4, 400));
    let envelope = envelope_id(lease.generation(), lease.epoch(), ENVELOPE);
    let sharing = |name: &str, allowance: Spent| Node {
        id: NodeId::parse(name).unwrap(),
        depends_on: vec![],
        claims: vec![],
        demand: Pools {
            model: 1,
            command: 0,
            provider: 0,
        },
        cost: Some(Funding::Share(Share {
            envelope,
            allowance,
        })),
    };
    let scheduler = Scheduler::new(
        ResourceGrant::root(&[], pools(3, 0, 0), spent(10, 1_000)),
        lease.clone(),
        vec![
            sharing("a", spent(2, 200)),
            sharing("b", spent(2, 200)),
            sharing("c", spent(2, 200)),
        ],
    )
    .unwrap();
    let gate = Gate {
        record: head.record(),
        clock: &clock,
    };
    let started = scheduler.admit(&gate).unwrap();
    let names: Vec<&str> = started.iter().map(|node| node.node().as_str()).collect();
    assert_eq!(names, vec!["a", "b"]);
    assert_eq!(
        started.iter().map(|node| node.share()).collect::<Vec<_>>(),
        vec![Some(envelope), Some(envelope)]
    );
    assert_eq!(
        started
            .iter()
            .map(|node| node.envelope())
            .collect::<Vec<_>>(),
        vec![None, None]
    );
    assert_eq!(
        scheduler.states()[&NodeId::parse("c").unwrap()],
        NodeState::Exhausted {
            left: spent(0, 0),
            needs: spent(2, 200)
        }
    );

    let settled = settled_envelope(&authority, &clock, &lease, &head, envelope);
    let closed = Scheduler::new(
        ResourceGrant::root(&[], pools(3, 0, 0), spent(10, 1_000)),
        lease,
        vec![sharing("late", spent(1, 100))],
    )
    .unwrap();
    let refused = closed.admit(&Gate {
        record: settled.record(),
        clock: &clock,
    });
    let refusal = refused.err();
    assert!(
        matches!(refusal, Some(SchedulerError::ShareClosed { envelope: named, .. }) if named == envelope),
        "{refusal:?}"
    );
    assert_eq!(
        closed.states()[&NodeId::parse("late").unwrap()],
        NodeState::Waiting
    );
}

#[test]
fn a_node_that_reserves_its_own_envelope_still_names_it() {
    let world = World::new();
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let head = accounted(&authority, &clock, &head, lease.generation());
    let scheduler = Scheduler::new(
        ResourceGrant::root(&[], pools(1, 0, 0), spent(10, 1_000)),
        lease.clone(),
        vec![Node {
            id: NodeId::parse("own").unwrap(),
            depends_on: vec![],
            claims: vec![],
            demand: pools(1, 0, 0),
            cost: Some(Funding::Envelope(Envelope {
                label: "own".to_string(),
                allowance: spent(1, 100),
            })),
        }],
    )
    .unwrap();
    let started = scheduler
        .admit(&Gate {
            record: head.record(),
            clock: &clock,
        })
        .unwrap();
    assert_eq!(
        started[0].envelope(),
        Some(envelope_id(lease.generation(), lease.epoch(), "own"))
    );
    assert_eq!(started[0].share(), None);
}

const SHORT_TERM_MS: u64 = 1_000;
const TICK_MS: u64 = 600;

#[test]
fn a_fan_out_longer_than_its_lease_term_renews_and_keeps_its_admitted_epoch() {
    let world = World::new();
    let authority = world.authority("a");
    let clock = Arc::new(TestClock::at(ACQUIRED_AT));
    let (lease, head) = leased_for(&authority, clock.as_ref(), None, OWNER, SHORT_TERM_MS);
    let head = accounted(&authority, clock.as_ref(), &head, lease.generation());
    let head = reserved(&authority, clock.as_ref(), &lease, &head, spent(6, 600));
    let envelope = envelope_id(lease.generation(), lease.epoch(), ENVELOPE);
    let shared = SharedEnvelope::open(head.record(), &lease, envelope).unwrap();
    let lanes = fan_out(
        SEGMENT,
        3,
        step(
            "variant",
            Ticking {
                clock: clock.clone(),
            },
        )
        .unwrap(),
    )
    .unwrap();
    let capability = tournament();
    let mut sequential = parent(&capability, spent(6, 600), shared);
    sequential.pools = pools(1, 0, 0);
    let mut children = Children::new(sequential, lanes).unwrap();
    for name in ["one", "two", "three"] {
        children
            .add(
                name.to_string(),
                bounds(spent(2, 200)),
                CancellationToken::new(),
            )
            .unwrap();
    }
    let cancel = CancellationToken::new();
    let scope = scope(&cancel);
    let repository = world.clone_of("a");
    let fanned = block(children.run(&Attempt {
        authority: &authority,
        scope: &scope,
        repository: &repository,
        clock: clock.as_ref(),
        lease: &lease,
        account: None,
        term_ms: SHORT_TERM_MS,
        contents: &FactContents::default(),
    }));
    let fanned = match fanned {
        Ok(fanned) => fanned,
        Err(error) => panic!("the fan-out outlasts its term: {error}"),
    };
    assert!(
        clock.now_ms() >= lease.expires_at_ms() + TICK_MS,
        "the children ran past the first term"
    );
    assert_eq!(fanned.lease.epoch(), lease.epoch());
    assert!(fanned.lease.expires_at_ms() > clock.now_ms());
    let record = observe(&authority);
    let epochs: Vec<u64> = record
        .record()
        .slots
        .iter()
        .map(|entry| entry.epoch)
        .collect();
    assert_eq!(epochs, vec![lease.epoch(); 3]);
    assert_eq!(
        record.record().leases[0].epoch,
        lease.epoch(),
        "renewal keeps the admitted epoch"
    );
}

#[test]
fn an_account_of_another_envelope_is_refused_before_any_child_runs() {
    let world = World::new();
    let authority = world.authority("a");
    let clock = Arc::new(TestClock::at(ACQUIRED_AT));
    let (lease, head) = leased(&authority, clock.as_ref(), None, OWNER);
    let head = accounted(&authority, clock.as_ref(), &head, lease.generation());
    let head = reserved_as(
        &authority,
        clock.as_ref(),
        &lease,
        &head,
        spent(4, 400),
        "foreign",
    );
    let first = envelope_id(lease.generation(), lease.epoch(), "foreign");
    let cancel = CancellationToken::new();
    let account = RequestAccount::open(
        &head,
        &lease,
        first,
        Metering::Tokens(contract()),
        clock.clone(),
        &cancel,
    )
    .unwrap();
    let head = settled_envelope(&authority, clock.as_ref(), &lease, &head, first);
    let head = reserved_as(
        &authority,
        clock.as_ref(),
        &lease,
        &head,
        spent(4, 400),
        "second",
    );
    let second = envelope_id(lease.generation(), lease.epoch(), "second");
    let shared = SharedEnvelope::open(head.record(), &lease, second).unwrap();
    let lanes = fan_out(
        SEGMENT,
        1,
        step(
            "variant",
            Variant {
                cancelling: CancellationToken::new(),
            },
        )
        .unwrap(),
    )
    .unwrap();
    let mut children = Children::new(parent(&tournament(), spent(4, 400), shared), lanes).unwrap();
    children
        .add(
            "accepted".to_string(),
            bounds(spent(1, 100)),
            CancellationToken::new(),
        )
        .unwrap();
    let scope = scope(&cancel);
    let repository = world.clone_of("a");
    let refused = block(children.run(&Attempt {
        authority: &authority,
        scope: &scope,
        repository: &repository,
        clock: clock.as_ref(),
        lease: &lease,
        account: Some(&account),
        term_ms: TERM_MS,
        contents: &FactContents::default(),
    }));
    match refused {
        Err(FanOutError::ForeignAccount {
            account: named,
            envelope: shared_id,
        }) => {
            assert_eq!((named, shared_id), (first, second))
        }
        other => panic!(
            "an account of another envelope is refused: {:?}",
            other.err()
        ),
    }
    assert!(observe(&authority).record().slots.is_empty());
}

#[test]
fn an_early_refusal_still_records_the_children_already_running() {
    let world = World::new();
    let authority = world.authority("a");
    let clock = Arc::new(TestClock::at(ACQUIRED_AT));
    let (lease, head) = leased(&authority, clock.as_ref(), None, OWNER);
    let head = accounted(&authority, clock.as_ref(), &head, lease.generation());
    let head = reserved_as(
        &authority,
        clock.as_ref(),
        &lease,
        &head,
        spent(4, 400),
        "early",
    );
    let envelope = envelope_id(lease.generation(), lease.epoch(), "early");
    let shared = SharedEnvelope::open(head.record(), &lease, envelope).unwrap();
    let cancel = CancellationToken::new();
    let account = RequestAccount::open(
        &head,
        &lease,
        envelope,
        Metering::Tokens(contract()),
        clock.clone(),
        &cancel,
    )
    .unwrap();
    let elsewhere = account.withhold(spent(1, 100)).unwrap();
    let lanes = fan_out(SEGMENT, 2, step("variant", Slow).unwrap()).unwrap();
    let mut children = Children::new(parent(&tournament(), spent(4, 400), shared), lanes).unwrap();
    for name in ["slow", "second"] {
        children
            .add(
                name.to_string(),
                bounds(spent(2, 200)),
                CancellationToken::new(),
            )
            .unwrap();
    }
    let scope = scope(&cancel);
    let repository = world.clone_of("a");
    let refused = block(children.run(&Attempt {
        authority: &authority,
        scope: &scope,
        repository: &repository,
        clock: clock.as_ref(),
        lease: &lease,
        account: Some(&account),
        term_ms: TERM_MS,
        contents: &FactContents::default(),
    }));
    drop(elsewhere);
    match refused {
        Err(FanOutError::Share { slot, .. }) => assert_eq!(slot, "variants/1"),
        other => panic!("the second share is refused: {:?}", other.err()),
    }
    let recorded: Vec<(String, bool)> = observe(&authority)
        .record()
        .slots
        .iter()
        .map(|entry| {
            (
                entry.key.node.as_str().to_string(),
                matches!(entry.outcome, SlotRecord::Accepted { .. }),
            )
        })
        .collect();
    assert_eq!(
        recorded,
        vec![("variants/0".to_string(), true)],
        "the child that was running when the fan-out stopped keeps its accepted outcome"
    );
}

#[test]
fn a_plan_run_without_a_record_applies_the_declared_join_policy_inline() {
    let plan = |required| {
        let lanes = fan_out(
            SEGMENT,
            3,
            step(
                "variant",
                Variant {
                    cancelling: CancellationToken::new(),
                },
            )
            .unwrap(),
        )
        .unwrap();
        let policy = JoinPolicy::new(required, Partial::Sufficient, Selection::Every).unwrap();
        Plan::new(
            vec![
                "accepted".to_string(),
                "rejected".to_string(),
                "kept".to_string(),
            ],
            lanes.join_with("join", policy, Tally).unwrap(),
        )
    };
    let passed = plan(2).run().unwrap();
    assert_eq!(
        passed.output,
        vec!["accepted".to_string(), "kept".to_string()]
    );
    match plan(3).run() {
        Err(PlanError::JoinNotMet {
            path,
            required,
            accepted,
        }) => assert_eq!((path.as_str(), required, accepted), (SEGMENT, 3, 2)),
        other => panic!("three successes cannot be met: {:?}", other.err()),
    }
}

struct Tally;

impl PureStep for Tally {
    type Input = Vec<Scored>;
    type Output = Vec<String>;

    fn requirements(&self) -> ContractRequirements {
        requirements(vec![])
    }

    fn run(&self, scored: Vec<Scored>) -> Result<Vec<String>, StepFailure> {
        Ok(scored.into_iter().map(|scored| scored.variant).collect())
    }
}

const DRAIN_PAUSE: Duration = Duration::from_millis(400);

#[test]
fn children_drained_after_an_early_refusal_renew_the_lease_and_keep_their_outcomes() {
    let world = World::new();
    let authority = world.authority("a");
    let clock = Arc::new(TestClock::at(ACQUIRED_AT));
    let (lease, head) = leased_for(&authority, clock.as_ref(), None, OWNER, SHORT_TERM_MS);
    let head = accounted(&authority, clock.as_ref(), &head, lease.generation());
    let head = reserved_as(
        &authority,
        clock.as_ref(),
        &lease,
        &head,
        spent(4, 400),
        "drain",
    );
    let envelope = envelope_id(lease.generation(), lease.epoch(), "drain");
    let shared = SharedEnvelope::open(head.record(), &lease, envelope).unwrap();
    let cancel = CancellationToken::new();
    let account = RequestAccount::open(
        &head,
        &lease,
        envelope,
        Metering::Tokens(contract()),
        clock.clone(),
        &cancel,
    )
    .unwrap();
    let elsewhere = account.withhold(spent(1, 100)).unwrap();
    let lanes = fan_out(
        SEGMENT,
        2,
        step(
            "variant",
            Outlasting {
                clock: clock.clone(),
            },
        )
        .unwrap(),
    )
    .unwrap();
    let mut children = Children::new(parent(&tournament(), spent(4, 400), shared), lanes).unwrap();
    for name in ["slow", "second"] {
        children
            .add(
                name.to_string(),
                bounds(spent(2, 200)),
                CancellationToken::new(),
            )
            .unwrap();
    }
    let scope = scope(&cancel);
    let repository = world.clone_of("a");
    let refused = block(children.run(&Attempt {
        authority: &authority,
        scope: &scope,
        repository: &repository,
        clock: clock.as_ref(),
        lease: &lease,
        account: Some(&account),
        term_ms: SHORT_TERM_MS,
        contents: &FactContents::default(),
    }));
    drop(elsewhere);
    match refused {
        Err(FanOutError::Share { slot, .. }) => assert_eq!(slot, "variants/1"),
        other => panic!("the second share is refused: {:?}", other.err()),
    }
    assert!(
        clock.now_ms() > lease.expires_at_ms(),
        "the drained child ran past the first term"
    );
    let record = observe(&authority);
    let recorded: Vec<(String, bool, u64)> = record
        .record()
        .slots
        .iter()
        .map(|entry| {
            (
                entry.key.node.as_str().to_string(),
                matches!(entry.outcome, SlotRecord::Accepted { .. }),
                entry.epoch,
            )
        })
        .collect();
    assert_eq!(
        recorded,
        vec![("variants/0".to_string(), true, lease.epoch())],
        "the drain renews the lease while it waits, so the outcome is still recorded"
    );
    assert_eq!(record.record().leases[0].epoch, lease.epoch());
}

struct Outlasting {
    clock: Arc<TestClock>,
}

impl PureStep for Outlasting {
    type Input = String;
    type Output = Scored;

    fn requirements(&self) -> ContractRequirements {
        requirements(vec![])
    }

    fn run(&self, variant: String) -> Result<Scored, StepFailure> {
        if variant == "slow" {
            self.clock.advance(TICK_MS);
            std::thread::sleep(DRAIN_PAUSE);
            self.clock.advance(TICK_MS);
        }
        Ok(Scored { variant, score: 4 })
    }
}

struct Ticking {
    clock: Arc<TestClock>,
}

impl PureStep for Ticking {
    type Input = String;
    type Output = Scored;

    fn requirements(&self) -> ContractRequirements {
        requirements(vec![])
    }

    fn run(&self, variant: String) -> Result<Scored, StepFailure> {
        self.clock.advance(TICK_MS);
        Ok(Scored { variant, score: 1 })
    }
}

struct Slow;

impl PureStep for Slow {
    type Input = String;
    type Output = Scored;

    fn requirements(&self) -> ContractRequirements {
        requirements(vec![])
    }

    fn run(&self, variant: String) -> Result<Scored, StepFailure> {
        if variant == "slow" {
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok(Scored { variant, score: 3 })
    }
}

#[test]
#[ignore = "run by the restart lane in its own process"]
fn fan_out_restart() {
    let Ok(order) = std::env::var(ORDER) else {
        return;
    };
    let order: Value = serde_json::from_str(&order).unwrap();
    let clone = PathBuf::from(order["clone"].as_str().unwrap());
    let remote = order["remote"].as_str().unwrap().to_string();
    let variants: Vec<String> = serde_json::from_value(order["variants"].clone()).unwrap();
    let required: Vec<u32> = serde_json::from_value(order["required_successes"].clone()).unwrap();
    let authority = open_authority(&clone, &remote);
    let clock = TestClock::at(RESTARTED_AT);
    let observed = observe(&authority);
    let (lease, head) = leased(&authority, &clock, Some(&observed), SUCCESSOR);
    let head = accounted(&authority, &clock, &head, lease.generation());
    let head = reserved(&authority, &clock, &lease, &head, spent(6, 600));
    let envelope = envelope_id(lease.generation(), lease.epoch(), ENVELOPE);
    let shared = SharedEnvelope::open(head.record(), &lease, envelope).unwrap();
    let fanned = fanned_out(&authority, &clone, &clock, &lease, shared, &variants);
    let report = json!({
        "epoch": lease.epoch(),
        "admitted": admitted(&fanned),
        "slots": outcomes(&fanned),
        "joins": joins(&fanned, &required),
    });
    std::fs::write(order["report"].as_str().unwrap(), report.to_string()).unwrap();
}

fn exercise(input: Value) -> Value {
    let variants: Vec<String> = serde_json::from_value(input["variants"].clone()).unwrap();
    let required: Vec<u32> = serde_json::from_value(input["required_successes"].clone()).unwrap();
    let restart = input["restart"].as_bool().unwrap();
    let world = World::new();
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, OWNER);
    let head = accounted(&authority, &clock, &head, lease.generation());
    let head = reserved(&authority, &clock, &lease, &head, spent(6, 600));
    let envelope = envelope_id(lease.generation(), lease.epoch(), ENVELOPE);
    let shared = SharedEnvelope::open(head.record(), &lease, envelope).unwrap();
    let first = fanned_out(
        &authority,
        &world.clone_of("a"),
        &clock,
        &lease,
        shared,
        &variants,
    );
    let first_report = json!({
        "admitted": admitted(&first),
        "slots": outcomes(&first),
        "joins": joins(&first, &required),
    });

    let refusals = refusals(shared);
    let refusals_echo_no_path = refusals.iter().all(|(_, text)| {
        !text.contains(world.dir.path().to_str().unwrap()) && !text.contains("remote.git")
    });
    let refusals: serde_json::Map<String, Value> = refusals
        .iter()
        .map(|(name, _)| name.clone())
        .map(|(case, outcome)| (case, json!(outcome)))
        .collect();
    let within_parent_accepted = refusals["within_parent"] == json!("accepted");
    let expansions_refused = [
        ("absent_effect", "authority:absent"),
        ("weaker_human_decision", "authority:broader"),
        ("broader_resource", "grant:claim"),
        ("broader_pool", "grant:pool"),
        ("broader_budget", "grant:budget"),
        ("past_the_bound", "bound"),
        ("beyond_the_envelope", "envelope"),
    ]
    .iter()
    .all(|(case, refusal)| refusals[*case] == json!(refusal));

    if !restart {
        return json!({
            "first": first_report,
            "refusals": refusals,
            "refusals_echo_no_path": refusals_echo_no_path,
            "child_authority_expansion_refused": within_parent_accepted && expansions_refused,
        });
    }

    let report = world.dir.path().join("restart.json");
    let order = json!({
        "clone": world.clone_of("b"),
        "remote": world.remote,
        "variants": variants,
        "required_successes": required,
        "report": report,
    });
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "fan_out_restart",
            "--exact",
            "--ignored",
            "--nocapture",
            "--quiet",
            "--test-threads=1",
        ])
        .env(ORDER, order.to_string())
        .status()
        .unwrap();
    assert!(status.success(), "the restart process ended {status}");
    let restarted: Value =
        serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();

    let held = observe(&authority);
    let generation = lease.generation();
    let mut entries: Vec<_> = held
        .record()
        .slots
        .iter()
        .filter(|entry| entry.key.generation == generation)
        .collect();
    entries.sort_by(|left, right| left.key.node.cmp(&right.key.node));
    let record: Vec<Value> = entries
        .into_iter()
        .map(|entry| {
            let state = match &entry.outcome {
                SlotRecord::Accepted { .. } => "accepted",
                SlotRecord::Rejected { .. } => "rejected",
                SlotRecord::Cancelled { .. } => "cancelled",
            };
            json!([entry.key.node.as_str(), state, entry.epoch])
        })
        .collect();
    let accepted_binding = held
        .record()
        .slots
        .iter()
        .find_map(|entry| match &entry.outcome {
            SlotRecord::Accepted { output } => held
                .record()
                .outputs
                .iter()
                .find(|binding| binding.id() == *output)
                .cloned(),
            _ => None,
        });
    let accepted_output_retained = accepted_binding.is_some_and(|binding| {
        block(authority.unretained(
            held.revision(),
            &binding.artifacts,
            &CancellationToken::new(),
        ))
        .unwrap()
        .is_empty()
    });

    let first_slots = &first_report["slots"];
    let restart_slots = &restarted["slots"];
    let accepted_in = |slots: &Value| {
        slots
            .as_array()
            .unwrap()
            .iter()
            .find(|slot| slot.get("accepted").is_some())
            .cloned()
    };
    let accepted_sibling_retained = accepted_in(first_slots).is_some()
        && accepted_in(first_slots) == accepted_in(restart_slots)
        && !restarted["admitted"]
            .as_array()
            .unwrap()
            .iter()
            .any(|slot| {
                Some(slot)
                    == accepted_in(first_slots)
                        .as_ref()
                        .map(|found| &found["slot"])
            })
        && accepted_output_retained;
    let kinds = |slots: &Value| -> Vec<String> {
        slots
            .as_array()
            .unwrap()
            .iter()
            .map(|slot| {
                ["accepted", "rejected", "cancelled", "unstarted"]
                    .into_iter()
                    .find(|kind| slot.get(*kind).is_some())
                    .unwrap_or("absent")
                    .to_string()
            })
            .collect()
    };
    let all_results_visible = restart_slots == first_slots
        && kinds(restart_slots) == variants
        && record.len() == variants.len();
    let joined = |count: &str| restarted["joins"][count].clone();
    let one_success_join_passes = joined("1")
        .get("passed")
        .and_then(Value::as_array)
        .is_some_and(|selected| {
            selected.len() == 1
                && Some(&selected[0][1])
                    == accepted_in(restart_slots)
                        .as_ref()
                        .map(|found| &found["accepted"])
        });
    let two_success_join_suspends = joined("2").get("suspended").is_some_and(|suspended| {
        suspended["accepted"] == json!(1) && suspended["required"] == json!(2)
    });

    json!({
        "first": first_report,
        "restart": restarted,
        "record": record,
        "accepted_output_retained": accepted_output_retained,
        "refusals": refusals,
        "refusals_echo_no_path": refusals_echo_no_path,
        "accepted_sibling_retained": accepted_sibling_retained,
        "all_results_visible": all_results_visible,
        "one_success_join_passes": one_success_join_passes,
        "two_success_join_suspends": two_success_join_suspends,
        "child_authority_expansion_refused": within_parent_accepted && expansions_refused,
    })
}

fn fanned_out(
    authority: &RecordAuthority,
    repository: &Path,
    clock: &TestClock,
    lease: &AdmissionLease,
    envelope: SharedEnvelope,
    variants: &[String],
) -> Fanned<Scored> {
    let cancelling = CancellationToken::new();
    let lanes = fan_out(
        SEGMENT,
        variants.len() as u32,
        step(
            "variant",
            Variant {
                cancelling: cancelling.clone(),
            },
        )
        .unwrap(),
    )
    .unwrap();
    let mut children =
        Children::new(parent(&tournament(), spent(6, 600), envelope), lanes).unwrap();
    for variant in variants {
        let cancel = match variant.as_str() {
            "cancelled" => cancelling.clone(),
            _ => CancellationToken::new(),
        };
        children
            .add(variant.clone(), bounds(spent(2, 200)), cancel)
            .unwrap();
    }
    let cancel = CancellationToken::new();
    let scope = scope(&cancel);
    block(children.run(&Attempt {
        authority,
        scope: &scope,
        repository,
        clock,
        lease,
        account: None,
        term_ms: TERM_MS,
        contents: &FactContents::default(),
    }))
    .unwrap()
}

fn refusals(envelope: SharedEnvelope) -> Vec<((String, String), String)> {
    let parent_capability = tournament();
    let mut cases = Vec::new();
    let mut attempt =
        |case: &str, lanes: FanOut<String, Scored>, budget: Spent, children: &[Bounds]| {
            let outcome = Children::new(parent(&parent_capability, budget, envelope), lanes)
                .and_then(|mut fanned| {
                    for (index, bounds) in children.iter().enumerate() {
                        fanned.add(
                            format!("child-{index}"),
                            bounds.clone(),
                            CancellationToken::new(),
                        )?;
                    }
                    Ok(())
                });
            let (name, text) = match outcome {
                Ok(()) => ("accepted".to_string(), String::new()),
                Err(error) => (refusal_name(&error), error.to_string()),
            };
            cases.push(((case.to_string(), name), text));
        };
    let plain = |bound: u32| {
        fan_out(
            SEGMENT,
            bound,
            step(
                "variant",
                Variant {
                    cancelling: CancellationToken::new(),
                },
            )
            .unwrap(),
        )
        .unwrap()
    };
    let effecting = |minimum| {
        fan_out(
            SEGMENT,
            2,
            step(
                "comment",
                Comment {
                    effect: TRACKER_COMMENT,
                    minimum,
                },
            )
            .unwrap(),
        )
        .unwrap()
    };
    let unknown = || {
        fan_out(
            SEGMENT,
            2,
            step(
                "comment",
                Comment {
                    effect: "tracker.transition",
                    minimum: HumanDecisionRequirement::Human,
                },
            )
            .unwrap(),
        )
        .unwrap()
    };
    let budget = spent(6, 600);
    let fair = bounds(spent(2, 200));
    attempt(
        "within_parent",
        effecting(HumanDecisionRequirement::Human),
        budget,
        &[fair.clone(), fair.clone()],
    );
    attempt(
        "absent_effect",
        unknown(),
        budget,
        std::slice::from_ref(&fair),
    );
    attempt(
        "weaker_human_decision",
        effecting(HumanDecisionRequirement::Automatic),
        budget,
        std::slice::from_ref(&fair),
    );
    attempt(
        "broader_resource",
        plain(2),
        budget,
        &[Bounds {
            claims: vec![claim(ResourceKind::Workspace, "repo", Access::Write)],
            ..fair.clone()
        }],
    );
    attempt(
        "broader_pool",
        plain(2),
        budget,
        &[Bounds {
            pools: pools(4, 0, 0),
            ..fair.clone()
        }],
    );
    attempt(
        "broader_budget",
        plain(3),
        budget,
        &[fair.clone(), fair.clone(), bounds(spent(3, 300))],
    );
    attempt(
        "past_the_bound",
        plain(2),
        budget,
        &[fair.clone(), fair.clone(), fair.clone()],
    );
    attempt("beyond_the_envelope", plain(2), spent(7, 600), &[]);
    cases
}

fn refusal_name(error: &FanOutError) -> String {
    match error {
        FanOutError::AuthorityBeyondParent { granted: None, .. } => "authority:absent",
        FanOutError::AuthorityBeyondParent {
            granted: Some(_), ..
        } => "authority:broader",
        FanOutError::BeyondGrant(SchedulerError::ClaimBeyondGrant { .. }) => "grant:claim",
        FanOutError::BeyondGrant(SchedulerError::PoolBeyondGrant { .. }) => "grant:pool",
        FanOutError::BeyondGrant(SchedulerError::BudgetBeyondGrant { .. }) => "grant:budget",
        FanOutError::BoundExceeded { .. } => "bound",
        FanOutError::BudgetBeyondEnvelope { .. } => "envelope",
        _ => "other",
    }
    .to_string()
}

fn admitted(fanned: &Fanned<Scored>) -> Value {
    json!(fanned
        .admitted
        .iter()
        .map(NodeId::as_str)
        .collect::<Vec<_>>())
}

fn outcomes(fanned: &Fanned<Scored>) -> Value {
    json!(fanned
        .slots
        .iter()
        .map(|result| {
            let slot = result.slot.as_str();
            match &result.outcome {
                SlotOutcome::Accepted(scored) => json!({"slot": slot, "accepted": scored}),
                SlotOutcome::Rejected { reason } => json!({"slot": slot, "rejected": reason}),
                SlotOutcome::Cancelled { reason } => json!({"slot": slot, "cancelled": reason}),
                SlotOutcome::Unstarted(state) => {
                    json!({"slot": slot, "unstarted": format!("{state:?}")})
                }
            }
        })
        .collect::<Vec<_>>())
}

fn joins(fanned: &Fanned<Scored>, required: &[u32]) -> Value {
    json!(required
        .iter()
        .map(|count| {
            let policy = JoinPolicy::new(*count, Partial::Sufficient, Selection::Every).unwrap();
            (count.to_string(), summary(&policy.join(&fanned.slots)))
        })
        .collect::<serde_json::Map<String, Value>>())
}

fn summary(joined: &Joined<Scored>) -> Value {
    let paths = |slots: &[NodeId]| {
        slots
            .iter()
            .map(|slot| slot.as_str().to_string())
            .collect::<Vec<_>>()
    };
    match joined {
        Joined::Passed { selected } => json!({"passed": selected
            .iter()
            .map(|(slot, scored)| json!([slot.as_str(), scored]))
            .collect::<Vec<_>>()}),
        Joined::Suspended {
            required,
            accepted,
            open,
        } => {
            json!({"suspended": {"required": required, "accepted": accepted, "open": paths(open)}})
        }
        Joined::Unreachable {
            required,
            accepted,
            rejected,
        } => {
            json!({"unreachable": {"required": required, "accepted": accepted, "rejected": paths(rejected)}})
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Scored {
    variant: String,
    score: u32,
}

struct Variant {
    cancelling: CancellationToken,
}

impl PureStep for Variant {
    type Input = String;
    type Output = Scored;

    fn requirements(&self) -> ContractRequirements {
        requirements(vec![])
    }

    fn run(&self, variant: String) -> Result<Scored, StepFailure> {
        match variant.as_str() {
            "rejected" => Err(StepFailure(format!(
                "the candidate `{variant}` failed its acceptance check"
            ))),
            "cancelled" => {
                self.cancelling.cancel();
                Ok(Scored {
                    score: variant.len() as u32,
                    variant,
                })
            }
            _ => Ok(Scored {
                score: variant.len() as u32,
                variant,
            }),
        }
    }
}

struct Comment {
    effect: &'static str,
    minimum: HumanDecisionRequirement,
}

impl PureStep for Comment {
    type Input = String;
    type Output = Scored;

    fn requirements(&self) -> ContractRequirements {
        requirements(vec![EffectAuthority {
            effect: EffectName::shipped(self.effect),
            minimum: self.minimum,
        }])
    }

    fn run(&self, variant: String) -> Result<Scored, StepFailure> {
        Ok(Scored { variant, score: 0 })
    }
}

struct Meeting {
    expected: usize,
    held: Mutex<Vec<Spent>>,
    together: Condvar,
    account: RequestAccount,
}

impl Meeting {
    fn new(expected: usize, account: RequestAccount) -> Meeting {
        Meeting {
            expected,
            held: Mutex::new(Vec::new()),
            together: Condvar::new(),
            account,
        }
    }

    fn meet(&self) -> bool {
        let mut held = self.held.lock().unwrap();
        held.push(self.account.statement().held);
        self.together.notify_all();
        let (held, _) = self
            .together
            .wait_timeout_while(held, MEETING, |held| held.len() < self.expected)
            .unwrap();
        held.len() >= self.expected
    }

    fn held(&self) -> Vec<Spent> {
        self.held.lock().unwrap().clone()
    }
}

struct Meet(Arc<Meeting>);

impl PureStep for Meet {
    type Input = String;
    type Output = Scored;

    fn requirements(&self) -> ContractRequirements {
        requirements(vec![])
    }

    fn run(&self, variant: String) -> Result<Scored, StepFailure> {
        match self.0.meet() {
            true => Ok(Scored { variant, score: 2 }),
            false => Err(StepFailure(format!("`{variant}` ran alone"))),
        }
    }
}

struct Tournament;

impl CapabilityDefinition for Tournament {
    type Input = Vec<String>;
    type Output = Vec<Scored>;

    fn compose(&self, _input: Vec<String>) -> Result<Plan<Vec<Scored>>, PlanError> {
        unreachable!("the fixture capability only names the parent authority")
    }

    fn descriptor() -> CapabilityDescriptor {
        CapabilityDescriptor::of::<Tournament>(
            CapabilityId("fixture.tournament"),
            1,
            requirements(vec![EffectAuthority {
                effect: EffectName::shipped(TRACKER_COMMENT),
                minimum: HumanDecisionRequirement::Human,
            }]),
        )
    }
}

fn tournament() -> CapabilityDescriptor {
    Tournament::descriptor()
}

fn requirements(authority: Vec<EffectAuthority>) -> ContractRequirements {
    ContractRequirements {
        facts: vec![],
        authority,
        resources: vec![],
        acceptance: "the candidate is scored".to_string(),
    }
}

fn parent(
    capability: &CapabilityDescriptor,
    budget: Spent,
    envelope: SharedEnvelope,
) -> Parent<'_> {
    Parent {
        capability,
        claims: vec![claim(ResourceKind::Workspace, "repo", Access::Read)],
        pools: pools(3, 0, 0),
        budget,
        envelope,
    }
}

fn bounds(budget: Spent) -> Bounds {
    Bounds {
        claims: vec![claim(ResourceKind::Workspace, "repo", Access::Read)],
        pools: pools(1, 0, 0),
        budget,
    }
}

fn claim(kind: ResourceKind, name: &str, access: Access) -> Claim {
    Claim {
        resource: Resource::new(kind, name).unwrap(),
        access,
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

fn slot(index: u32) -> NodeId {
    NodeId::parse(&format!("{SEGMENT}/{index}")).unwrap()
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

fn leased(
    authority: &RecordAuthority,
    clock: &dyn Clock,
    observed: Option<&RecordHead>,
    owner: &str,
) -> (AdmissionLease, RecordHead) {
    leased_for(authority, clock, observed, owner, TERM_MS)
}

fn leased_for(
    authority: &RecordAuthority,
    clock: &dyn Clock,
    observed: Option<&RecordHead>,
    owner: &str,
    term_ms: u64,
) -> (AdmissionLease, RecordHead) {
    let generation = GenerationId::of(
        &RequestKey::derive(authority.work(), "score the candidates", &[], &[]).unwrap(),
    );
    match block(acquire(
        authority,
        &scope(&CancellationToken::new()),
        clock,
        observed,
        generation,
        owner,
        term_ms,
    )) {
        Ok(Proceeded::Ran(Admitted { lease, head })) => (lease, head),
        other => panic!("{owner} acquires the lease: {other:?}"),
    }
}

fn accounted(
    authority: &RecordAuthority,
    clock: &dyn Clock,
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

fn reserved(
    authority: &RecordAuthority,
    clock: &dyn Clock,
    lease: &AdmissionLease,
    head: &RecordHead,
    allowance: Spent,
) -> RecordHead {
    reserved_as(authority, clock, lease, head, allowance, ENVELOPE)
}

fn reserved_as(
    authority: &RecordAuthority,
    clock: &dyn Clock,
    lease: &AdmissionLease,
    head: &RecordHead,
    allowance: Spent,
    label: &str,
) -> RecordHead {
    let cancel = CancellationToken::new();
    match block(reserve(
        authority,
        &scope(&cancel),
        clock,
        lease,
        head,
        EnvelopeRequest {
            label: label.to_string(),
            purpose: Purpose::Implementation,
            allowance: Reservation {
                calls: allowance.calls,
                processed_tokens: allowance.processed_tokens,
                cost: None,
            },
        },
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("the attempt envelope is reserved: {other:?}"),
    }
}

fn settled_envelope(
    authority: &RecordAuthority,
    clock: &dyn Clock,
    lease: &AdmissionLease,
    head: &RecordHead,
    envelope: Digest,
) -> RecordHead {
    let cancel = CancellationToken::new();
    let settled = block(settle(
        authority,
        &scope(&cancel),
        clock,
        lease,
        head,
        envelope,
        EnvelopeUse::Measured(spent(0, 0)),
    ));
    assert!(matches!(settled, Ok(Proceeded::Ran(_))), "{settled:?}");
    observe(authority)
}

struct TestClock(AtomicU64);

impl TestClock {
    fn at(now_ms: u64) -> TestClock {
        TestClock(AtomicU64::new(now_ms))
    }

    fn advance(&self, by_ms: u64) {
        self.0.fetch_add(by_ms, Ordering::SeqCst);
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
        for clone in ["a", "b"] {
            git(
                dir.path(),
                &["clone", "-q", path(&remote), path(&dir.path().join(clone))],
            );
        }
        World { dir, remote }
    }

    fn clone_of(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn authority(&self, clone: &str) -> RecordAuthority {
        open_authority(&self.clone_of(clone), path(&self.remote))
    }
}

fn open_authority(clone: &Path, remote: &str) -> RecordAuthority {
    let git = GitCli::new(
        PathBuf::from("git"),
        String::new(),
        "FIDDLE_GITHUB_TOKEN",
        PATIENT,
    );
    let invocation = INVOCATION.parse::<InvocationRef>().unwrap();
    block(RecordAuthority::open(
        clone,
        remote,
        NAMESPACE,
        WorkKey::derive("fiddle", &invocation).unwrap(),
        git,
        &CancellationToken::new(),
    ))
    .unwrap()
}

fn observe(authority: &RecordAuthority) -> RecordHead {
    block(authority.read(&CancellationToken::new()))
        .unwrap()
        .unwrap()
}

fn scope(cancel: &CancellationToken) -> RecordScope<'_> {
    RecordScope {
        capability: CapabilityId("record.fan_out"),
        project: "fiddle",
        invocation_ref: INVOCATION,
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
