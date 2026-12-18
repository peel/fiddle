use std::future::Future;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use std::time::{Duration, Instant};
use tokio::sync::Notify;

use fiddle_runtime::core::{
    CapabilityId, DeploymentRule, Digest, EffectName, GenerationId, InvocationRef, RequestKey,
    WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::claim::{
    run, ArrivalBarred, ClaimError, ClaimOutcome, ClaimPhase, Claimed, ClaimedEffect, Delivery,
    DispatchBar, Inspection,
};
use fiddle_runtime::factory::lease::{acquire, Admitted, ClaimRequest, Clock, LeaseError};
use fiddle_runtime::factory::record::{CompareResult, RecordHead, WorkRecord};
use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
use fiddle_runtime::git::GitCli;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const WORKER: &str = "FIDDLE_CLAIM_WORKER";
const NAMESPACE: &str = "fiddle/meta";
const PATIENT: Duration = Duration::from_secs(60);
const ROUNDS: u64 = 20;
const TERM_MS: u64 = 10_000;
const ACQUIRED_AT: u64 = 1_000;
const SUCCEEDED_AT: u64 = ACQUIRED_AT + TERM_MS + 1_000;
const PAYLOAD: &str = "comment-body";

#[test]
fn persist_effect_claims_before_dispatch_and_preserve_unknown_delivery() {
    let measured = exercise(
        json!({"kill_after":"dispatch-before-receipt","lease_expired":true,"sink_inspectable":false}),
    );
    println!("{measured}");
    assert_eq!(measured["sink_dispatches"], json!(1));
    assert_eq!(measured["successor_dispatches"], json!(0));
    assert_eq!(measured["phase"], json!("unknown"));
    assert_eq!(measured["outcome"], json!("suspended"));
    assert_eq!(measured["payload_conflict_refused"], json!(true));
    assert_eq!(measured["expiry_releases_applying"], json!(false));
    assert_eq!(
        measured["phase_at_dispatch"],
        json!("applying"),
        "{measured}"
    );
    assert_eq!(
        measured["phase_after_kill"],
        json!("applying"),
        "{measured}"
    );
    assert_eq!(
        measured["killed_during_dispatch"],
        json!(true),
        "{measured}"
    );
    assert_eq!(measured["successor_epoch"], json!(2), "{measured}");
    assert_eq!(
        measured["inspection_names_the_claim"],
        json!(true),
        "{measured}"
    );
    assert_eq!(measured["rounds_run"], json!(ROUNDS), "{measured}");
}

#[test]
fn a_successor_observes_a_receipt_an_inspectable_destination_holds() {
    let measured = exercise(json!({
        "kill_after":"dispatch-before-receipt",
        "lease_expired":true,
        "sink_inspectable":true,
        "rounds":3,
    }));
    println!("{measured}");
    assert_eq!(
        json!({
            "sink_dispatches": measured["sink_dispatches"],
            "successor_dispatches": measured["successor_dispatches"],
            "phase": measured["phase"],
            "outcome": measured["outcome"],
            "receipt": measured["receipt"],
            "payload_conflict_refused": measured["payload_conflict_refused"],
            "rounds_run": measured["rounds_run"],
        }),
        json!({
            "sink_dispatches": 1,
            "successor_dispatches": 0,
            "phase": "committed",
            "outcome": "observed",
            "receipt": "receipt-1",
            "payload_conflict_refused": true,
            "rounds_run": 3,
        })
    );
}

#[test]
fn a_refused_connection_proves_nothing_was_sent_and_permits_one_retry() {
    let world = World::new("jira:ISP-N");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let effect = HttpEffect::new(address, PAYLOAD);

    let refused = settle(block(run(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        &admitted.head,
        &admitted.lease,
        &request(&world.work, "effect", PAYLOAD, None),
        &effect,
    )));
    let after_refusal = world.claim_phases();
    let sink = Sink::start_at(address, Answer::Receipt, Some(world.probe()));
    let retried = settle(block(run(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        &observe(&authority),
        &admitted.lease,
        &request(&world.work, "effect", PAYLOAD, None),
        &effect,
    )));
    let again = settle(block(run(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        &observe(&authority),
        &admitted.lease,
        &request(&world.work, "effect", PAYLOAD, None),
        &effect,
    )));
    assert_eq!(
        json!({
            "refused": refused["outcome"],
            "after_refusal": after_refusal,
            "retried": retried["outcome"],
            "receipt": retried["receipt"],
            "again": again["outcome"],
            "sink_dispatches": sink.dispatches(),
            "phase_at_dispatch": sink.phases(),
            "remote": world.claim_phases(),
        }),
        json!({
            "refused": "not_sent",
            "after_refusal": ["proven_not_sent"],
            "retried": "dispatched",
            "receipt": "receipt-1",
            "again": "observed",
            "sink_dispatches": 1,
            "phase_at_dispatch": ["applying"],
            "remote": ["committed"],
        })
    );
}

#[test]
fn an_answer_that_never_arrives_is_unknown_and_is_never_redispatched() {
    let world = World::new("jira:ISP-U");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let sink = Sink::start(Answer::Close, Some(world.probe()));
    let effect = HttpEffect::new(sink.address, PAYLOAD);

    let first = settle(block(run(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        &admitted.head,
        &admitted.lease,
        &request(&world.work, "effect", PAYLOAD, None),
        &effect,
    )));
    let second = settle(block(run(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        &observe(&authority),
        &admitted.lease,
        &request(&world.work, "effect", PAYLOAD, None),
        &effect,
    )));
    assert_eq!(
        json!({
            "first": first["outcome"],
            "first_reason": first["reason"],
            "second": second["outcome"],
            "sink_dispatches": sink.dispatches(),
            "phase_at_dispatch": sink.phases(),
            "remote": world.claim_phases(),
        }),
        json!({
            "first": "suspended",
            "first_reason": "unresolved_effect",
            "second": "suspended",
            "sink_dispatches": 1,
            "phase_at_dispatch": ["applying"],
            "remote": ["unknown"],
        })
    );
}

#[test]
fn a_destination_that_proves_no_request_arrived_lets_recovery_dispatch_once() {
    let recover = |bar: Option<DispatchBar>| {
        let world = World::new("jira:ISP-R");
        let authority = world.authority("a");
        let clock = TestClock::at(ACQUIRED_AT);
        let admitted = admit(&authority, &clock, "worker");
        let sink = Sink::start(Answer::Receipt, Some(world.probe()));
        let effect = HttpEffect::new(sink.address, PAYLOAD);
        let applying = write_applying(
            &authority,
            &admitted.head,
            &request(&world.work, "effect", PAYLOAD, None),
            admitted.lease.epoch(),
            bar,
        );
        let recovered = settle(block(run(
            &authority,
            &scope(&CancellationToken::new()),
            &clock,
            &applying,
            &admitted.lease,
            &request(&world.work, "effect", PAYLOAD, None),
            &effect,
        )));
        json!({
            "recovered": recovered["outcome"],
            "receipt": recovered["receipt"],
            "inspections": sink.inspections(),
            "sink_dispatches": sink.dispatches(),
            "phase_at_dispatch": sink.phases(),
            "history": world.claim_history(),
        })
    };
    assert_eq!(
        json!({
            "past_its_deadline": recover(Some(DispatchBar::Deadline {
                at_ms: ACQUIRED_AT - 1,
            })),
            "unbarred": recover(None),
        }),
        json!({
            "past_its_deadline": {
                "recovered": "dispatched",
                "receipt": "receipt-1",
                "inspections": 1,
                "sink_dispatches": 1,
                "phase_at_dispatch": ["applying"],
                "history": [[], ["applying"], ["proven_not_sent"], ["applying"], ["committed"]],
            },
            "unbarred": {
                "recovered": "suspended",
                "receipt": null,
                "inspections": 1,
                "sink_dispatches": 0,
                "phase_at_dispatch": [],
                "history": [[], ["applying"], ["unknown"]],
            },
        })
    );
}

#[test]
fn a_stale_worker_neither_claims_nor_dispatches() {
    let world = World::new("jira:ISP-S");
    let old = world.authority("a");
    let new = world.authority("b");
    let clock = TestClock::at(ACQUIRED_AT);
    let first = admit(&old, &clock, "old");
    clock.set(SUCCEEDED_AT);
    let successor = admit(&new, &clock, "new");
    let sink = Sink::start(Answer::Receipt, None);
    let effect = HttpEffect::new(sink.address, PAYLOAD);

    let from_the_moved_head = settle(block(run(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &observe(&old),
        &first.lease,
        &request(&world.work, "effect", PAYLOAD, None),
        &effect,
    )));
    clock.set(ACQUIRED_AT + 1);
    let from_its_own_head = settle(block(run(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &first.head,
        &first.lease,
        &request(&world.work, "effect", PAYLOAD, None),
        &effect,
    )));
    assert_eq!(
        json!({
            "from_the_moved_head": from_the_moved_head["outcome"],
            "from_its_own_head": from_its_own_head["outcome"],
            "sink_dispatches": sink.dispatches(),
            "remote": world.claim_phases(),
            "successor_epoch": successor.lease.epoch(),
        }),
        json!({
            "from_the_moved_head": "superseded",
            "from_its_own_head": "conflict",
            "sink_dispatches": 0,
            "remote": [],
            "successor_epoch": 2,
        })
    );
}

#[test]
fn a_superseded_worker_neither_retries_nor_recovers_a_claim() {
    let world = World::new("jira:ISP-T");
    let old = world.authority("a");
    let new = world.authority("b");
    let clock = TestClock::at(ACQUIRED_AT);
    let first = admit(&old, &clock, "old");
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let refused = settle(block(run(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &first.head,
        &first.lease,
        &request(&world.work, "effect", PAYLOAD, None),
        &HttpEffect::new(address, PAYLOAD),
    )));
    let recorded = observe(&old);
    let written = write_applying(
        &old,
        &recorded,
        &in_flight(&world.work),
        first.lease.epoch(),
        None,
    );
    clock.set(SUCCEEDED_AT);
    let successor = admit(&new, &clock, "new");
    let sink = Sink::start_at(address, Answer::Receipt, None);
    let effect = HttpEffect::new(address, PAYLOAD);
    let stale_retry = settle(block(run(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &observe(&old),
        &first.lease,
        &request(&world.work, "effect", PAYLOAD, None),
        &effect,
    )));
    let stale_recovery = settle(block(run(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &observe(&old),
        &first.lease,
        &in_flight(&world.work),
        &effect,
    )));
    let after_stale = world.claim_phases();
    let successor_retry = settle(block(run(
        &new,
        &scope(&CancellationToken::new()),
        &clock,
        &observe(&new),
        &successor.lease,
        &request(&world.work, "effect", PAYLOAD, None),
        &effect,
    )));
    assert_eq!(
        json!({
            "refused": refused["outcome"],
            "in_flight_written": written.record().claims.len(),
            "stale_retry": stale_retry["outcome"],
            "stale_recovery": stale_recovery["outcome"],
            "after_stale": after_stale,
            "inspections_after_stale": sink.inspections(),
            "successor_retry": successor_retry["outcome"],
            "sink_dispatches": sink.dispatches(),
            "remote": world.claim_phases(),
        }),
        json!({
            "refused": "not_sent",
            "in_flight_written": 2,
            "stale_retry": "superseded",
            "stale_recovery": "superseded",
            "after_stale": ["proven_not_sent", "applying"],
            "inspections_after_stale": 0,
            "successor_retry": "dispatched",
            "sink_dispatches": 1,
            "remote": ["committed", "applying"],
        })
    );
}

#[test]
fn a_stale_inspection_that_lands_after_a_successor_claimed_again_writes_nothing() {
    let world = World::new("jira:ISP-A");
    let old = world.authority("a");
    let new = world.authority("b");
    let old_clock = TestClock::at(ACQUIRED_AT);
    let new_clock = TestClock::at(SUCCEEDED_AT);
    let first = admit(&old, &old_clock, "old");
    let sink = Sink::start(Answer::Receipt, Some(world.probe()));
    let claim = request(&world.work, "effect", PAYLOAD, None);
    let applying = write_applying(
        &old,
        &first.head,
        &claim,
        first.lease.epoch(),
        Some(DispatchBar::Deadline {
            at_ms: ACQUIRED_AT + TERM_MS,
        }),
    );
    let (paused, reclaimed, finished) = (Notify::new(), Notify::new(), Notify::new());
    let old_effect = Gated {
        inner: HttpEffect::new(sink.address, PAYLOAD),
        inspected: Some(Gate {
            tell: &paused,
            wait: &reclaimed,
        }),
        dispatching: None,
    };
    let new_effect = Gated {
        inner: HttpEffect::new(sink.address, PAYLOAD),
        inspected: None,
        dispatching: Some(Gate {
            tell: &reclaimed,
            wait: &finished,
        }),
    };
    let cancel = CancellationToken::new();
    let (stale, successor) = block(async {
        tokio::join!(
            async {
                let outcome = run(
                    &old,
                    &scope(&cancel),
                    &old_clock,
                    &applying,
                    &first.lease,
                    &claim,
                    &old_effect,
                )
                .await;
                finished.notify_one();
                settle(outcome)
            },
            async {
                paused.notified().await;
                let admitted = admit_async(&new, &new_clock, "new").await;
                let outcome = run(
                    &new,
                    &scope(&cancel),
                    &new_clock,
                    &admitted.head,
                    &admitted.lease,
                    &claim,
                    &new_effect,
                )
                .await;
                (settle(outcome), admitted)
            }
        )
    });
    let (successor, admitted) = successor;
    let again = settle(block(run(
        &new,
        &scope(&cancel),
        &new_clock,
        &observe(&new),
        &admitted.lease,
        &claim,
        &HttpEffect::new(sink.address, PAYLOAD),
    )));
    assert_eq!(
        json!({
            "stale": stale["outcome"],
            "successor": successor["outcome"],
            "receipt": successor["receipt"],
            "again": again["outcome"],
            "history": world.claim_epochs(),
            "sink_dispatches": sink.dispatches(),
        }),
        json!({
            "stale": "conflict",
            "successor": "dispatched",
            "receipt": "receipt-1",
            "again": "observed",
            "history": [
                [],
                [["applying", 1]],
                [["applying", 1]],
                [["proven_not_sent", 1]],
                [["applying", 2]],
                [["committed", 2]],
            ],
            "sink_dispatches": 1,
        })
    );
}

#[test]
fn a_stale_refused_connection_that_lands_after_a_successor_claimed_again_writes_nothing() {
    let world = World::new("jira:ISP-B");
    let old = world.authority("a");
    let new = world.authority("b");
    let old_clock = TestClock::at(ACQUIRED_AT);
    let new_clock = TestClock::at(SUCCEEDED_AT);
    let first = admit(&old, &old_clock, "old");
    let sink = Sink::start(Answer::Receipt, Some(world.probe()));
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let unreachable = closed.local_addr().unwrap();
    drop(closed);
    let claim = request(&world.work, "effect", PAYLOAD, None);
    let (paused, reclaimed, finished) = (Notify::new(), Notify::new(), Notify::new());
    let old_effect = Gated {
        inner: HttpEffect::barred(
            unreachable,
            PAYLOAD,
            Some(DispatchBar::Deadline {
                at_ms: ACQUIRED_AT + TERM_MS,
            }),
        ),
        inspected: None,
        dispatching: Some(Gate {
            tell: &paused,
            wait: &reclaimed,
        }),
    };
    let new_effect = Gated {
        inner: HttpEffect::new(sink.address, PAYLOAD),
        inspected: None,
        dispatching: Some(Gate {
            tell: &reclaimed,
            wait: &finished,
        }),
    };
    let cancel = CancellationToken::new();
    let (stale, successor) = block(async {
        tokio::join!(
            async {
                let outcome = run(
                    &old,
                    &scope(&cancel),
                    &old_clock,
                    &first.head,
                    &first.lease,
                    &claim,
                    &old_effect,
                )
                .await;
                finished.notify_one();
                settle(outcome)
            },
            async {
                paused.notified().await;
                let admitted = admit_async(&new, &new_clock, "new").await;
                let outcome = run(
                    &new,
                    &scope(&cancel),
                    &new_clock,
                    &admitted.head,
                    &admitted.lease,
                    &claim,
                    &new_effect,
                )
                .await;
                (settle(outcome), admitted)
            }
        )
    });
    let (successor, admitted) = successor;
    let again = settle(block(run(
        &new,
        &scope(&cancel),
        &new_clock,
        &observe(&new),
        &admitted.lease,
        &claim,
        &HttpEffect::new(sink.address, PAYLOAD),
    )));
    assert_eq!(
        json!({
            "stale": stale["outcome"],
            "successor": successor["outcome"],
            "receipt": successor["receipt"],
            "again": again["outcome"],
            "history": world.claim_epochs(),
            "sink_dispatches": sink.dispatches(),
        }),
        json!({
            "stale": "reclaimed",
            "successor": "dispatched",
            "receipt": "receipt-1",
            "again": "observed",
            "history": [
                [],
                [["prepared", 1]],
                [["applying", 1]],
                [["applying", 1]],
                [["proven_not_sent", 1]],
                [["applying", 2]],
                [["committed", 2]],
            ],
            "sink_dispatches": 1,
        })
    );
}

#[test]
fn a_stale_worker_records_the_result_of_its_own_dispatch_after_supersession() {
    let finish = |answer: Answer| {
        let world = World::new("jira:ISP-F");
        let old = world.authority("a");
        let new = world.authority("b");
        let old_clock = TestClock::at(ACQUIRED_AT);
        let new_clock = TestClock::at(SUCCEEDED_AT);
        let first = admit(&old, &old_clock, "old");
        let sink = Sink::start(answer, Some(world.probe()));
        let claim = request(&world.work, "effect", PAYLOAD, None);
        let (paused, recovered) = (Notify::new(), Notify::new());
        let old_effect = Gated {
            inner: HttpEffect::new(sink.address, PAYLOAD),
            inspected: None,
            dispatching: Some(Gate {
                tell: &paused,
                wait: &recovered,
            }),
        };
        let cancel = CancellationToken::new();
        let (stale, successor) = block(async {
            tokio::join!(
                async {
                    settle(
                        run(
                            &old,
                            &scope(&cancel),
                            &old_clock,
                            &first.head,
                            &first.lease,
                            &claim,
                            &old_effect,
                        )
                        .await,
                    )
                },
                async {
                    paused.notified().await;
                    let admitted = admit_async(&new, &new_clock, "new").await;
                    let outcome = run(
                        &new,
                        &scope(&cancel),
                        &new_clock,
                        &admitted.head,
                        &admitted.lease,
                        &claim,
                        &HttpEffect::new(sink.address, PAYLOAD),
                    )
                    .await;
                    recovered.notify_one();
                    (settle(outcome), admitted)
                }
            )
        });
        let (successor, admitted) = successor;
        let again = settle(block(run(
            &new,
            &scope(&cancel),
            &new_clock,
            &observe(&new),
            &admitted.lease,
            &claim,
            &HttpEffect::new(sink.address, PAYLOAD),
        )));
        json!({
            "stale": stale["outcome"],
            "receipt": stale["receipt"],
            "successor": successor["outcome"],
            "again": again["outcome"],
            "final": world.claim_epochs().pop(),
            "sink_dispatches": sink.dispatches(),
        })
    };
    assert_eq!(
        json!({
            "answered": finish(Answer::Uninspectable),
            "unanswered": finish(Answer::Close),
        }),
        json!({
            "answered": {
                "stale": "dispatched",
                "receipt": "receipt-1",
                "successor": "suspended",
                "again": "observed",
                "final": [["committed", 1]],
                "sink_dispatches": 1,
            },
            "unanswered": {
                "stale": "suspended",
                "receipt": null,
                "successor": "suspended",
                "again": "suspended",
                "final": [["unknown", 1]],
                "sink_dispatches": 1,
            },
        })
    );
}

#[test]
fn one_operation_key_never_names_a_second_target_payload_or_approval() {
    let world = World::new("jira:ISP-I");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let sink = Sink::start(Answer::Receipt, None);
    let effect = HttpEffect::new(sink.address, PAYLOAD);
    let approval = Some(Digest::of_fields("test.approval", &[b"granted"]));
    let attempt = |request: ClaimRequest| {
        settle(block(run(
            &authority,
            &scope(&CancellationToken::new()),
            &clock,
            &observe(&authority),
            &admitted.lease,
            &request,
            &effect,
        )))["outcome"]
            .clone()
    };

    let first = attempt(request(&world.work, "effect", PAYLOAD, approval));
    let mut operation = request(&world.work, "effect", PAYLOAD, approval);
    operation.operation = "sink.deleted".into();
    let recorded = world.claims();
    assert_eq!(
        json!({
            "first": first,
            "changed_operation": attempt(operation),
            "changed_target": attempt(request(&world.work, "other", PAYLOAD, approval)),
            "changed_payload": attempt(request(&world.work, "effect", "another-body", approval)),
            "changed_approval": attempt(request(&world.work, "effect", PAYLOAD, None)),
            "unchanged": attempt(request(&world.work, "effect", PAYLOAD, approval)),
            "sink_dispatches": sink.dispatches(),
            "record_unchanged": world.claims() == recorded,
        }),
        json!({
            "first": "dispatched",
            "changed_operation": "identity_conflict:operation",
            "changed_target": "identity_conflict:resource",
            "changed_payload": "identity_conflict:payload",
            "changed_approval": "identity_conflict:approval",
            "unchanged": "observed",
            "sink_dispatches": 1,
            "record_unchanged": true,
        })
    );
}

#[test]
fn a_receipt_is_kept_over_a_concurrent_record_write_and_never_over_another_settlement_or_a_dropped_claim(
) {
    let concurrent = |rival: Rival| {
        let world = World::new("jira:ISP-C");
        let authority = world.authority("a");
        let other = world.authority("b");
        let clock = TestClock::at(ACQUIRED_AT);
        let admitted = admit(&authority, &clock, "worker");
        let sink = Sink::start(Answer::Receipt, None);
        let effect = Interleaved {
            inner: HttpEffect::new(sink.address, PAYLOAD),
            rival: &other,
            work: world.work.clone(),
            kind: rival,
        };
        let outcome = settle(block(run(
            &authority,
            &scope(&CancellationToken::new()),
            &clock,
            &admitted.head,
            &admitted.lease,
            &request(&world.work, "effect", PAYLOAD, None),
            &effect,
        )));
        let record = world.remote_record().unwrap();
        json!({
            "outcome": outcome["outcome"],
            "receipts": record.claims.iter().map(|claim| claim.receipt.clone()).collect::<Vec<_>>(),
            "phases": world.claim_phases(),
            "leases": record.leases.len(),
            "sink_dispatches": sink.dispatches(),
        })
    };
    assert_eq!(
        json!({
            "unrelated": concurrent(Rival::Unrelated),
            "settled": concurrent(Rival::Settled),
            "dropped": concurrent(Rival::Dropped),
        }),
        json!({
            "unrelated": {
                "outcome": "dispatched",
                "receipts": ["receipt-1"],
                "phases": ["committed"],
                "leases": 2,
                "sink_dispatches": 1,
            },
            "settled": {
                "outcome": "contested:committed",
                "receipts": ["receipt-elsewhere"],
                "phases": ["committed"],
                "leases": 1,
                "sink_dispatches": 1,
            },
            "dropped": {
                "outcome": "vanished",
                "receipts": [],
                "phases": [],
                "leases": 1,
                "sink_dispatches": 1,
            },
        })
    );
}

#[test]
#[ignore = "runs only as a worker process that the kill and succession scenario spawns"]
fn claim_worker() {
    let order: Value = serde_json::from_str(
        &std::env::var(WORKER).expect("this test runs only as a spawned worker process"),
    )
    .unwrap();
    work_as_worker(&order);
}

fn exercise(input: Value) -> Value {
    assert_eq!(input["kill_after"], json!("dispatch-before-receipt"));
    assert_eq!(input["lease_expired"], json!(true));
    let inspectable = input["sink_inspectable"].as_bool().unwrap();
    let rounds = input["rounds"].as_u64().unwrap_or(ROUNDS);
    let played: Vec<Value> = (0..rounds)
        .map(|round| play_round(round, inspectable))
        .collect();
    let uniform = |field: &str| {
        let first = &played[0][field];
        match played.iter().all(|round| &round[field] == first) {
            true => first.clone(),
            false => Value::Array(played.iter().map(|round| round[field].clone()).collect()),
        }
    };
    json!({
        "rounds_run": played.len(),
        "sink_dispatches": uniform("sink_dispatches"),
        "successor_dispatches": uniform("successor_dispatches"),
        "phase": uniform("phase"),
        "outcome": uniform("outcome"),
        "receipt": uniform("receipt"),
        "payload_conflict_refused": uniform("payload_conflict_refused"),
        "expiry_releases_applying": uniform("expiry_releases_applying"),
        "phase_at_dispatch": uniform("phase_at_dispatch"),
        "phase_after_kill": uniform("phase_after_kill"),
        "killed_during_dispatch": uniform("killed_during_dispatch"),
        "successor_epoch": uniform("successor_epoch"),
        "inspection_names_the_claim": uniform("inspection_names_the_claim"),
        "rounds": played,
    })
}

fn play_round(round: u64, inspectable: bool) -> Value {
    let world = World::new(&format!("jira:ISP-K{round}"));
    let answer = match inspectable {
        true => Answer::HoldInspectable,
        false => Answer::Hold,
    };
    let sink = Sink::start(answer, Some(world.probe()));
    let dir = world.dir.path().join("exchange");
    std::fs::create_dir_all(&dir).unwrap();

    let mut killed = Worker::spawn(
        &world,
        &dir,
        "killed",
        "a",
        sink.address,
        ACQUIRED_AT,
        &[PAYLOAD],
    );
    let deadline = Instant::now() + PATIENT;
    while sink.dispatches() == 0 {
        assert!(
            Instant::now() < deadline,
            "the first worker never reached the sink"
        );
        assert!(
            killed.child.try_wait().unwrap().is_none(),
            "the first worker ended before it dispatched"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let running_at_kill = killed.child.try_wait().unwrap().is_none();
    killed.child.kill().unwrap();
    let status = killed.child.wait().unwrap();
    let phase_after_kill = world.claim_phases();
    let before_successor = sink.dispatches();

    let mut successor = Worker::spawn(
        &world,
        &dir,
        "successor",
        "b",
        sink.address,
        SUCCEEDED_AT,
        &[PAYLOAD, "changed-body"],
    );
    let out = successor.finish();
    let after_successor = sink.dispatches();

    let chain = world.remote_chain();
    let generation = generation_of(&world.work);
    let superseding = chain.iter().find(|(_, record)| {
        record
            .leases
            .iter()
            .any(|lease| lease.generation == generation && lease.epoch == 2)
    });
    let phase_at_supersession = superseding.map(|(_, record)| phases_of(record));
    let record = world.remote_record().unwrap();
    let claim_id = request(&world.work, "effect", PAYLOAD, None).id;
    let first_run = &out["runs"][0];
    let inspection: Vec<String> = first_run["inspection"]
        .as_array()
        .map(|refs| {
            refs.iter()
                .map(|reference| reference.as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default();

    json!({
        "sink_dispatches": sink.dispatches(),
        "successor_dispatches": after_successor - before_successor,
        "phase": record.claims.first().map(|claim| phase_name(claim.phase)),
        "outcome": first_run["outcome"],
        "receipt": first_run["receipt"],
        "payload_conflict_refused": out["runs"][1]["outcome"] == "identity_conflict:payload"
            && record.claims.len() == 1
            && record.claims[0].payload == digest_of_payload(PAYLOAD),
        "expiry_releases_applying": phase_at_supersession != Some(vec!["applying".to_string()]),
        "phase_at_dispatch": sink.phases().first().cloned().flatten(),
        "phase_after_kill": phase_after_kill.first().cloned(),
        "killed_during_dispatch": running_at_kill && status.signal() == Some(libc::SIGKILL),
        "successor_epoch": out["epoch"],
        "inspection_names_the_claim": inspection.iter().any(|reference| reference == &format!("claim:{claim_id}")),
        "inspection": inspection,
        "successor": out,
    })
}

struct Worker {
    dir: PathBuf,
    name: String,
    child: Child,
}

impl Worker {
    fn spawn(
        world: &World,
        dir: &Path,
        name: &str,
        clone: &str,
        sink: SocketAddr,
        now: u64,
        payloads: &[&str],
    ) -> Worker {
        let order = json!({
            "owner": name,
            "clone": world.clone_of(clone),
            "remote": world.remote,
            "invocation": world.invocation,
            "sink": sink.to_string(),
            "now": now,
            "payloads": payloads,
            "out": dir.join(format!("out-{name}")),
        });
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "claim_worker",
                "--exact",
                "--ignored",
                "--nocapture",
                "--quiet",
                "--test-threads=1",
            ])
            .env(WORKER, order.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        Worker {
            dir: dir.to_path_buf(),
            name: name.to_string(),
            child,
        }
    }

    fn finish(&mut self) -> Value {
        let status = self.child.wait().unwrap();
        assert!(status.success(), "worker {} ended {status}", self.name);
        let out = self.dir.join(format!("out-{}", self.name));
        serde_json::from_str(&std::fs::read_to_string(out).unwrap()).unwrap()
    }
}

fn work_as_worker(order: &Value) {
    let owner = order["owner"].as_str().unwrap();
    let clone = PathBuf::from(order["clone"].as_str().unwrap());
    let remote = order["remote"].as_str().unwrap();
    let invocation = order["invocation"].as_str().unwrap();
    let sink: SocketAddr = order["sink"].as_str().unwrap().parse().unwrap();
    let work = work_key(invocation);
    let authority = open(&clone, remote, work.clone());
    let clock = TestClock::at(order["now"].as_u64().unwrap());
    let admitted = admit(&authority, &clock, owner);
    let runs: Vec<Value> = order["payloads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|payload| {
            let payload = payload.as_str().unwrap();
            settle(block(run(
                &authority,
                &scope(&CancellationToken::new()),
                &clock,
                &observe(&authority),
                &admitted.lease,
                &request(&work, "effect", payload, None),
                &HttpEffect::new(sink, payload),
            )))
        })
        .collect();
    let out = PathBuf::from(order["out"].as_str().unwrap());
    let staged = out.with_extension("staged");
    std::fs::write(
        &staged,
        json!({"epoch": admitted.lease.epoch(), "runs": runs}).to_string(),
    )
    .unwrap();
    std::fs::rename(&staged, &out).unwrap();
}

struct HttpEffect {
    sink: SocketAddr,
    payload: String,
    bar: Option<DispatchBar>,
}

impl HttpEffect {
    fn new(sink: SocketAddr, payload: &str) -> HttpEffect {
        HttpEffect::barred(sink, payload, None)
    }

    fn barred(sink: SocketAddr, payload: &str, bar: Option<DispatchBar>) -> HttpEffect {
        HttpEffect {
            sink,
            payload: payload.to_string(),
            bar,
        }
    }

    fn exchange(&self, request: &str) -> Result<Vec<u8>, Exchange> {
        let mut stream = TcpStream::connect(self.sink).map_err(Exchange::Unconnected)?;
        stream
            .write_all(request.as_bytes())
            .map_err(Exchange::Interrupted)?;
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .map_err(Exchange::Interrupted)?;
        Ok(response)
    }
}

enum Exchange {
    Unconnected(std::io::Error),
    Interrupted(std::io::Error),
}

impl ClaimedEffect for HttpEffect {
    fn bar(&self) -> Option<DispatchBar> {
        self.bar.clone()
    }

    fn dispatch(&self) -> impl Future<Output = Delivery> {
        let request = format!(
            "POST /effect HTTP/1.1\r\nHost: sink\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.payload.len(),
            self.payload
        );
        let answer = self.exchange(&request);
        async move {
            match answer {
                Err(Exchange::Unconnected(error)) => Delivery::NotSent {
                    proof: format!("the connection failed before any byte was written: {error}"),
                },
                Err(Exchange::Interrupted(error)) => Delivery::Unknown {
                    reason: format!("the exchange broke after the request began: {error}"),
                },
                Ok(response) => match parsed(&response) {
                    Some((200, body)) => Delivery::Delivered { receipt: body },
                    _ => Delivery::Unknown {
                        reason: "the sink closed the connection without an answer".to_string(),
                    },
                },
            }
        }
    }

    fn inspect(&self) -> impl Future<Output = Inspection> {
        let request = format!(
            "GET /inspect/{} HTTP/1.1\r\nHost: sink\r\nConnection: close\r\n\r\n",
            self.payload
        );
        let answer = self.exchange(&request);
        async move {
            match answer.ok().as_deref().and_then(parsed) {
                Some((200, receipt)) => Inspection::Committed { receipt },
                Some((404, _)) => Inspection::NotSent {
                    barred: ArrivalBarred::DispatchDeadline,
                    proof: "the sink holds no request for the payload".to_string(),
                },
                _ => Inspection::Unresolved {
                    reason: "the sink cannot say whether the request arrived".to_string(),
                },
            }
        }
    }
}

struct Gate<'a> {
    tell: &'a Notify,
    wait: &'a Notify,
}

struct Gated<'a> {
    inner: HttpEffect,
    inspected: Option<Gate<'a>>,
    dispatching: Option<Gate<'a>>,
}

impl ClaimedEffect for Gated<'_> {
    fn bar(&self) -> Option<DispatchBar> {
        self.inner.bar()
    }

    async fn dispatch(&self) -> Delivery {
        if let Some(gate) = &self.dispatching {
            gate.tell.notify_one();
            gate.wait.notified().await;
        }
        self.inner.dispatch().await
    }

    async fn inspect(&self) -> Inspection {
        let inspection = self.inner.inspect().await;
        if let Some(gate) = &self.inspected {
            gate.tell.notify_one();
            gate.wait.notified().await;
        }
        inspection
    }
}

#[derive(Clone, Copy)]
enum Rival {
    Unrelated,
    Settled,
    Dropped,
}

struct Interleaved<'a> {
    inner: HttpEffect,
    rival: &'a RecordAuthority,
    work: WorkKey,
    kind: Rival,
}

