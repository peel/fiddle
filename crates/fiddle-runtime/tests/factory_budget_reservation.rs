use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fiddle_runtime::core::{
    BudgetError, BudgetLimits, CapabilityId, DeploymentRule, EffectName, GenerationId,
    InvocationRef, Limit, RequestKey, Spent, TokenRates, WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::budget::{
    AccountingError, EstimatedCost, PriceProfile, PriceRevision, Pricing, ProviderContract,
    Reservation, UsageShape,
};
use fiddle_runtime::factory::budget::{CacheReport, ReasoningReport};
use fiddle_runtime::factory::lease::{acquire, AdmissionLease, Admitted, Clock, LeaseError};
use fiddle_runtime::factory::record::{
    AccountEntry, Amendment, Basis, Purpose, RecordHead, ReservationEntry, Settlement, WorkRecord,
};
use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
use fiddle_runtime::factory::reservation::{
    amend, envelope_id, open_account, reserve, settle, EnvelopeRequest, EnvelopeUse,
    ReservationError, Settled,
};
use fiddle_runtime::git::GitCli;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const WORKER: &str = "FIDDLE_RESERVATION_WORKER";
const NAMESPACE: &str = "fiddle/meta";
const PATIENT: Duration = Duration::from_secs(60);
const ROUNDS: usize = 20;
const TERM_MS: u64 = 10_000;
const ACQUIRED_AT: u64 = 1_000;
const EXPIRES_AT: u64 = ACQUIRED_AT + TERM_MS;
const DEADLINE: u64 = 1_000_000_000;
const OWNER: &str = "attempt";
const COORDINATOR: &str = "coordinator";
const RACE_AT: u64 = EXPIRES_AT + 1_000;
const RACE_EPOCHS: u64 = 16;
const RACE_RETRIES: usize = 8;

#[test]
fn reserve_and_settle_durable_attempt_envelopes_exactly_once() {
    let measured = exercise(
        json!({"remaining_attempt_envelopes":1,"competitors":2,"crash_after_dispatch":true,"settle_replay":true}),
    );
    println!("{measured}");
    assert_eq!(measured["admitted"], json!(1));
    assert_eq!(measured["unknown_usage_refunded"], json!(false));
    assert_eq!(measured["double_settlement"], json!(false));
    assert_eq!(measured["restart_resets_account"], json!(false));
    assert_eq!(measured["verification_allowance_preserved"], json!(true));
    assert_eq!(measured["rounds_run"], json!(ROUNDS), "{measured}");
    assert_eq!(measured["killed_by_sigkill"], json!(true), "{measured}");
    assert_eq!(measured["shared_epoch_refused"], json!(true), "{measured}");
    assert_eq!(measured["lost_epoch_resumed"], json!(false), "{measured}");
    assert_eq!(
        measured["only_the_amendment_raised_a_limit"],
        json!(true),
        "{measured}"
    );
}

#[test]
#[ignore = "runs only as a worker process that reserve_and_settle_durable_attempt_envelopes_exactly_once spawns"]
fn reservation_worker() {
    let order: Value = serde_json::from_str(
        &std::env::var(WORKER).expect("this test runs only as a spawned worker process"),
    )
    .unwrap();
    work_as_worker(&order);
}

fn exercise(input: Value) -> Value {
    assert_eq!(input["remaining_attempt_envelopes"], json!(1));
    assert_eq!(input["competitors"], json!(2));
    assert_eq!(input["crash_after_dispatch"], json!(true));
    assert_eq!(input["settle_replay"], json!(true));

    let world = World::new();
    let rounds: Vec<Value> = (0..ROUNDS).map(|round| play_round(&world, round)).collect();
    let all = |field: &str| rounds.iter().all(|round| round[field] == json!(true));
    let any = |field: &str| rounds.iter().any(|round| round[field] == json!(true));
    let admitted: Vec<Value> = rounds
        .iter()
        .map(|round| round["race_admitted"].clone())
        .collect();
    json!({
        "rounds_run": rounds.len(),
        "admitted": match admitted.iter().all(|count| *count == admitted[0]) {
            true => admitted[0].clone(),
            false => json!(admitted),
        },
        "unknown_usage_refunded": any("unknown_usage_refunded"),
        "double_settlement": any("double_settlement"),
        "restart_resets_account": any("restart_resets_account"),
        "verification_allowance_preserved": all("verification_allowance_preserved"),
        "killed_by_sigkill": all("killed_by_sigkill"),
        "shared_epoch_refused": all("shared_epoch_refused"),
        "lost_epoch_resumed": any("lost_epoch_resumed"),
        "only_the_amendment_raised_a_limit": all("only_the_amendment_raised_a_limit"),
        "rounds": rounds,
    })
}

fn play_round(world: &World, round: usize) -> Value {
    let invocation = format!("jira:ISP-B{round}");
    let work = work_key(&invocation);
    let generation = generation_of(&work);
    let dir = world.dir.path().join(format!("round-{round}"));
    std::fs::create_dir_all(&dir).unwrap();

    let coordinator = open(&world.clone_of("c"), path(&world.remote), work.clone());
    let clock = TestClock::at(ACQUIRED_AT);
    let cancel = CancellationToken::new();
    let (first_lease, head) = leased(&coordinator, &clock, None, generation, COORDINATOR);
    let head = stored(block(open_account(
        &coordinator,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        limits(10),
        verification(),
        Some(&pricing()),
    )));
    stored(block(reserve(
        &coordinator,
        &scope(&cancel),
        &clock,
        &first_lease,
        &head,
        request("first", Purpose::Implementation, envelope()),
    )));

    let mut workers: Vec<Worker> = ["a", "b"]
        .iter()
        .map(|clone| Worker::spawn(world, &dir, &invocation, OWNER, clone))
        .collect();
    for worker in &mut workers {
        let label = format!("final-{}", worker.clone);
        worker.send(&json!({
            "op": "race", "now": RACE_AT, "term": TERM_MS, "label": label,
            "allowance": allowance_json(&envelope()),
        }));
    }
    for worker in &workers {
        worker.wait_for(&format!("armed-{}-0", worker.clone));
    }
    std::fs::write(dir.join("go-0"), b"go").unwrap();
    let raced: Vec<Value> = workers.iter_mut().map(Worker::receive).collect();
    let winner_index = raced
        .iter()
        .position(|out| out["final"] == "reserved")
        .unwrap_or(0);
    let loser_index = 1 - winner_index;
    let lost_label = format!("final-{}", workers[winner_index].clone);
    let lost_epoch = raced[winner_index]["epoch"].as_u64().unwrap_or(2);
    let lost_id = envelope_id(generation, lost_epoch, &lost_label);

    let mut steps = serde_json::Map::new();
    let mut ask = |worker: &mut Worker, name: &str, command: Value| {
        worker.send(&command);
        let out = worker.receive();
        steps.insert(name.to_string(), out.clone());
        out
    };
    let dispatched = ask(
        &mut workers[winner_index],
        "dispatch",
        json!({"op": "dispatch"}),
    );
    let mut winner = workers.remove(winner_index);
    winner.child.kill().unwrap();
    let killed = winner.child.wait().unwrap();
    let killed_by_sigkill = killed.signal() == Some(9) && dispatched["outcome"] == "dispatched";
    let at_kill = world.remote_chain(&work);
    let mut loser = workers.remove(0);
    assert_eq!(loser.clone, ["a", "b"][loser_index]);
    ask(&mut loser, "loser_exit", json!({"op": "exit"}));
    loser.finish();

    let first_id = envelope_id(generation, 1, "first");
    let settle_first = |charged: Spent| {
        let observed = observe(&coordinator);
        match block(settle(
            &coordinator,
            &scope(&cancel),
            &clock,
            &first_lease,
            &observed,
            first_id,
            EnvelopeUse::Measured(charged),
        )) {
            Ok(Proceeded::Ran(Settled::Stored(_))) => "stored".to_string(),
            Ok(Proceeded::Ran(Settled::Replayed)) => "replayed".to_string(),
            Ok(Proceeded::Conflict { .. }) => "conflict".to_string(),
            Err(error) => refusal_name(&error).to_string(),
        }
    };
    let first_settled = settle_first(first_use());
    let after_first = world.remote_chain(&work);
    let first_replayed = settle_first(first_use());
    let after_first_replay = world.remote_chain(&work);
    let first_altered = settle_first(Spent {
        cost_micros: 31_000,
        ..first_use()
    });

    let mut fresh = Worker::spawn(world, &dir, &invocation, OWNER, "d");
    let resumed = ask(
        &mut fresh,
        "resumed",
        json!({"op": "acquire", "now": RACE_AT + 2_000, "term": TERM_MS}),
    );
    let reopened = ask(
        &mut fresh,
        "reopened",
        json!({"op": "open", "now": RACE_AT + 2_000, "max_calls": 40}),
    );
    let after_restart_now = RACE_AT + TERM_MS + 1_000;
    let successor = ask(
        &mut fresh,
        "successor",
        json!({"op": "acquire", "now": after_restart_now, "term": TERM_MS}),
    );
    let before_lost_settlement = world.remote_record(&work);
    let after_restart = ask(
        &mut fresh,
        "after_restart",
        json!({"op": "reserve", "now": after_restart_now, "label": "after-restart",
               "purpose": "implementation", "allowance": allowance_json(&envelope())}),
    );
    let foreign_measure = ask(
        &mut fresh,
        "foreign_measure",
        json!({"op": "settle", "now": after_restart_now, "label": lost_label, "epoch": lost_epoch,
               "use": {"measured": spent_json(&Spent::default())}}),
    );
    let lost_settled = ask(
        &mut fresh,
        "lost_settled",
        json!({"op": "settle", "now": after_restart_now, "label": lost_label, "epoch": lost_epoch, "use": "unknown"}),
    );
    let after_lost = world.remote_chain(&work);
    let lost_replayed = ask(
        &mut fresh,
        "lost_replayed",
        json!({"op": "settle", "now": after_restart_now, "label": lost_label, "epoch": lost_epoch, "use": "unknown"}),
    );
    let after_lost_replay = world.remote_chain(&work);
    let withheld = ask(
        &mut fresh,
        "withheld",
        json!({"op": "reserve", "now": after_restart_now, "label": "withheld-probe",
               "purpose": "implementation", "allowance": allowance_json(&small())}),
    );
    let verified = ask(
        &mut fresh,
        "verified",
        json!({"op": "reserve", "now": after_restart_now, "label": "verify",
               "purpose": "verification", "allowance": allowance_json(&small())}),
    );
    let verification_settled = ask(
        &mut fresh,
        "verification_settled",
        json!({"op": "settle", "now": after_restart_now, "label": "verify", "epoch": 3,
               "use": {"measured": spent_json(&small().spent())}}),
    );
    let before_amendment = world.remote_chain(&work);

    let observed = observe(&coordinator);
    let amended = block(amend(
        &coordinator,
        &scope(&cancel),
        &observed,
        generation,
        operator_amendment(),
    ));
    let amended = matches!(amended, Ok(Proceeded::Ran(_)));
    let after_amendment = ask(
        &mut fresh,
        "after_amendment",
        json!({"op": "reserve", "now": after_restart_now, "label": "after-amendment",
               "purpose": "implementation", "allowance": allowance_json(&envelope())}),
    );
    ask(&mut fresh, "fresh_exit", json!({"op": "exit"}));
    fresh.finish();

    let chain = world.remote_chain(&work);
    let (_, last) = chain.last().expect("the round wrote a record");
    let race_ids: Vec<_> = (1..=RACE_EPOCHS)
        .flat_map(|epoch| ["final-a", "final-b"].map(|label| envelope_id(generation, epoch, label)))
        .collect();
    let finals = last
        .reservations
        .iter()
        .filter(|entry| race_ids.contains(&entry.id))
        .count();
    let epochs: Vec<(String, u64)> = chain
        .iter()
        .filter_map(|(_, record)| {
            record
                .leases
                .iter()
                .find(|lease| lease.generation == generation)
                .map(|lease| (lease.owner.clone(), lease.epoch))
        })
        .fold(Vec::new(), |mut epochs, entry| {
            if epochs.last() != Some(&entry) {
                epochs.push(entry);
            }
            epochs
        });
    assert!(
        epochs.iter().all(|(_, epoch)| *epoch <= RACE_EPOCHS),
        "a lease epoch passed {RACE_EPOCHS}, so the race count would miss envelopes: {epochs:?}"
    );
    let lost = entry(last, lost_id);
    let lost_charge_at_kill = at_kill
        .last()
        .map(|(_, record)| charge(entry(record, lost_id)));
    let totals_at_kill = at_kill.last().map(|(_, record)| totals(record));
    let totals_before_lost = before_lost_settlement.as_ref().map(totals);
    let totals_after_lost = after_lost.last().map(|(_, record)| totals(record));
    let shared_epoch_refused = raced[loser_index]["final"] == "held"
        && raced[winner_index]["acquire"] == "admitted"
        && raced[winner_index]["epoch"] == json!(2)
        && finals == 1
        && epochs
            == vec![
                (COORDINATOR.to_string(), 1),
                (OWNER.to_string(), 2),
                (OWNER.to_string(), 3),
            ];
    let lost_epoch_resumed = resumed["outcome"] != "held";
    let unknown_usage_refunded = lost_charge_at_kill != Some(envelope().spent())
        || lost.settlement
            != Some(Settlement {
                basis: Basis::Unknown,
                charged: envelope().spent(),
                overrun: None,
            })
        || totals_after_lost.map(|(implementation, _)| implementation)
            != totals_before_lost.map(|(implementation, _)| implementation)
        || foreign_measure["outcome"] != "foreign_measure"
        || lost_settled["outcome"] != "stored";
    let first = entry(last, first_id);
    let double_settlement = first_settled != "stored"
        || first_replayed != "replayed"
        || after_first_replay != after_first
        || first_altered != "settled_differently"
        || lost_replayed["outcome"] != "replayed"
        || after_lost_replay != after_lost
        || first.settlement
            != Some(Settlement {
                basis: Basis::Measured,
                charged: first_use(),
                overrun: None,
            });
    let opening = limits(10);
    let restart_resets_account = reopened["outcome"] != "account_exists"
        || successor["epoch"] != json!(3)
        || after_restart["final"] != "exhausted"
        || totals_before_lost != after_first_replay.last().map(|(_, record)| totals(record))
        || account(last).is_none()
        || chain
            .iter()
            .filter_map(|(_, record)| account(record))
            .any(|account| account.limits != opening);
    let verification_allowance_preserved = withheld["final"] == "verification_withheld"
        && verified["final"] == "reserved"
        && verification_settled["outcome"] == "stored"
        && last
            .reservations
            .iter()
            .any(|entry| entry.id == envelope_id(generation, 3, "verify"))
        && !last
            .reservations
            .iter()
            .any(|entry| entry.id == envelope_id(generation, 3, "withheld-probe"))
        && account(last).map(|account| account.verification) == Some(verification());
    let only_the_amendment_raised_a_limit = amended
        && after_amendment["final"] == "reserved"
        && before_amendment
            .iter()
            .filter_map(|(_, record)| account(record))
            .all(|account| account.amendments.is_empty())
        && account(last).map(|account| account.amendments.clone())
            == Some(vec![operator_amendment()]);

    json!({
        "race": raced,
        "steps": steps,
        "settlements_of_first": [first_settled, first_replayed, first_altered],
        "lease_history": epochs,
        "race_admitted": finals,
        "killed": format!("{killed:?}"),
        "killed_by_sigkill": killed_by_sigkill,
        "lost_charge_at_kill": lost_charge_at_kill.map(|spent| spent_json(&spent)),
        "lost_settlement": serde_json::to_value(&lost.settlement).unwrap(),
        "implementation_at_kill": totals_at_kill.map(|(implementation, _)| spent_json(&implementation)),
        "implementation_after_restart": totals_after_lost.map(|(implementation, _)| spent_json(&implementation)),
        "chain_length": chain.len(),
        "shared_epoch_refused": shared_epoch_refused,
        "lost_epoch_resumed": lost_epoch_resumed,
        "unknown_usage_refunded": unknown_usage_refunded,
        "double_settlement": double_settlement,
        "restart_resets_account": restart_resets_account,
        "verification_allowance_preserved": verification_allowance_preserved,
        "only_the_amendment_raised_a_limit": only_the_amendment_raised_a_limit,
    })
}

#[test]
fn a_superseded_epoch_reserves_nothing_and_its_successor_reserves() {
    let world = World::new();
    let cancel = CancellationToken::new();
    let work = work_key("jira:ISP-S1");
    let generation = generation_of(&work);
    let old = open(&world.clone_of("a"), path(&world.remote), work.clone());
    let new = open(&world.clone_of("b"), path(&world.remote), work.clone());
    let clock = TestClock::at(ACQUIRED_AT);
    let (old_lease, head) = leased(&old, &clock, None, generation, "old");
    let held = stored(block(open_account(
        &old,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        limits(10),
        verification(),
        Some(&pricing()),
    )));

    clock.set(EXPIRES_AT + 1);
    let (new_lease, _) = leased(&new, &clock, Some(&observe(&new)), generation, "new");
    let before = world.remote_record(&work).unwrap();

    let stale_fresh_head = block(reserve(
        &old,
        &scope(&cancel),
        &clock,
        &old_lease,
        &observe(&old),
        request("stale", Purpose::Implementation, envelope()),
    ));
    assert!(
        matches!(
            stale_fresh_head,
            Err(ReservationError::Lease(LeaseError::Superseded {
                held: 1,
                current: Some(2),
                ..
            }))
        ),
        "{stale_fresh_head:?}"
    );
    clock.set(2_000);
    let stale_held_head = block(reserve(
        &old,
        &scope(&cancel),
        &clock,
        &old_lease,
        &held,
        request("stale", Purpose::Implementation, envelope()),
    ));
    assert!(
        matches!(stale_held_head, Ok(Proceeded::Conflict { .. })),
        "{stale_held_head:?}"
    );
    assert_eq!(world.remote_record(&work).unwrap(), before);

    clock.set(EXPIRES_AT + 2);
    let ran = stored(block(reserve(
        &new,
        &scope(&cancel),
        &clock,
        &new_lease,
        &observe(&new),
        request("current", Purpose::Implementation, envelope()),
    )));
    let entries: Vec<(u64, Purpose)> = ran
        .record()
        .reservations
        .iter()
        .map(|entry| (entry.epoch, entry.purpose))
        .collect();
    assert_eq!(entries, vec![(2, Purpose::Implementation)]);
    assert_eq!(
        ran.record().reservations[0].id,
        envelope_id(generation, 2, "current")
    );

    let stale_settlement = block(settle(
        &old,
        &scope(&cancel),
        &clock,
        &old_lease,
        &observe(&old),
        envelope_id(generation, 2, "current"),
        EnvelopeUse::Unknown,
    ));
    assert!(
        matches!(
            stale_settlement,
            Err(ReservationError::Lease(LeaseError::Superseded {
                held: 1,
                current: Some(2),
                ..
            }))
        ),
        "{stale_settlement:?}"
    );

    let taken = block(reserve(
        &new,
        &scope(&cancel),
        &clock,
        &new_lease,
        &ran,
        request("current", Purpose::Implementation, small()),
    ));
    assert!(
        matches!(taken, Err(ReservationError::Taken { id }) if id == envelope_id(generation, 2, "current")),
        "{taken:?}"
    );
    assert_eq!(world.remote_record(&work).unwrap(), *ran.record());
}

#[test]
fn a_reservation_needs_an_account_and_a_priced_allowance_under_a_money_limit() {
    let world = World::new();
    let cancel = CancellationToken::new();
    let work = work_key("jira:ISP-S2");
    let generation = generation_of(&work);
    let authority = open(&world.clone_of("a"), path(&world.remote), work.clone());
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, generation, OWNER);
    let soon = BudgetLimits {
        expires_at_unix_ms: 5_000,
        ..limits(10)
    };

    let unopened = block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        request("first", Purpose::Implementation, envelope()),
    ));
    assert!(
        matches!(unopened, Err(ReservationError::NoAccount { generation: named }) if named == generation.0),
        "{unopened:?}"
    );

    let unpriced_account = block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        soon,
        verification(),
        None,
    ));
    assert!(
        matches!(
            unpriced_account,
            Err(ReservationError::Accounting(
                AccountingError::MoneyWithoutPrice
            ))
        ),
        "{unpriced_account:?}"
    );
    let oversized = block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        soon,
        Spent {
            calls: 11,
            ..verification()
        },
        Some(&pricing()),
    ));
    assert!(
        matches!(
            oversized,
            Err(ReservationError::Accounting(AccountingError::Budget(
                BudgetError::Exhausted {
                    limit: Limit::Calls,
                    wanted: 11,
                    max: 10
                }
            )))
        ),
        "{oversized:?}"
    );
    assert_eq!(world.remote_record(&work).unwrap(), *head.record());

    let opened = stored(block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        soon,
        verification(),
        Some(&pricing()),
    )));
    let again = block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&opened),
        generation,
        soon,
        verification(),
        Some(&pricing()),
    ));
    assert!(
        matches!(&again, Ok(Proceeded::Ran(head)) if head == &opened),
        "{again:?}"
    );
    let unpriced = block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &opened,
        request(
            "unpriced",
            Purpose::Implementation,
            Reservation {
                cost: None,
                ..envelope()
            },
        ),
    ));
    assert!(
        matches!(
            unpriced,
            Err(ReservationError::Accounting(
                AccountingError::MoneyWithoutPrice
            ))
        ),
        "{unpriced:?}"
    );
    clock.set(5_000);
    let late = block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &opened,
        request("late", Purpose::Verification, small()),
    ));
    assert!(
        matches!(
            late,
            Err(ReservationError::Accounting(AccountingError::Budget(
                BudgetError::Expired {
                    expires_at_unix_ms: 5_000,
                    now_unix_ms: 5_000
                }
            )))
        ),
        "{late:?}"
    );
    assert_eq!(world.remote_record(&work).unwrap(), *opened.record());
}