impl ClaimedEffect for Interleaved<'_> {
    fn bar(&self) -> Option<DispatchBar> {
        self.inner.bar()
    }

    async fn dispatch(&self) -> Delivery {
        let current = self
            .rival
            .read(&CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        let mut record = current.record().clone();
        match self.kind {
            Rival::Unrelated => {
                let generation = GenerationId(Digest::of_fields("test.generation", &[b"other"]));
                record
                    .leases
                    .push(fiddle_runtime::factory::record::LeaseEntry {
                        generation,
                        owner: "rival".into(),
                        epoch: 1,
                        expires_at_ms: SUCCEEDED_AT,
                    });
            }
            Rival::Dropped => record.claims.clear(),
            Rival::Settled => {
                for claim in &mut record.claims {
                    claim.phase = ClaimPhase::Committed;
                    claim.receipt = Some("receipt-elsewhere".into());
                }
            }
        }
        let stored = self
            .rival
            .update(
                &scope(&CancellationToken::new()),
                Some(current.revision()),
                &record,
            )
            .await
            .unwrap();
        assert!(
            matches!(stored, CompareResult::Stored(_)),
            "the rival write for {} races nothing",
            self.work.as_str()
        );
        self.inner.dispatch().await
    }

    fn inspect(&self) -> impl Future<Output = Inspection> {
        self.inner.inspect()
    }
}

fn parsed(response: &[u8]) -> Option<(u16, String)> {
    let text = std::str::from_utf8(response).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head.split(' ').nth(1)?.parse().ok()?;
    Some((status, body.to_string()))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Answer {
    Receipt,
    Uninspectable,
    Hold,
    HoldInspectable,
    Close,
}

#[derive(Clone)]
struct Probe {
    remote: PathBuf,
    work: WorkKey,
}

#[derive(Default)]
struct Received {
    dispatches: u64,
    inspections: u64,
    phases: Vec<Option<String>>,
    payloads: Vec<String>,
    held: Vec<TcpStream>,
}

struct Sink {
    address: SocketAddr,
    received: Arc<Mutex<Received>>,
}

impl Sink {
    fn start(answer: Answer, probe: Option<Probe>) -> Sink {
        Sink::listen(TcpListener::bind("127.0.0.1:0").unwrap(), answer, probe)
    }

    fn start_at(address: SocketAddr, answer: Answer, probe: Option<Probe>) -> Sink {
        Sink::listen(TcpListener::bind(address).unwrap(), answer, probe)
    }

    fn listen(listener: TcpListener, answer: Answer, probe: Option<Probe>) -> Sink {
        let address = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(Received::default()));
        let shared = Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                serve(stream.unwrap(), answer, probe.as_ref(), &shared);
            }
        });
        Sink { address, received }
    }

    fn dispatches(&self) -> u64 {
        self.received.lock().unwrap().dispatches
    }

    fn inspections(&self) -> u64 {
        self.received.lock().unwrap().inspections
    }

    fn phases(&self) -> Vec<Option<String>> {
        self.received.lock().unwrap().phases.clone()
    }
}