#[test]
fn an_overrun_is_charged_in_full_and_named_on_the_settlement() {
    let world = World::new();
    let cancel = CancellationToken::new();
    let work = work_key("jira:ISP-S3");
    let generation = generation_of(&work);
    let authority = open(&world.clone_of("a"), path(&world.remote), work.clone());
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, generation, OWNER);
    let head = stored(block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        limits(10),
        verification(),
        Some(&pricing()),
    )));
    let head = stored(block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        request("first", Purpose::Implementation, envelope()),
    )));
    let used = Spent {
        calls: 7,
        processed_tokens: 4_000,
        cost_micros: 41_000,
    };
    let settled = block(settle(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        envelope_id(generation, 1, "first"),
        EnvelopeUse::Measured(used),
    ));
    let head = match settled {
        Ok(Proceeded::Ran(Settled::Stored(head))) => *head,
        other => panic!("the owner settles its envelope: {other:?}"),
    };
    let remote = world.remote_record(&work).unwrap();
    assert_eq!(remote, *head.record());
    assert_eq!(
        remote.reservations[0].settlement,
        Some(Settlement {
            basis: Basis::Measured,
            charged: used,
            overrun: Some(Spent {
                calls: 3,
                processed_tokens: 0,
                cost_micros: 1_000
            }),
        })
    );
    assert_eq!(totals(&remote).0, used);

    let crowded = block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        request("second", Purpose::Implementation, envelope()),
    ));
    assert!(
        matches!(
            crowded,
            Err(ReservationError::Accounting(AccountingError::Budget(
                BudgetError::Exhausted {
                    limit: Limit::Calls,
                    wanted: 13,
                    max: 10
                }
            )))
        ),
        "{crowded:?}"
    );
    let past_the_limit = block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        request("verify-all", Purpose::Verification, envelope()),
    ));
    assert!(
        matches!(
            past_the_limit,
            Err(ReservationError::Accounting(AccountingError::Budget(
                BudgetError::Exhausted {
                    limit: Limit::Calls,
                    wanted: 11,
                    max: 10
                }
            )))
        ),
        "{past_the_limit:?}"
    );
    let verified = stored(block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        request("verify", Purpose::Verification, small()),
    )));
    assert_eq!(world.remote_record(&work).unwrap(), *verified.record());
}

#[test]
fn an_overrun_past_the_free_room_leaves_verification_its_withheld_allowance() {
    let world = World::new();
    let cancel = CancellationToken::new();
    let work = work_key("jira:ISP-S7");
    let generation = generation_of(&work);
    let authority = open(&world.clone_of("a"), path(&world.remote), work.clone());
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, generation, OWNER);
    let head = stored(block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        limits(10),
        verification(),
        Some(&pricing()),
    )));
    let head = stored(block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        request("first", Purpose::Implementation, envelope()),
    )));
    let free_room = 10 - verification().calls - envelope().calls;
    let used = Spent {
        calls: 9,
        processed_tokens: 4_000,
        cost_micros: 41_000,
    };
    assert!(
        used.calls - envelope().calls > free_room,
        "the row's own premise: the overrun is larger than the free room"
    );
    let head = match block(settle(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        envelope_id(generation, 1, "first"),
        EnvelopeUse::Measured(used),
    )) {
        Ok(Proceeded::Ran(Settled::Stored(head))) => *head,
        other => panic!("the owner settles its envelope: {other:?}"),
    };
    assert_eq!(totals(&world.remote_record(&work).unwrap()).0, used);

    let past_the_allowance = block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        request("verify-more", Purpose::Verification, priced(3)),
    ));
    assert_eq!(
        past_the_allowance.as_ref().err().map(ToString::to_string),
        Some(
            "max_calls leaves the verification envelopes 2 after an implementation overrun, \
             and this verification envelope would bring their total to 3"
                .to_string()
        ),
        "{past_the_allowance:?}"
    );
    let verified = stored(block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        request("verify", Purpose::Verification, small()),
    )));
    let remote = world.remote_record(&work).unwrap();
    assert_eq!(remote, *verified.record());
    assert_eq!(
        totals(&remote),
        (used, small().spent()),
        "the verification envelope that fits the withheld allowance is admitted after an \
         overrun that took the free room and part of the allowance"
    );
}