fn serve(mut stream: TcpStream, answer: Answer, probe: Option<&Probe>, received: &Mutex<Received>) {
    let Some((method, path, body)) = read_request(&mut stream) else {
        return;
    };
    match method.as_str() {
        "POST" => {
            let phase = probe.and_then(|probe| probe.phase());
            let ordinal = {
                let mut received = received.lock().unwrap();
                received.dispatches += 1;
                received.phases.push(phase);
                received.payloads.push(body);
                received.dispatches
            };
            match answer {
                Answer::Hold | Answer::HoldInspectable if ordinal == 1 => {
                    received.lock().unwrap().held.push(stream)
                }
                Answer::Receipt
                | Answer::Uninspectable
                | Answer::Hold
                | Answer::HoldInspectable => {
                    respond(&mut stream, 200, &format!("receipt-{ordinal}"))
                }
                Answer::Close => {
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
        }
        "GET" => {
            let mut received = received.lock().unwrap();
            received.inspections += 1;
            let payload = path.trim_start_matches("/inspect/");
            let found = received
                .payloads
                .iter()
                .position(|held| held == payload)
                .map(|index| format!("receipt-{}", index + 1));
            match (answer, found) {
                (Answer::Uninspectable | Answer::Hold | Answer::Close, _) => {
                    respond(&mut stream, 501, "no inspection")
                }
                (_, Some(receipt)) => respond(&mut stream, 200, &receipt),
                (_, None) => respond(&mut stream, 404, "absent"),
            }
        }
        _ => respond(&mut stream, 405, "unsupported"),
    }
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("Content-Length: "))
        .map_or(0, |value| value.trim().parse().unwrap());
    while buffer.len() < header_end + length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let mut request_line = head.lines().next()?.split(' ');
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.to_string();
    let body = String::from_utf8_lossy(&buffer[header_end..header_end + length]).to_string();
    Some((method, path, body))
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Sink\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

impl Probe {
    fn phase(&self) -> Option<String> {
        chain_of(&self.remote, &self.work)
            .pop()
            .and_then(|(_, record)| record.claims.first().map(|claim| phase_name(claim.phase)))
    }
}

fn settle(outcome: Result<Proceeded<Claimed>, ClaimError>) -> Value {
    match outcome {
        Ok(Proceeded::Ran(claimed)) => match claimed.outcome {
            ClaimOutcome::Dispatched { receipt } => {
                json!({"outcome": "dispatched", "receipt": receipt})
            }
            ClaimOutcome::Observed { receipt } => {
                json!({"outcome": "observed", "receipt": receipt})
            }
            ClaimOutcome::NotSent { proof } => json!({"outcome": "not_sent", "proof": proof}),
            ClaimOutcome::Suspended {
                reason,
                detail,
                inspection,
            } => json!({
                "outcome": "suspended",
                "reason": reason,
                "detail": detail,
                "inspection": inspection,
            }),
        },
        Ok(Proceeded::Conflict { .. }) => json!({"outcome": "conflict"}),
        Err(ClaimError::IdentityConflict { part, .. }) => {
            json!({"outcome": format!("identity_conflict:{part}")})
        }
        Err(ClaimError::Contested { recorded, .. }) => {
            json!({"outcome": format!("contested:{}", phase_name(recorded))})
        }
        Err(ClaimError::Vanished { .. }) => json!({"outcome": "vanished"}),
        Err(ClaimError::Reclaimed { .. }) => json!({"outcome": "reclaimed"}),
        Err(ClaimError::Lease(LeaseError::Superseded { .. })) => json!({"outcome": "superseded"}),
        Err(ClaimError::Lease(LeaseError::Expired { .. })) => json!({"outcome": "expired"}),
        Err(other) => json!({"outcome": format!("error: {other}")}),
    }
}

fn phase_name(phase: ClaimPhase) -> String {
    serde_json::to_value(phase)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

fn phases_of(record: &WorkRecord) -> Vec<String> {
    record
        .claims
        .iter()
        .map(|claim| phase_name(claim.phase))
        .collect()
}

fn write_applying(
    authority: &RecordAuthority,
    head: &RecordHead,
    request: &ClaimRequest,
    epoch: u64,
    bar: Option<DispatchBar>,
) -> RecordHead {
    let cancel = CancellationToken::new();
    let mut record = head.record().clone();
    record
        .claims
        .push(fiddle_runtime::factory::record::ClaimEntry {
            id: request.id,
            operation: request.operation.clone(),
            resource: request.resource.clone(),
            payload: request.payload,
            approval: request.approval,
            epoch,
            phase: ClaimPhase::Applying,
            receipt: None,
            bar,
        });
    match block(authority.update(&scope(&cancel), Some(head.revision()), &record)).unwrap() {
        CompareResult::Stored(head) => head,
        CompareResult::Conflict { .. } => panic!("the applying claim races nothing"),
    }
}

fn request(
    work: &WorkKey,
    resource: &str,
    payload: &str,
    approval: Option<Digest>,
) -> ClaimRequest {
    ClaimRequest {
        id: Digest::of_fields("test.operation", &[work.as_str().as_bytes()]),
        operation: "sink.posted".into(),
        resource: resource.to_string(),
        payload: digest_of_payload(payload),
        approval,
    }
}

fn in_flight(work: &WorkKey) -> ClaimRequest {
    ClaimRequest {
        id: Digest::of_fields("test.operation", &[b"in-flight"]),
        ..request(work, "other", PAYLOAD, None)
    }
}

fn digest_of_payload(payload: &str) -> Digest {
    Digest::of_fields("test.payload", &[payload.as_bytes()])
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
    invocation: String,
    work: WorkKey,
}

impl World {
    fn new(invocation: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&remote)],
        );
        for name in ["a", "b"] {
            git(
                dir.path(),
                &["clone", "-q", path(&remote), path(&dir.path().join(name))],
            );
        }
        World {
            dir,
            remote,
            invocation: invocation.to_string(),
            work: work_key(invocation),
        }
    }

    fn clone_of(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn authority(&self, name: &str) -> RecordAuthority {
        open(&self.clone_of(name), path(&self.remote), self.work.clone())
    }

    fn probe(&self) -> Probe {
        Probe {
            remote: self.remote.clone(),
            work: self.work.clone(),
        }
    }

    fn remote_chain(&self) -> Vec<(String, WorkRecord)> {
        chain_of(&self.remote, &self.work)
    }

    fn remote_record(&self) -> Option<WorkRecord> {
        self.remote_chain().pop().map(|(_, record)| record)
    }

    fn claims(&self) -> Value {
        json!(self.remote_record().map(|record| record.claims))
    }

    fn claim_phases(&self) -> Vec<String> {
        self.remote_record()
            .map(|record| phases_of(&record))
            .unwrap_or_default()
    }

    fn claim_epochs(&self) -> Vec<Vec<(String, u64)>> {
        self.remote_chain()
            .iter()
            .map(|(_, record)| {
                record
                    .claims
                    .iter()
                    .map(|claim| (phase_name(claim.phase), claim.epoch))
                    .collect()
            })
            .collect()
    }

    fn claim_history(&self) -> Vec<Vec<String>> {
        self.remote_chain()
            .iter()
            .map(|(_, record)| phases_of(record))
            .collect()
    }
}

fn chain_of(remote: &Path, work: &WorkKey) -> Vec<(String, WorkRecord)> {
    let verify = tempfile::tempdir().unwrap();
    git(verify.path(), &["init", "-q", "-b", "main"]);
    let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work.as_str());
    let fetched = test_git(verify.path())
        .args(["fetch", "-q", "--no-tags", path(remote), &record_ref])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    if !fetched.success() {
        return vec![];
    }
    git(
        verify.path(),
        &["rev-list", "--first-parent", "--reverse", "FETCH_HEAD"],
    )
    .lines()
    .filter_map(|revision| {
        let shown = test_git(verify.path())
            .args(["cat-file", "blob", &format!("{revision}:record.json")])
            .output()
            .unwrap();
        shown.status.success().then(|| {
            (
                revision.to_string(),
                WorkRecord::decode(&shown.stdout).unwrap(),
            )
        })
    })
    .collect()
}