#[test]
fn only_an_explicit_increase_by_a_named_operator_amends_the_account() {
    let world = World::new();
    let cancel = CancellationToken::new();
    let work = work_key("jira:ISP-S4");
    let generation = generation_of(&work);
    let authority = open(&world.clone_of("a"), path(&world.remote), work.clone());
    let clock = TestClock::at(ACQUIRED_AT);
    let (_, head) = leased(&authority, &clock, None, generation, OWNER);

    let absent = block(amend(
        &authority,
        &scope(&cancel),
        &head,
        generation,
        operator_amendment(),
    ));
    assert!(
        matches!(absent, Err(ReservationError::NoAccount { .. })),
        "{absent:?}"
    );
    let head = stored(block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        limits(10),
        verification(),
        Some(&pricing()),
    )));
    let reopened = block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        limits(40),
        verification(),
        Some(&pricing()),
    ));
    assert!(
        matches!(reopened, Err(ReservationError::AccountExists { generation: named }) if named == generation.0),
        "{reopened:?}"
    );
    let cases = [
        (
            "lower",
            Amendment {
                limits: BudgetLimits {
                    max_calls: 9,
                    ..limits(14)
                },
                ..operator_amendment()
            },
        ),
        (
            "equal",
            Amendment {
                limits: limits(10),
                ..operator_amendment()
            },
        ),
        (
            "lower_money",
            Amendment {
                limits: BudgetLimits {
                    max_cost_micros: Some(1),
                    ..limits(14)
                },
                ..operator_amendment()
            },
        ),
        (
            "earlier_deadline",
            Amendment {
                limits: BudgetLimits {
                    expires_at_unix_ms: DEADLINE - 1,
                    ..limits(14)
                },
                ..operator_amendment()
            },
        ),
    ];
    for (name, amendment) in cases {
        let refused = block(amend(
            &authority,
            &scope(&cancel),
            &head,
            generation,
            amendment,
        ));
        assert!(
            matches!(refused, Err(ReservationError::NotAnIncrease)),
            "{name}: {refused:?}"
        );
    }
    for (field, amendment) in [
        (
            "operator",
            Amendment {
                operator: String::new(),
                ..operator_amendment()
            },
        ),
        (
            "reason",
            Amendment {
                reason: String::new(),
                ..operator_amendment()
            },
        ),
    ] {
        let refused = block(amend(
            &authority,
            &scope(&cancel),
            &head,
            generation,
            amendment,
        ));
        assert!(
            matches!(refused, Err(ReservationError::EmptyField(named)) if named == field),
            "{field}: {refused:?}"
        );
    }
    assert_eq!(world.remote_record(&work).unwrap(), *head.record());

    let amended = match block(amend(
        &authority,
        &scope(&cancel),
        &head,
        generation,
        operator_amendment(),
    )) {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("an increase by a named operator is recorded: {other:?}"),
    };
    let remote = world.remote_record(&work).unwrap();
    assert_eq!(remote, *amended.record());
    let account = account(&remote).unwrap();
    assert_eq!(account.limits, limits(10));
    assert_eq!(account.amendments, vec![operator_amendment()]);
    assert_eq!(account.effective(), &limits(14));
}