fn admit(authority: &RecordAuthority, clock: &TestClock, owner: &str) -> Admitted {
    let cancel = CancellationToken::new();
    let observed = block(authority.read(&cancel)).unwrap();
    match block(acquire(
        authority,
        &scope(&cancel),
        clock,
        observed.as_ref(),
        generation_of(authority.work()),
        owner,
        TERM_MS,
    )) {
        Ok(Proceeded::Ran(admitted)) => admitted,
        Ok(Proceeded::Conflict { .. }) => panic!("the admission of {owner} races nothing"),
        Err(error) => panic!("the admission of {owner} was refused: {error}"),
    }
}

async fn admit_async(authority: &RecordAuthority, clock: &TestClock, owner: &str) -> Admitted {
    let cancel = CancellationToken::new();
    let observed = authority.read(&cancel).await.unwrap();
    match acquire(
        authority,
        &scope(&cancel),
        clock,
        observed.as_ref(),
        generation_of(authority.work()),
        owner,
        TERM_MS,
    )
    .await
    {
        Ok(Proceeded::Ran(admitted)) => admitted,
        Ok(Proceeded::Conflict { .. }) => panic!("the admission of {owner} races nothing"),
        Err(error) => panic!("the admission of {owner} was refused: {error}"),
    }
}

fn observe(authority: &RecordAuthority) -> RecordHead {
    block(authority.read(&CancellationToken::new()))
        .unwrap()
        .unwrap()
}