#[test]
fn one_admitted_attempt_holds_one_open_envelope_at_a_time() {
    let world = World::new();
    let cancel = CancellationToken::new();
    let work = work_key("jira:ISP-S6");
    let generation = generation_of(&work);
    let authority = open(&world.clone_of("a"), path(&world.remote), work.clone());
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, generation, OWNER);
    let head = stored(block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        limits(10),
        verification(),
        Some(&pricing()),
    )));
    let first_worker = lease.clone();
    let second_worker = lease.clone();
    let held = stored(block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &first_worker,
        &head,
        request("first-worker", Purpose::Implementation, small()),
    )));
    let shared = block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &second_worker,
        &held,
        request("second-worker", Purpose::Verification, small()),
    ));
    let open_id = envelope_id(generation, 1, "first-worker");
    assert!(
        matches!(shared, Err(ReservationError::EnvelopeOpen { id, epoch: 1 }) if id == open_id),
        "{shared:?}"
    );
    assert_eq!(world.remote_record(&work).unwrap(), *held.record());

    let settled = match block(settle(
        &authority,
        &scope(&cancel),
        &clock,
        &first_worker,
        &held,
        open_id,
        EnvelopeUse::Measured(small().spent()),
    )) {
        Ok(Proceeded::Ran(Settled::Stored(head))) => *head,
        other => panic!("the owner settles its envelope: {other:?}"),
    };
    let next = stored(block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &second_worker,
        &settled,
        request("second-worker", Purpose::Verification, small()),
    )));
    let ids: Vec<_> = next
        .record()
        .reservations
        .iter()
        .map(|entry| entry.id)
        .collect();
    assert_eq!(
        ids,
        vec![open_id, envelope_id(generation, 1, "second-worker")]
    );
}

#[test]
fn refusals_redact_remote_user_information_and_name_no_repository_path_outside_store_refusals() {
    let world = World::new();
    let cancel = CancellationToken::new();
    let work = work_key("jira:ISP-S5");
    let generation = generation_of(&work);
    let authority = open(&world.clone_of("a"), path(&world.remote), work.clone());
    let clock = TestClock::at(ACQUIRED_AT);
    let (lease, head) = leased(&authority, &clock, None, generation, OWNER);
    let head = stored(block(open_account(
        &authority,
        &scope(&cancel),
        &clock,
        Some(&head),
        generation,
        limits(10),
        verification(),
        Some(&pricing()),
    )));
    let head = stored(block(reserve(
        &authority,
        &scope(&cancel),
        &clock,
        &lease,
        &head,
        request("first", Purpose::Implementation, envelope()),
    )));

    let unreachable = world.dir.path().join("unreachable");
    git(
        world.dir.path(),
        &["init", "-q", "-b", "main", path(&unreachable)],
    );
    let echo = world.dir.path().join("echoing-ssh");
    std::fs::write(
        &echo,
        "#!/bin/sh\necho \"ssh: connect to $* refused\" >&2\nexit 255\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&echo, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(&unreachable, &["config", "core.sshCommand", path(&echo)]);
    let credentialed = open(
        &unreachable,
        "ssh://tk9xq7@example.invalid/record.git",
        work.clone(),
    );

    let refusals: Vec<ReservationError> = vec![
        block(reserve(
            &authority,
            &scope(&cancel),
            &clock,
            &lease,
            &head,
            request("first", Purpose::Implementation, envelope()),
        ))
        .unwrap_err(),
        block(reserve(
            &authority,
            &scope(&cancel),
            &clock,
            &lease,
            &head,
            request("second", Purpose::Implementation, envelope()),
        ))
        .unwrap_err(),
        block(settle(
            &authority,
            &scope(&cancel),
            &clock,
            &lease,
            &head,
            envelope_id(generation, 1, "absent"),
            EnvelopeUse::Unknown,
        ))
        .unwrap_err(),
        block(open_account(
            &authority,
            &scope(&cancel),
            &clock,
            Some(&head),
            generation,
            limits(40),
            verification(),
            Some(&pricing()),
        ))
        .unwrap_err(),
        block(amend(
            &authority,
            &scope(&cancel),
            &head,
            generation,
            Amendment {
                limits: limits(10),
                ..operator_amendment()
            },
        ))
        .unwrap_err(),
        block(open_account(
            &credentialed,
            &scope(&cancel),
            &clock,
            None,
            generation,
            limits(10),
            verification(),
            Some(&pricing()),
        ))
        .unwrap_err(),
    ];
    let names: Vec<&str> = refusals.iter().map(refusal_name).collect();
    assert_eq!(
        names,
        vec![
            "taken",
            "envelope_open",
            "not_reserved",
            "account_exists",
            "not_an_increase",
            "update"
        ]
    );
    let transported = refusals.last().unwrap().to_string();
    assert!(
        transported.contains("[redacted]@example.invalid"),
        "the transport refusal names the redacted remote: {transported}"
    );
    let root = world.dir.path().display().to_string();
    for refusal in &refusals {
        for spelled in [refusal.to_string(), format!("{refusal:?}")] {
            assert!(!spelled.contains("tk9xq7"), "{spelled}");
            assert!(!spelled.contains("remote.git"), "{spelled}");
            if !matches!(refusal, ReservationError::Update(_)) {
                assert!(!spelled.contains(&root), "{spelled}");
            }
        }
    }
}

struct Worker {
    owner: String,
    clone: String,
    dir: PathBuf,
    child: Child,
    sent: usize,
    received: usize,
}

impl Worker {
    fn spawn(world: &World, dir: &Path, invocation: &str, owner: &str, clone: &str) -> Worker {
        let order = json!({
            "owner": owner,
            "name": clone,
            "clone": world.clone_of(clone),
            "remote": world.remote,
            "dir": dir,
            "invocation": invocation,
        });
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "reservation_worker",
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
            owner: owner.to_string(),
            clone: clone.to_string(),
            dir: dir.to_path_buf(),
            child,
            sent: 0,
            received: 0,
        }
    }

    fn send(&mut self, command: &Value) {
        let staged = self
            .dir
            .join(format!("staged-{}-{}", self.clone, self.sent));
        std::fs::write(&staged, command.to_string()).unwrap();
        std::fs::rename(
            &staged,
            self.dir.join(format!("cmd-{}-{}", self.clone, self.sent)),
        )
        .unwrap();
        self.sent += 1;
    }

    fn receive(&mut self) -> Value {
        let name = format!("out-{}-{}", self.clone, self.received);
        self.wait_for(&name);
        self.received += 1;
        serde_json::from_str(&std::fs::read_to_string(self.dir.join(name)).unwrap()).unwrap()
    }

    fn wait_for(&self, name: &str) {
        let deadline = Instant::now() + PATIENT;
        while !self.dir.join(name).exists() {
            assert!(
                Instant::now() < deadline,
                "worker {} ({}) never wrote {name}",
                self.clone,
                self.owner
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn finish(&mut self) {
        let status = self.child.wait().unwrap();
        assert!(status.success(), "worker {} ended {status}", self.clone);
    }
}

struct WorkerState {
    owner: String,
    work: WorkKey,
    authority: RecordAuthority,
    clock: TestClock,
    lease: Option<AdmissionLease>,
}

fn work_as_worker(order: &Value) {
    let owner = order["owner"].as_str().unwrap().to_string();
    let name = order["name"].as_str().unwrap().to_string();
    let clone = PathBuf::from(order["clone"].as_str().unwrap());
    let remote = order["remote"].as_str().unwrap();
    let dir = PathBuf::from(order["dir"].as_str().unwrap());
    let work = work_key(order["invocation"].as_str().unwrap());
    let authority = open(&clone, remote, work.clone());
    let mut state = WorkerState {
        owner,
        work,
        authority,
        clock: TestClock::at(0),
        lease: None,
    };
    for index in 0.. {
        let path = dir.join(format!("cmd-{name}-{index}"));
        let deadline = Instant::now() + PATIENT;
        while !path.exists() {
            assert!(Instant::now() < deadline, "no command {index} arrived");
            std::thread::sleep(Duration::from_millis(1));
        }
        let command: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let out = state.perform(&command, &dir, &name, index);
        let staged = dir.join(format!("staged-out-{name}-{index}"));
        std::fs::write(&staged, out.to_string()).unwrap();
        std::fs::rename(&staged, dir.join(format!("out-{name}-{index}"))).unwrap();
        if command["op"] == "exit" {
            break;
        }
    }
}

impl WorkerState {
    fn perform(&mut self, command: &Value, dir: &Path, name: &str, index: usize) -> Value {
        let cancel = CancellationToken::new();
        let generation = generation_of(&self.work);
        if let Some(now) = command["now"].as_u64() {
            self.clock.set(now);
        }
        match command["op"].as_str().unwrap() {
            "race" => {
                let observed = block(self.authority.read(&cancel)).unwrap();
                std::fs::write(dir.join(format!("armed-{name}-{index}")), b"armed").unwrap();
                let go = dir.join(format!("go-{index}"));
                let deadline = Instant::now() + PATIENT;
                while !go.exists() {
                    assert!(Instant::now() < deadline, "the race never started");
                    std::thread::sleep(Duration::from_millis(1));
                }
                let term = command["term"].as_u64().unwrap();
                let attempt = |observed: Option<&RecordHead>| {
                    block(acquire(
                        &self.authority,
                        &scope(&cancel),
                        &self.clock,
                        observed,
                        generation,
                        &self.owner,
                        term,
                    ))
                };
                let mut acquired = attempt(observed.as_ref());
                let acquired_first = acquire_name(&acquired);
                let mut acquire_conflicts = 0;
                while matches!(acquired, Ok(Proceeded::Conflict { .. }))
                    && acquire_conflicts < RACE_RETRIES
                {
                    acquire_conflicts += 1;
                    let current = block(self.authority.read(&cancel)).unwrap();
                    acquired = attempt(current.as_ref());
                }
                let acquired_final = acquire_name(&acquired);
                let Ok(Proceeded::Ran(Admitted { lease, head })) = acquired else {
                    return json!({"acquire_first": acquired_first, "acquire": acquired_final,
                                  "acquire_conflicts": acquire_conflicts, "final": acquired_final});
                };
                let epoch = lease.epoch();
                self.lease = Some(lease.clone());
                let wanted = EnvelopeRequest {
                    label: command["label"].as_str().unwrap().to_string(),
                    purpose: Purpose::Implementation,
                    allowance: allowance_of(&command["allowance"]),
                };
                let reserved = |observed: &RecordHead| {
                    block(reserve(
                        &self.authority,
                        &scope(&cancel),
                        &self.clock,
                        &lease,
                        observed,
                        wanted.clone(),
                    ))
                };
                let mut last = reserved(&head);
                let reserve_first = reserve_name(&last);
                let mut reserve_conflicts = 0;
                while matches!(last, Ok(Proceeded::Conflict { .. }))
                    && reserve_conflicts < RACE_RETRIES
                {
                    reserve_conflicts += 1;
                    let current = block(self.authority.read(&cancel)).unwrap().unwrap();
                    last = reserved(&current);
                }
                json!({"acquire_first": acquired_first, "acquire": acquired_final,
                       "acquire_conflicts": acquire_conflicts, "epoch": epoch,
                       "reserve_first": reserve_first, "reserve_conflicts": reserve_conflicts,
                       "final": reserve_name(&last)})
            }
            "acquire" => {
                let head = block(self.authority.read(&cancel)).unwrap();
                let term = command["term"].as_u64().unwrap();
                let acquired = block(acquire(
                    &self.authority,
                    &scope(&cancel),
                    &self.clock,
                    head.as_ref(),
                    generation,
                    &self.owner,
                    term,
                ));
                let outcome = acquire_name(&acquired);
                match acquired {
                    Ok(Proceeded::Ran(Admitted { lease, .. })) => {
                        let epoch = lease.epoch();
                        self.lease = Some(lease);
                        json!({"outcome": outcome, "epoch": epoch})
                    }
                    _ => json!({"outcome": outcome}),
                }
            }
            "open" => {
                let head = block(self.authority.read(&cancel)).unwrap();
                let opened = block(open_account(
                    &self.authority,
                    &scope(&cancel),
                    &self.clock,
                    head.as_ref(),
                    generation,
                    limits(command["max_calls"].as_u64().unwrap()),
                    verification(),
                    Some(&pricing()),
                ));
                json!({"outcome": match opened {
                    Ok(Proceeded::Ran(_)) => "opened".to_string(),
                    Ok(Proceeded::Conflict { .. }) => "conflict".to_string(),
                    Err(error) => refusal_name(&error).to_string(),
                }})
            }
            "reserve" => {
                let observed = block(self.authority.read(&cancel)).unwrap().unwrap();
                let lease = self
                    .lease
                    .clone()
                    .expect("a reserving worker holds a lease");
                let wanted = EnvelopeRequest {
                    label: command["label"].as_str().unwrap().to_string(),
                    purpose: match command["purpose"].as_str().unwrap() {
                        "implementation" => Purpose::Implementation,
                        "verification" => Purpose::Verification,
                        other => panic!("no purpose is named {other}"),
                    },
                    allowance: allowance_of(&command["allowance"]),
                };
                let attempt = |observed: &RecordHead| {
                    block(reserve(
                        &self.authority,
                        &scope(&cancel),
                        &self.clock,
                        &lease,
                        observed,
                        wanted.clone(),
                    ))
                };
                let first = attempt(&observed);
                let (first_name, last) = match first {
                    Ok(Proceeded::Conflict { .. }) => {
                        let current = block(self.authority.read(&cancel)).unwrap().unwrap();
                        ("conflict".to_string(), attempt(&current))
                    }
                    other => (reserve_name(&other), other),
                };
                json!({"first": first_name, "final": reserve_name(&last)})
            }
            "dispatch" => {
                std::fs::write(dir.join(format!("dispatched-{name}")), b"dispatched").unwrap();
                json!({"outcome": "dispatched"})
            }
            "settle" => {
                let observed = block(self.authority.read(&cancel)).unwrap().unwrap();
                let lease = self.lease.clone().expect("a settling worker holds a lease");
                let id = envelope_id(
                    generation,
                    command["epoch"].as_u64().unwrap(),
                    command["label"].as_str().unwrap(),
                );
                let used = match &command["use"] {
                    Value::String(unknown) if unknown == "unknown" => EnvelopeUse::Unknown,
                    measured => EnvelopeUse::Measured(spent_of(&measured["measured"])),
                };
                let settled = block(settle(
                    &self.authority,
                    &scope(&cancel),
                    &self.clock,
                    &lease,
                    &observed,
                    id,
                    used,
                ));
                json!({"outcome": match settled {
                    Ok(Proceeded::Ran(Settled::Stored(_))) => "stored".to_string(),
                    Ok(Proceeded::Ran(Settled::Replayed)) => "replayed".to_string(),
                    Ok(Proceeded::Conflict { .. }) => "conflict".to_string(),
                    Err(error) => refusal_name(&error).to_string(),
                }})
            }
            "exit" => json!({"outcome": "exit"}),
            other => panic!("no worker command is named {other}"),
        }
    }
}

fn acquire_name(outcome: &Result<Proceeded<Admitted>, LeaseError>) -> String {
    match outcome {
        Ok(Proceeded::Ran(_)) => "admitted".to_string(),
        Ok(Proceeded::Conflict { .. }) => "conflict".to_string(),
        Err(LeaseError::Held { .. }) => "held".to_string(),
        Err(other) => format!("lease: {other}"),
    }
}

fn reserve_name(outcome: &Result<Proceeded<RecordHead>, ReservationError>) -> String {
    match outcome {
        Ok(Proceeded::Ran(_)) => "reserved".to_string(),
        Ok(Proceeded::Conflict { .. }) => "conflict".to_string(),
        Err(error) => refusal_name(error).to_string(),
    }
}

fn refusal_name(error: &ReservationError) -> &'static str {
    match error {
        ReservationError::NoAccount { .. } => "no_account",
        ReservationError::AccountExists { .. } => "account_exists",
        ReservationError::VerificationWithheld { .. } => "verification_withheld",
        ReservationError::VerificationAllowance { .. } => "verification_allowance",
        ReservationError::Accounting(AccountingError::Budget(BudgetError::Exhausted {
            ..
        })) => "exhausted",
        ReservationError::Accounting(_) => "accounting",
        ReservationError::Taken { .. } => "taken",
        ReservationError::EnvelopeOpen { .. } => "envelope_open",
        ReservationError::NotReserved { .. } => "not_reserved",
        ReservationError::SettledDifferently { .. } => "settled_differently",
        ReservationError::ForeignMeasure { .. } => "foreign_measure",
        ReservationError::NotAnIncrease => "not_an_increase",
        ReservationError::EmptyField(_) => "empty_field",
        ReservationError::Lease(_) => "lease",
        ReservationError::Update(_) => "update",
    }
}

fn entry(record: &WorkRecord, id: fiddle_runtime::core::Digest) -> &ReservationEntry {
    record
        .reservations
        .iter()
        .find(|entry| entry.id == id)
        .unwrap_or_else(|| panic!("the record holds the envelope {id}"))
}

fn charge(entry: &ReservationEntry) -> Spent {
    entry
        .settlement
        .as_ref()
        .map_or_else(|| entry.allowance.spent(), |settled| settled.charged)
}

fn totals(record: &WorkRecord) -> (Spent, Spent) {
    let sum = |purpose: Purpose| {
        record
            .reservations
            .iter()
            .filter(|entry| entry.purpose == purpose)
            .map(charge)
            .fold(Spent::default(), |total, charged| Spent {
                calls: total.calls + charged.calls,
                processed_tokens: total.processed_tokens + charged.processed_tokens,
                cost_micros: total.cost_micros + charged.cost_micros,
            })
    };
    (sum(Purpose::Implementation), sum(Purpose::Verification))
}

fn account(record: &WorkRecord) -> Option<&AccountEntry> {
    record.accounts.first()
}

fn leased(
    authority: &RecordAuthority,
    clock: &TestClock,
    observed: Option<&RecordHead>,
    generation: GenerationId,
    owner: &str,
) -> (AdmissionLease, RecordHead) {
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

fn stored(outcome: Result<Proceeded<RecordHead>, ReservationError>) -> RecordHead {
    match outcome {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("expected a stored record, got {other:?}"),
    }
}

fn request(label: &str, purpose: Purpose, allowance: Reservation) -> EnvelopeRequest {
    EnvelopeRequest {
        label: label.to_string(),
        purpose,
        allowance,
    }
}

fn limits(max_calls: u64) -> BudgetLimits {
    BudgetLimits {
        max_calls,
        max_processed_tokens: max_calls * 1_000,
        max_cost_micros: Some(max_calls * 10_000),
        expires_at_unix_ms: DEADLINE,
    }
}

fn verification() -> Spent {
    Spent {
        calls: 2,
        processed_tokens: 2_000,
        cost_micros: 20_000,
    }
}

fn first_use() -> Spent {
    Spent {
        calls: 3,
        processed_tokens: 3_000,
        cost_micros: 30_000,
    }
}

fn operator_amendment() -> Amendment {
    Amendment {
        operator: "operator".to_string(),
        reason: "the generation needs one more implementation envelope".to_string(),
        limits: limits(14),
    }
}

fn rates() -> TokenRates {
    TokenRates {
        fresh_input: 4_000_000,
        cache_read: 1_000_000,
        cache_write: 5_000_000,
        output: 8_000_000,
    }
}

fn pricing() -> Pricing {
    Pricing::conservative(
        PriceProfile::new("r1", "USD", rates()).unwrap(),
        ProviderContract {
            shape: UsageShape {
                cache: CacheReport::BesideInput,
                reasoning: ReasoningReport::InsideOutput,
            },
            reports_usage: true,
            caps_output: true,
        },
    )
    .unwrap()
}

fn priced(calls: u64) -> Reservation {
    Reservation {
        calls,
        processed_tokens: calls * 1_000,
        cost: Some(EstimatedCost {
            micros: calls * 10_000,
            revision: PriceRevision::new("r1").unwrap(),
            rates: rates(),
        }),
    }
}

fn envelope() -> Reservation {
    priced(4)
}

fn small() -> Reservation {
    priced(2)
}

fn allowance_json(allowance: &Reservation) -> Value {
    serde_json::to_value(allowance).unwrap()
}

fn allowance_of(value: &Value) -> Reservation {
    serde_json::from_value(value.clone()).unwrap()
}

fn spent_json(spent: &Spent) -> Value {
    serde_json::to_value(spent).unwrap()
}

fn spent_of(value: &Value) -> Spent {
    serde_json::from_value(value.clone()).unwrap()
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
        for name in ["a", "b", "c", "d"] {
            git(
                dir.path(),
                &["clone", "-q", path(&remote), path(&dir.path().join(name))],
            );
        }
        World { dir, remote }
    }

    fn clone_of(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn remote_record(&self, work: &WorkKey) -> Option<WorkRecord> {
        self.remote_chain(work).pop().map(|(_, record)| record)
    }

    fn remote_chain(&self, work: &WorkKey) -> Vec<(String, WorkRecord)> {
        let verify = tempfile::tempdir().unwrap();
        git(verify.path(), &["init", "-q", "-b", "main"]);
        let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work.as_str());
        let fetched = test_git(verify.path())
            .args(["fetch", "-q", "--no-tags", path(&self.remote), &record_ref])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        if !fetched.success() {
            return vec![];
        }
        let listing = git(
            verify.path(),
            &["rev-list", "--first-parent", "--reverse", "FETCH_HEAD"],
        );
        listing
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
}

fn observe(authority: &RecordAuthority) -> RecordHead {
    block(authority.read(&CancellationToken::new()))
        .unwrap()
        .unwrap()
}

fn scope(cancel: &CancellationToken) -> RecordScope<'_> {
    RecordScope {
        capability: CapabilityId("record.reservation"),
        project: "fiddle",
        invocation_ref: "jira:ISP-B",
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
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}