fn scope(cancel: &CancellationToken) -> RecordScope<'_> {
    RecordScope {
        capability: CapabilityId("record.claim"),
        project: "fiddle",
        invocation_ref: "jira:ISP-K",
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

fn block<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn open(repository: &Path, remote: &str, work: WorkKey) -> RecordAuthority {
    let git = GitCli::new(
        PathBuf::from("git"),
        String::new(),
        "FIDDLE_GITHUB_TOKEN",
        PATIENT,
    );
    block(RecordAuthority::open(
        repository,
        remote,
        NAMESPACE,
        work,
        git,
        &CancellationToken::new(),
    ))
    .unwrap()
}

fn work_key(invocation: &str) -> WorkKey {
    let invocation = invocation.parse::<InvocationRef>().unwrap();
    WorkKey::derive("fiddle", &invocation).unwrap()
}

fn generation_of(work: &WorkKey) -> GenerationId {
    GenerationId::of(&RequestKey::derive(work, "answer the brief", &[], &[]).unwrap())
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn test_git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fiddle test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "fiddle test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
    command
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = test_git(dir).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

const UNINDEXED_BOUND: u64 = 5_000;

struct Unindexed {
    inner: HttpEffect,
    claimed_at_ms: u64,
}

impl ClaimedEffect for Unindexed {
    fn bar(&self) -> Option<DispatchBar> {
        None
    }

    fn dispatch(&self) -> impl Future<Output = Delivery> {
        self.inner.dispatch()
    }

    async fn inspect(&self) -> Inspection {
        match self.inner.inspect().await {
            Inspection::NotSent { proof, .. } => Inspection::NotSent {
                barred: ArrivalBarred::Unindexed {
                    claimed_at_ms: self.claimed_at_ms,
                    bound_ms: UNINDEXED_BOUND,
                },
                proof,
            },
            inspected => inspected,
        }
    }
}

#[test]
fn an_unindexed_claim_settles_by_absence_only_once_its_bound_has_passed() {
    let recover = |now_ms: u64, held: bool| {
        let world = World::new("jira:ISP-B");
        let authority = world.authority("a");
        let clock = TestClock::at(ACQUIRED_AT);
        let admitted = admit(&authority, &clock, "worker");
        let sink = Sink::start(Answer::Receipt, Some(world.probe()));
        let effect = Unindexed {
            inner: HttpEffect::new(sink.address, PAYLOAD),
            claimed_at_ms: ACQUIRED_AT,
        };
        if held {
            block(effect.inner.dispatch());
        }
        let applying = write_applying(
            &authority,
            &admitted.head,
            &request(&world.work, "effect", PAYLOAD, None),
            admitted.lease.epoch(),
            None,
        );
        clock.set(now_ms);
        let recovered = settle(block(run(
            &authority,
            &scope(&CancellationToken::new()),
            &clock,
            &applying,
            &admitted.lease,
            &request(&world.work, "effect", PAYLOAD, None),
            &effect,
        )));
        json!({
            "recovered": recovered["outcome"],
            "receipt": recovered["receipt"],
            "detail": recovered["detail"],
            "sink_dispatches": sink.dispatches(),
            "history": world.claim_history(),
        })
    };
    assert_eq!(
        json!({
            "younger_than_its_bound": recover(ACQUIRED_AT + UNINDEXED_BOUND - 1, false),
            "at_its_bound_and_absent": recover(ACQUIRED_AT + UNINDEXED_BOUND, false),
            "at_its_bound_and_present": recover(ACQUIRED_AT + UNINDEXED_BOUND, true),
        }),
        json!({
            "younger_than_its_bound": {
                "recovered": "suspended",
                "receipt": null,
                "detail": "the sink holds no request for the payload; the claim was taken at \
                           1970-01-01T00:00:01Z, and its absence settles it as not sent from \
                           1970-01-01T00:00:06Z",
                "sink_dispatches": 0,
                "history": [[], ["applying"], ["unknown"]],
            },
            "at_its_bound_and_absent": {
                "recovered": "dispatched",
                "receipt": "receipt-1",
                "detail": null,
                "sink_dispatches": 1,
                "history": [[], ["applying"], ["proven_not_sent"], ["applying"], ["committed"]],
            },
            "at_its_bound_and_present": {
                "recovered": "observed",
                "receipt": "receipt-1",
                "detail": null,
                "sink_dispatches": 1,
                "history": [[], ["applying"], ["committed"]],
            },
        })
    );
}

#[test]
fn a_new_claim_inspects_before_its_first_dispatch_and_sends_only_what_the_destination_lacks() {
    let first = |now_ms: u64, held: bool| {
        let world = World::new("jira:ISP-F");
        let authority = world.authority("a");
        let clock = TestClock::at(ACQUIRED_AT);
        let admitted = admit(&authority, &clock, "worker");
        let sink = Sink::start(Answer::Receipt, Some(world.probe()));
        let effect = Unindexed {
            inner: HttpEffect::new(sink.address, PAYLOAD),
            claimed_at_ms: ACQUIRED_AT,
        };
        if held {
            block(effect.inner.dispatch());
        }
        clock.set(now_ms);
        let claimed = settle(block(run(
            &authority,
            &scope(&CancellationToken::new()),
            &clock,
            &admitted.head,
            &admitted.lease,
            &request(&world.work, "effect", PAYLOAD, None),
            &effect,
        )));
        json!({
            "claimed": claimed["outcome"],
            "receipt": claimed["receipt"],
            "detail": claimed["detail"],
            "sink_dispatches": sink.dispatches(),
            "sink_inspections": sink.inspections(),
            "history": world.claim_history(),
        })
    };
    assert_eq!(
        json!({
            "held_by_the_destination": first(ACQUIRED_AT, true),
            "younger_than_its_bound": first(ACQUIRED_AT + UNINDEXED_BOUND - 1, false),
            "at_its_bound_and_absent": first(ACQUIRED_AT + UNINDEXED_BOUND, false),
        }),
        json!({
            "held_by_the_destination": {
                "claimed": "observed",
                "receipt": "receipt-1",
                "detail": null,
                "sink_dispatches": 1,
                "sink_inspections": 1,
                "history": [[], ["prepared"], ["committed"]],
            },
            "younger_than_its_bound": {
                "claimed": "suspended",
                "receipt": null,
                "detail": "the sink holds no request for the payload; the claim was taken at \
                           1970-01-01T00:00:01Z, and its absence settles it as not sent from \
                           1970-01-01T00:00:06Z",
                "sink_dispatches": 0,
                "sink_inspections": 1,
                "history": [[], ["prepared"]],
            },
            "at_its_bound_and_absent": {
                "claimed": "dispatched",
                "receipt": "receipt-1",
                "detail": null,
                "sink_dispatches": 1,
                "sink_inspections": 1,
                "history": [[], ["prepared"], ["applying"], ["committed"]],
            },
        })
    );
}
