use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fiddle_runtime::core::{
    CapabilityId, DefinitionContract, DefinitionDigest, DeploymentRule, Digest, EffectName,
    GenerationId, InvocationRef, NodeId, NodeKey, ProducerDigest, ProducerProfile, RequestKey,
    WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::artifact::{artifact_digest, ArtifactKind, ArtifactRef, ObjectId};
use fiddle_runtime::factory::claim::ClaimPhase;
use fiddle_runtime::factory::lease::{
    acquire, claim, renew, AdmissionLease, Admitted, ClaimRequest, Clock, LeaseError,
};
use fiddle_runtime::factory::record::{
    CompareResult, LeaseEntry, OutputBinding, RecordHead, WorkRecord,
};
use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
use fiddle_runtime::factory::retain::{
    retain, retain_under, supersede, supersede_under, RetainError, Retention,
};
use fiddle_runtime::git::GitCli;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const WORKER: &str = "FIDDLE_LEASE_WORKER";
const NAMESPACE: &str = "fiddle/meta";
const PATIENT: Duration = Duration::from_secs(60);
const ROUNDS: usize = 20;
const TERM_MS: u64 = 10_000;
const ACQUIRED_AT: u64 = 1_000;
const EXPIRES_AT: u64 = ACQUIRED_AT + TERM_MS;

#[test]
fn acquire_admission_epochs_through_record_compare_and_swap() {
    let measured =
        exercise(json!({"owners":["old","new"],"expire_old":true,"late_old_publication":true}));
    println!("{measured}");
    assert_eq!(measured["one_admitted_owner"], json!(true));
    assert_eq!(measured["epoch_increases"], json!(true));
    assert_eq!(measured["late_output_refused"], json!(true));
    assert_eq!(measured["late_new_claim_refused"], json!(true));
    assert_eq!(measured["destination_fencing_claimed"], json!(false));
    assert_eq!(
        measured["admitted_owners_published"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["applying_claim_preserved"],
        json!(true),
        "{measured}"
    );
    assert_eq!(measured["rounds_run"], json!(ROUNDS), "{measured}");
}

#[test]
fn only_the_current_owner_renews_and_only_a_new_epoch_follows_expiry() {
    let world = World::new();
    let old = world.authority("a");
    let new = world.authority("b");
    let clock = TestClock::at(0);
    let generation = world.generation();

    let first = admitted(block(acquire(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        None,
        generation,
        "old",
        100,
    )));
    clock.set(50);
    let renewed = admitted(block(renew(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &first.head,
        &first.lease,
        100,
    )));
    clock.set(60);
    let stale_renewal = lease_outcome(block(renew(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &first.head,
        &first.lease,
        100,
    )));
    clock.set(120);
    let rival = lease_outcome(block(acquire(
        &new,
        &scope(&CancellationToken::new()),
        &clock,
        Some(&observe(&new)),
        generation,
        "new",
        100,
    )));
    clock.set(150);
    let expired_renewal = lease_outcome(block(renew(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &renewed.head,
        &renewed.lease,
        100,
    )));
    let successor = admitted(block(acquire(
        &new,
        &scope(&CancellationToken::new()),
        &clock,
        Some(&observe(&new)),
        generation,
        "new",
        100,
    )));
    clock.set(160);
    let superseded_renewal = lease_outcome(block(renew(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &observe(&old),
        &renewed.lease,
        100,
    )));
    let successor_renewal = lease_outcome(block(renew(
        &new,
        &scope(&CancellationToken::new()),
        &clock,
        &successor.head,
        &successor.lease,
        100,
    )));

    let measured = json!({
        "first": [first.lease.epoch(), first.lease.expires_at_ms()],
        "renewed": [renewed.lease.epoch(), renewed.lease.expires_at_ms()],
        "rival_before_expiry": rival,
        "renewal_from_a_moved_head": stale_renewal,
        "renewal_at_expiry": expired_renewal,
        "successor": [successor.lease.owner(), successor.lease.epoch(), successor.lease.expires_at_ms()],
        "renewal_after_supersession": superseded_renewal,
        "successor_renewal": successor_renewal,
        "remote_lease": lease_of(&world.remote_record().unwrap(), generation),
    });
    assert_eq!(
        measured,
        json!({
            "first": [1, 100],
            "renewed": [1, 150],
            "rival_before_expiry": "held",
            "renewal_from_a_moved_head": "conflict",
            "renewal_at_expiry": "expired",
            "successor": ["new", 2, 250],
            "renewal_after_supersession": "superseded",
            "successor_renewal": "admitted",
            "remote_lease": {"owner": "new", "epoch": 2, "expires_at_ms": 260},
        })
    );
}

#[test]
fn an_acquisition_from_a_moved_head_conflicts_and_writes_nothing() {
    let world = World::new();
    let old = world.authority("a");
    let new = world.authority("b");
    let clock = TestClock::at(0);
    let generation = world.generation();
    let first = admitted(block(acquire(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        None,
        generation,
        "old",
        100,
    )));
    let rival = lease_outcome(block(acquire(
        &new,
        &scope(&CancellationToken::new()),
        &clock,
        None,
        generation,
        "new",
        100,
    )));
    let chain: Vec<String> = world
        .remote_chain(&world.work)
        .into_iter()
        .map(|(revision, _)| revision)
        .collect();
    assert_eq!(
        json!({
            "rival": rival,
            "remote_lease": lease_of(&world.remote_record().unwrap(), generation),
            "remote_revisions": chain,
        }),
        json!({
            "rival": "conflict",
            "remote_lease": {"owner": "old", "epoch": 1, "expires_at_ms": 100},
            "remote_revisions": [first.head.revision()],
        })
    );
}

#[test]
fn a_superseded_owner_that_re_offers_an_output_its_head_holds_is_not_retained() {
    let world = World::new();
    let old = world.authority("a");
    let new = world.authority("b");
    let clock = TestClock::at(0);
    let generation = world.generation();
    let first = admitted(block(acquire(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        None,
        generation,
        "old",
        100,
    )));
    let output = output_for(&world.clone_of("a"), &world.work, generation, "held");
    let offered = retain_outcome(block(retain_under(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &first.lease,
        &first.head,
        std::slice::from_ref(&output),
    )));
    let held = observe(&old);
    let again = retain_outcome(block(retain_under(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &first.lease,
        &held,
        std::slice::from_ref(&output),
    )));
    clock.set(200);
    let successor = admitted(block(acquire(
        &new,
        &scope(&CancellationToken::new()),
        &clock,
        Some(&observe(&new)),
        generation,
        "new",
        100,
    )));
    clock.set(50);
    let late = retain_outcome(block(retain_under(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &first.lease,
        &held,
        std::slice::from_ref(&output),
    )));
    let record = world.remote_record().unwrap();
    assert_eq!(
        json!({
            "offered": offered,
            "re_offered_while_current": again,
            "re_offered_after_supersession": late,
            "remote_lease": lease_of(&record, generation),
            "successor_epoch": successor.lease.epoch(),
        }),
        json!({
            "offered": "retained",
            "re_offered_while_current": "retained",
            "re_offered_after_supersession": "conflict",
            "remote_lease": {"owner": "new", "epoch": 2, "expires_at_ms": 300},
            "successor_epoch": 2,
        })
    );
}

#[test]
fn a_leased_generation_supersedes_an_output_only_under_its_current_lease() {
    let world = World::new();
    let old = world.authority("a");
    let new = world.authority("b");
    let clock = TestClock::at(0);
    let generation = world.generation();
    let variant = |output: &OutputBinding, label: &str| OutputBinding {
        key: NodeKey {
            input: Digest::of_fields("test.variant", &[label.as_bytes()]),
            ..output.key.clone()
        },
        ..output.clone()
    };
    let first = admitted(block(acquire(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        None,
        generation,
        "old",
        100,
    )));
    let held = output_for(&world.clone_of("a"), &world.work, generation, "held");
    let retained = retain_outcome(block(retain_under(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &first.lease,
        &first.head,
        std::slice::from_ref(&held),
    )));
    clock.set(200);
    let replacement = variant(&held, "replacement");
    let unleased = retain_outcome(block(supersede(
        &new,
        &scope(&CancellationToken::new()),
        &observe(&new),
        std::slice::from_ref(&held),
        std::slice::from_ref(&replacement),
    )));
    let successor = admitted(block(acquire(
        &new,
        &scope(&CancellationToken::new()),
        &clock,
        Some(&observe(&new)),
        generation,
        "new",
        100,
    )));
    let current = retain_outcome(block(supersede_under(
        &new,
        &scope(&CancellationToken::new()),
        &clock,
        &successor.lease,
        &successor.head,
        std::slice::from_ref(&held),
        std::slice::from_ref(&replacement),
    )));
    let stale_variant = variant(&held, "stale");
    clock.set(250);
    let stale = retain_outcome(block(supersede_under(
        &old,
        &scope(&CancellationToken::new()),
        &clock,
        &first.lease,
        &observe(&old),
        std::slice::from_ref(&replacement),
        std::slice::from_ref(&stale_variant),
    )));
    clock.set(400);
    let expired = retain_outcome(block(supersede_under(
        &new,
        &scope(&CancellationToken::new()),
        &clock,
        &successor.lease,
        &observe(&new),
        std::slice::from_ref(&replacement),
        std::slice::from_ref(&stale_variant),
    )));
    let record = world.remote_record().unwrap();
    assert_eq!(
        json!({
            "retained": retained,
            "unleased_supersession": unleased,
            "supersession_under_the_current_lease": current,
            "supersession_by_the_superseded_owner": stale,
            "supersession_under_an_expired_lease": expired,
            "remote_inputs": record
                .outputs
                .iter()
                .map(|output| output.key.input)
                .collect::<Vec<_>>(),
            "remote_lease": lease_of(&record, generation),
        }),
        json!({
            "retained": "retained",
            "unleased_supersession": "leased",
            "supersession_under_the_current_lease": "retained",
            "supersession_by_the_superseded_owner": "superseded",
            "supersession_under_an_expired_lease": "expired",
            "remote_inputs": [replacement.key.input],
            "remote_lease": {"owner": "new", "epoch": 2, "expires_at_ms": 300},
        })
    );
}

#[test]
fn retention_outside_the_lease_and_unleased_retention_of_a_leased_generation_are_refused() {
    let world = World::new();
    let authority = world.authority("a");
    let clock = TestClock::at(0);
    let generation = world.generation();
    let first = admitted(block(acquire(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        None,
        generation,
        "old",
        TERM_MS,
    )));

    let leased = output_for(&world.clone_of("a"), &world.work, generation, "unleased");
    let unleased = retain_outcome(block(retain(
        &authority,
        &scope(&CancellationToken::new()),
        Some(&first.head),
        std::slice::from_ref(&leased),
    )));

    let foreign = GenerationId(Digest::of_fields("test.generation", &[b"other"]));
    let outside = output_for(&world.clone_of("a"), &world.work, foreign, "outside");
    let outside_lease = retain_outcome(block(retain_under(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        &first.lease,
        &first.head,
        std::slice::from_ref(&outside),
    )));
    let other_generation = retain_outcome(block(retain(
        &authority,
        &scope(&CancellationToken::new()),
        Some(&first.head),
        std::slice::from_ref(&outside),
    )));
    let under_lease = retain_outcome(block(retain_under(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        &first.lease,
        &observe(&authority),
        std::slice::from_ref(&leased),
    )));

    let record = world.remote_record().unwrap();
    assert_eq!(
        json!({
            "unleased_retention_of_a_leased_generation": unleased,
            "output_outside_the_lease": outside_lease,
            "unleased_retention_of_another_generation": other_generation,
            "output_under_the_lease": under_lease,
            "remote_outputs": record.outputs.iter().map(|output| output.key.node.as_str().to_string()).collect::<Vec<_>>(),
        }),
        json!({
            "unleased_retention_of_a_leased_generation": "leased",
            "output_outside_the_lease": "outside_lease",
            "unleased_retention_of_another_generation": "retained",
            "output_under_the_lease": "retained",
            "remote_outputs": ["implement/outside", "implement/unleased"],
        })
    );
}

#[test]
fn a_claim_identity_is_never_reused_and_an_exhausted_epoch_is_refused() {
    let world = World::new();
    let authority = world.authority("a");
    let clock = TestClock::at(0);
    let generation = world.generation();
    let first = admitted(block(acquire(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        None,
        generation,
        "old",
        TERM_MS,
    )));
    let stored = claim_outcome(block(claim(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        &first.head,
        &first.lease,
        claim_request("comment"),
    )));
    let reused = claim_outcome(block(claim(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        &observe(&authority),
        &first.lease,
        claim_request("comment"),
    )));
    let another = claim_outcome(block(claim(
        &authority,
        &scope(&CancellationToken::new()),
        &clock,
        &observe(&authority),
        &first.lease,
        claim_request("label"),
    )));
    let claims: Vec<Value> = world
        .remote_record()
        .unwrap()
        .claims
        .iter()
        .map(|claim| json!([claim.resource, claim.epoch, format!("{:?}", claim.phase)]))
        .collect();

    let exhausted = |epoch: u64, term_ms: u64| {
        let world = World::new();
        let authority = world.authority("a");
        let generation = world.generation();
        let mut record = WorkRecord::empty(world.work.clone());
        record.leases.push(LeaseEntry {
            generation,
            owner: "old".into(),
            epoch,
            expires_at_ms: 10,
        });
        let cancel = CancellationToken::new();
        let CompareResult::Stored(head) =
            block(authority.update(&scope(&cancel), None, &record)).unwrap()
        else {
            panic!("the first record write races nothing");
        };
        let clock = TestClock::at(20);
        match block(acquire(
            &authority,
            &scope(&cancel),
            &clock,
            Some(&head),
            generation,
            "new",
            term_ms,
        )) {
            Ok(Proceeded::Ran(admitted)) => {
                json!([admitted.lease.epoch(), admitted.lease.expires_at_ms()])
            }
            other => json!(lease_outcome(other)),
        }
    };

    assert_eq!(
        json!({
            "first_claim": stored,
            "reused_identity": reused,
            "another_identity": another,
            "remote_claims": claims,
            "after_the_last_epoch": exhausted(u64::MAX, TERM_MS),
            "before_the_last_epoch": exhausted(u64::MAX - 1, TERM_MS),
            "past_the_last_instant": exhausted(1, u64::MAX - 19),
            "at_the_last_instant": exhausted(1, u64::MAX - 20),
        }),
        json!({
            "first_claim": "stored",
            "reused_identity": "claim_taken",
            "another_identity": "stored",
            "remote_claims": [["comment", 1, "Prepared"], ["label", 1, "Prepared"]],
            "after_the_last_epoch": "epoch_exhausted",
            "before_the_last_epoch": [u64::MAX, 20 + TERM_MS],
            "past_the_last_instant": "term_overflow",
            "at_the_last_instant": [2, u64::MAX],
        })
    );
}

#[test]
#[ignore = "runs only as a worker process that acquire_admission_epochs_through_record_compare_and_swap spawns"]
fn lease_worker() {
    let order: Value = serde_json::from_str(
        &std::env::var(WORKER).expect("this test runs only as a spawned worker process"),
    )
    .unwrap();
    work_as_worker(&order);
}

fn exercise(input: Value) -> Value {
    let owners: Vec<String> = input["owners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|owner| owner.as_str().unwrap().to_string())
        .collect();
    assert_eq!(owners.len(), 2, "this driver races two owners");
    assert_eq!(input["expire_old"], json!(true));
    assert_eq!(input["late_old_publication"], json!(true));

    let world = World::new();
    let rounds: Vec<Value> = (0..ROUNDS)
        .map(|round| play_round(&world, &owners, round))
        .collect();
    let all = |field: &str| rounds.iter().all(|round| round[field] == json!(true));
    json!({
        "rounds_run": rounds.len(),
        "one_admitted_owner": all("one_admitted_owner"),
        "epoch_increases": all("epoch_increases"),
        "late_output_refused": all("late_output_refused"),
        "late_new_claim_refused": all("late_new_claim_refused"),
        "destination_fencing_claimed": !all("claims_untouched_by_supersession"),
        "admitted_owners_published": all("admitted_owners_published"),
        "applying_claim_preserved": all("applying_claim_preserved"),
        "rounds": rounds,
    })
}

fn play_round(world: &World, owners: &[String], round: usize) -> Value {
    let invocation = format!("jira:ISP-L{round}");
    let work = work_key(&invocation);
    let dir = world.dir.path().join(format!("round-{round}"));
    std::fs::create_dir_all(&dir).unwrap();
    let mut workers: Vec<Worker> = owners
        .iter()
        .zip(["a", "b"])
        .map(|(owner, clone)| Worker::spawn(world, &dir, &invocation, owner, clone))
        .collect();

    let race = json!({"op": "acquire", "now": ACQUIRED_AT, "term": TERM_MS, "barrier": true});
    for worker in &mut workers {
        worker.send(&race);
    }
    for worker in &workers {
        worker.wait_for(&format!("armed-{}-0", worker.owner));
    }
    std::fs::write(dir.join("go-0"), b"go").unwrap();
    let raced: Vec<Value> = workers.iter_mut().map(Worker::receive).collect();
    let winner_index = raced.iter().position(|out| out["final"] == "admitted");
    let admitted_count = raced
        .iter()
        .filter(|out| out["final"] == "admitted")
        .count();
    let held_count = raced.iter().filter(|out| out["final"] == "held").count();
    let winner_index = winner_index.unwrap_or(0);
    let loser_index = 1 - winner_index;
    let winner = workers[winner_index].owner.clone();

    let mut steps = serde_json::Map::new();
    let mut ask = |workers: &mut Vec<Worker>, index: usize, name: &str, command: Value| {
        workers[index].send(&command);
        let out = workers[index].receive();
        steps.insert(name.to_string(), out.clone());
        out
    };
    let early_output = ask(
        &mut workers,
        winner_index,
        "early_output",
        json!({"op": "publish", "now": 2_000, "head": "held", "label": "early"}),
    );
    let early_claim = ask(
        &mut workers,
        winner_index,
        "early_claim",
        json!({"op": "claim", "now": 2_000, "head": "held", "label": "early"}),
    );
    let applying = ask(
        &mut workers,
        winner_index,
        "applying",
        json!({"op": "applying", "label": "early"}),
    );
    let supersession = ask(
        &mut workers,
        loser_index,
        "supersession",
        json!({"op": "acquire", "now": EXPIRES_AT + 1_000, "term": TERM_MS, "barrier": false}),
    );
    let late_fresh_output = ask(
        &mut workers,
        winner_index,
        "late_fresh_output",
        json!({"op": "publish", "now": EXPIRES_AT + 1_500, "head": "fresh", "label": "late-fresh"}),
    );
    let late_fresh_claim = ask(
        &mut workers,
        winner_index,
        "late_fresh_claim",
        json!({"op": "claim", "now": EXPIRES_AT + 1_500, "head": "fresh", "label": "late-fresh"}),
    );
    let late_stale_output = ask(
        &mut workers,
        winner_index,
        "late_stale_output",
        json!({"op": "publish", "now": 5_000, "head": "held", "label": "late-stale"}),
    );
    let late_stale_claim = ask(
        &mut workers,
        winner_index,
        "late_stale_claim",
        json!({"op": "claim", "now": 5_000, "head": "held", "label": "late-stale"}),
    );
    let successor_output = ask(
        &mut workers,
        loser_index,
        "successor_output",
        json!({"op": "publish", "now": EXPIRES_AT + 2_000, "head": "held", "label": "successor"}),
    );
    let successor_claim = ask(
        &mut workers,
        loser_index,
        "successor_claim",
        json!({"op": "claim", "now": EXPIRES_AT + 2_000, "head": "held", "label": "successor"}),
    );
    for worker in &mut workers {
        worker.send(&json!({"op": "exit"}));
        worker.receive();
        worker.finish();
    }

    let chain = world.remote_chain(&work);
    let generation = generation_of(&work);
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
    let (_, last) = chain.last().expect("the round wrote a record");
    let nodes: Vec<String> = last
        .outputs
        .iter()
        .map(|output| output.key.node.as_str().to_string())
        .collect();
    let claims: Vec<(String, u64, ClaimPhase)> = last
        .claims
        .iter()
        .map(|claim| (claim.resource.clone(), claim.epoch, claim.phase))
        .collect();
    let supersession_at = chain
        .iter()
        .position(|(_, record)| lease_epoch(record, generation) == Some(2));
    let claims_untouched = match supersession_at {
        Some(at) if at > 0 => chain[at].1.claims == chain[at - 1].1.claims,
        _ => false,
    };
    let loser = workers[loser_index].owner.clone();

    json!({
        "winner": winner,
        "race": raced,
        "steps": steps,
        "lease_history": epochs,
        "remote_nodes": nodes,
        "one_admitted_owner": admitted_count == 1 && held_count == 1
            && raced[winner_index]["first"] == "admitted"
            && epochs.first() == Some(&(winner.clone(), 1)),
        "epoch_increases": epochs == vec![(winner.clone(), 1), (loser.clone(), 2)]
            && supersession["final"] == "admitted"
            && supersession["epoch"] == json!(2),
        "late_output_refused": late_fresh_output["outcome"] == "superseded"
            && late_stale_output["outcome"] == "conflict"
            && !nodes.iter().any(|node| node.starts_with("implement/late")),
        "late_new_claim_refused": late_fresh_claim["outcome"] == "superseded"
            && late_stale_claim["outcome"] == "conflict"
            && !claims.iter().any(|(resource, _, _)| resource.starts_with("late")),
        "admitted_owners_published": early_output["outcome"] == "retained"
            && early_claim["outcome"] == "stored"
            && successor_output["outcome"] == "retained"
            && successor_claim["outcome"] == "stored"
            && nodes == vec!["implement/early".to_string(), "implement/successor".to_string()],
        "applying_claim_preserved": applying["outcome"] == "stored"
            && claims == vec![
                ("early".to_string(), 1, ClaimPhase::Applying),
                ("successor".to_string(), 2, ClaimPhase::Prepared),
            ],
        "claims_untouched_by_supersession": claims_untouched,
    })
}

struct Worker {
    owner: String,
    dir: PathBuf,
    child: Child,
    sent: usize,
    received: usize,
}

impl Worker {
    fn spawn(world: &World, dir: &Path, invocation: &str, owner: &str, clone: &str) -> Worker {
        let order = json!({
            "owner": owner,
            "clone": world.clone_of(clone),
            "remote": world.remote,
            "dir": dir,
            "invocation": invocation,
        });
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "lease_worker",
                "--exact",
                "--ignored",
                "--nocapture",
                "--quiet",
                "--test-threads=1",
            ])
            .env(WORKER, order.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Worker {
            owner: owner.to_string(),
            dir: dir.to_path_buf(),
            child,
            sent: 0,
            received: 0,
        }
    }

    fn send(&mut self, command: &Value) {
        let staged = self
            .dir
            .join(format!("staged-{}-{}", self.owner, self.sent));
        std::fs::write(&staged, command.to_string()).unwrap();
        std::fs::rename(
            &staged,
            self.dir.join(format!("cmd-{}-{}", self.owner, self.sent)),
        )
        .unwrap();
        self.sent += 1;
    }

    fn receive(&mut self) -> Value {
        let name = format!("out-{}-{}", self.owner, self.received);
        self.wait_for(&name);
        self.received += 1;
        serde_json::from_str(&std::fs::read_to_string(self.dir.join(name)).unwrap()).unwrap()
    }

    fn wait_for(&self, name: &str) {
        let deadline = Instant::now() + PATIENT;
        while !self.dir.join(name).exists() {
            assert!(
                Instant::now() < deadline,
                "worker {} never wrote {name}",
                self.owner
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn finish(&mut self) {
        let status = self.child.wait().unwrap();
        assert!(status.success(), "worker {} ended {status}", self.owner);
    }
}

struct WorkerState {
    owner: String,
    clone: PathBuf,
    work: WorkKey,
    authority: RecordAuthority,
    clock: TestClock,
    lease: Option<AdmissionLease>,
    head: Option<RecordHead>,
}

fn work_as_worker(order: &Value) {
    let owner = order["owner"].as_str().unwrap().to_string();
    let clone = PathBuf::from(order["clone"].as_str().unwrap());
    let remote = order["remote"].as_str().unwrap();
    let dir = PathBuf::from(order["dir"].as_str().unwrap());
    let work = work_key(order["invocation"].as_str().unwrap());
    let authority = open(&clone, remote, work.clone());
    let mut state = WorkerState {
        owner: owner.clone(),
        clone,
        work,
        authority,
        clock: TestClock::at(0),
        lease: None,
        head: None,
    };
    for index in 0.. {
        let name = dir.join(format!("cmd-{owner}-{index}"));
        let deadline = Instant::now() + PATIENT;
        while !name.exists() {
            assert!(Instant::now() < deadline, "no command {index} arrived");
            std::thread::sleep(Duration::from_millis(1));
        }
        let command: Value =
            serde_json::from_str(&std::fs::read_to_string(&name).unwrap()).unwrap();
        let out = state.perform(&command, &dir, index);
        let staged = dir.join(format!("staged-out-{owner}-{index}"));
        std::fs::write(&staged, out.to_string()).unwrap();
        std::fs::rename(&staged, dir.join(format!("out-{owner}-{index}"))).unwrap();
        if command["op"] == "exit" {
            break;
        }
    }
}

impl WorkerState {
    fn perform(&mut self, command: &Value, dir: &Path, index: usize) -> Value {
        let cancel = CancellationToken::new();
        let generation = generation_of(&self.work);
        if let Some(now) = command["now"].as_u64() {
            self.clock.set(now);
        }
        match command["op"].as_str().unwrap() {
            "acquire" => {
                let term = command["term"].as_u64().unwrap();
                let observed = block(self.authority.read(&cancel)).unwrap();
                if command["barrier"] == json!(true) {
                    std::fs::write(dir.join(format!("armed-{}-{index}", self.owner)), b"armed")
                        .unwrap();
                    let go = dir.join(format!("go-{index}"));
                    let deadline = Instant::now() + PATIENT;
                    while !go.exists() {
                        assert!(Instant::now() < deadline, "the race never started");
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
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
                let first = attempt(observed.as_ref());
                let (first_name, last) = match first {
                    Ok(Proceeded::Conflict { .. }) => {
                        let current = block(self.authority.read(&cancel)).unwrap();
                        ("conflict".to_string(), attempt(current.as_ref()))
                    }
                    other => (lease_name_ref(&other), other),
                };
                let final_name = lease_name_ref(&last);
                let epoch = match last {
                    Ok(Proceeded::Ran(Admitted { lease, head })) => {
                        let epoch = lease.epoch();
                        self.lease = Some(lease);
                        self.head = Some(head);
                        json!(epoch)
                    }
                    _ => Value::Null,
                };
                json!({"first": first_name, "final": final_name, "epoch": epoch})
            }
            "publish" => {
                let label = command["label"].as_str().unwrap();
                let observed = self.observed(command, &cancel);
                let output = output_for(&self.clone, &self.work, generation, label);
                let lease = self
                    .lease
                    .clone()
                    .expect("a publishing worker was admitted");
                let outcome = block(retain_under(
                    &self.authority,
                    &scope(&cancel),
                    &self.clock,
                    &lease,
                    &observed,
                    std::slice::from_ref(&output),
                ));
                let name = retain_outcome(outcome);
                if name == "retained" && command["head"] == "held" {
                    self.head = block(self.authority.read(&cancel)).unwrap();
                }
                json!({"outcome": name})
            }
            "claim" => {
                let label = command["label"].as_str().unwrap();
                let observed = self.observed(command, &cancel);
                let lease = self.lease.clone().expect("a claiming worker was admitted");
                let outcome = block(claim(
                    &self.authority,
                    &scope(&cancel),
                    &self.clock,
                    &observed,
                    &lease,
                    claim_request(label),
                ));
                let name = match &outcome {
                    Ok(Proceeded::Ran(head)) if command["head"] == "held" => {
                        self.head = Some(head.clone());
                        "stored".to_string()
                    }
                    _ => claim_outcome(outcome),
                };
                json!({"outcome": name})
            }
            "applying" => {
                let label = command["label"].as_str().unwrap();
                let current = block(self.authority.read(&cancel)).unwrap().unwrap();
                let mut record = current.record().clone();
                let id = claim_request(label).id;
                for entry in record.claims.iter_mut().filter(|entry| entry.id == id) {
                    entry.phase = ClaimPhase::Applying;
                }
                let outcome = block(self.authority.update(
                    &scope(&cancel),
                    Some(current.revision()),
                    &record,
                ))
                .unwrap();
                let name = match outcome {
                    CompareResult::Stored(head) => {
                        self.head = Some(head);
                        "stored"
                    }
                    CompareResult::Conflict { .. } => "conflict",
                };
                json!({"outcome": name})
            }
            "exit" => json!({"outcome": "exit"}),
            other => panic!("no worker command is named {other}"),
        }
    }

    fn observed(&self, command: &Value, cancel: &CancellationToken) -> RecordHead {
        match command["head"].as_str().unwrap() {
            "fresh" => block(self.authority.read(cancel)).unwrap().unwrap(),
            "held" => self.head.clone().expect("the worker holds a head"),
            other => panic!("no head is named {other}"),
        }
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
    work: WorkKey,
}

impl World {
    fn new() -> World {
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
            work: work_key("jira:ISP-L"),
        }
    }

    fn clone_of(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn authority(&self, name: &str) -> RecordAuthority {
        open(&self.clone_of(name), path(&self.remote), self.work.clone())
    }

    fn generation(&self) -> GenerationId {
        generation_of(&self.work)
    }

    fn remote_record(&self) -> Option<WorkRecord> {
        self.remote_chain(&self.work)
            .pop()
            .map(|(_, record)| record)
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

fn admitted(outcome: Result<Proceeded<Admitted>, LeaseError>) -> Admitted {
    match outcome {
        Ok(Proceeded::Ran(admitted)) => admitted,
        other => panic!("expected an admission, got {}", lease_name_ref(&other)),
    }
}

fn lease_outcome(outcome: Result<Proceeded<Admitted>, LeaseError>) -> String {
    lease_name_ref(&outcome)
}

fn lease_name_ref(outcome: &Result<Proceeded<Admitted>, LeaseError>) -> String {
    match outcome {
        Ok(Proceeded::Ran(_)) => "admitted".to_string(),
        Ok(Proceeded::Conflict { .. }) => "conflict".to_string(),
        Err(error) => lease_error_name(error),
    }
}

fn lease_error_name(error: &LeaseError) -> String {
    match error {
        LeaseError::Held { .. } => "held",
        LeaseError::Superseded { .. } => "superseded",
        LeaseError::Expired { .. } => "expired",
        LeaseError::EpochExhausted { .. } => "epoch_exhausted",
        LeaseError::TermOverflow { .. } => "term_overflow",
        LeaseError::ClaimTaken { .. } => "claim_taken",
        LeaseError::Update(_) => "update",
    }
    .to_string()
}

fn retain_outcome(outcome: Result<Retention, RetainError>) -> String {
    match outcome {
        Ok(Retention::Retained(_)) => "retained".to_string(),
        Ok(Retention::Conflict { .. }) => "conflict".to_string(),
        Err(RetainError::Lease(error)) => lease_error_name(&error),
        Err(RetainError::Leased { .. }) => "leased".to_string(),
        Err(RetainError::OutsideLease { .. }) => "outside_lease".to_string(),
        Err(other) => format!("retain: {other}"),
    }
}

fn claim_outcome(outcome: Result<Proceeded<RecordHead>, LeaseError>) -> String {
    match outcome {
        Ok(Proceeded::Ran(_)) => "stored".to_string(),
        Ok(Proceeded::Conflict { .. }) => "conflict".to_string(),
        Err(error) => lease_error_name(&error),
    }
}

fn lease_of(record: &WorkRecord, generation: GenerationId) -> Value {
    let lease = record
        .leases
        .iter()
        .find(|lease| lease.generation == generation)
        .unwrap();
    json!({"owner": lease.owner, "epoch": lease.epoch, "expires_at_ms": lease.expires_at_ms})
}

fn lease_epoch(record: &WorkRecord, generation: GenerationId) -> Option<u64> {
    record
        .leases
        .iter()
        .find(|lease| lease.generation == generation)
        .map(|lease| lease.epoch)
}

fn claim_request(label: &str) -> ClaimRequest {
    ClaimRequest {
        id: Digest::of_fields("test.claim", &[label.as_bytes()]),
        operation: "tracker.issue_commented".into(),
        resource: label.to_string(),
        payload: Digest::of_fields("test.payload", &[label.as_bytes()]),
        approval: None,
    }
}

fn observe(authority: &RecordAuthority) -> RecordHead {
    block(authority.read(&CancellationToken::new()))
        .unwrap()
        .unwrap()
}

fn scope(cancel: &CancellationToken) -> RecordScope<'_> {
    RecordScope {
        capability: CapabilityId("record.lease"),
        project: "fiddle",
        invocation_ref: "jira:ISP-L",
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

fn output_for(
    repository: &Path,
    work: &WorkKey,
    generation: GenerationId,
    label: &str,
) -> OutputBinding {
    let empty_tree = git_with_input(repository, &["mktree"], b"");
    let candidate = git(
        repository,
        &[
            "commit-tree",
            &empty_tree,
            "-m",
            &format!("candidate {label} {}", work.as_str()),
        ],
    );
    let raw = git_bytes(repository, &["cat-file", "commit", &candidate], None);
    let evaluation = format!("evaluation of {label}");
    let blob = git_with_input(
        repository,
        &["hash-object", "-w", "--stdin"],
        evaluation.as_bytes(),
    );
    OutputBinding {
        key: NodeKey {
            generation,
            node: NodeId::parse(&format!("implement/{label}")).unwrap(),
            definition: definition(),
            input: Digest::of_fields("test.input", &[label.as_bytes()]),
        },
        producer: producer(),
        facts: vec![],
        artifacts: vec![
            ArtifactRef {
                object: ObjectId::parse(&candidate).unwrap(),
                digest: artifact_digest(ArtifactKind::Candidate, &raw),
                kind: ArtifactKind::Candidate,
            },
            ArtifactRef {
                object: ObjectId::parse(&blob).unwrap(),
                digest: artifact_digest(ArtifactKind::Evidence, evaluation.as_bytes()),
                kind: ArtifactKind::Evidence,
            },
        ],
        evidence: vec![],
    }
}

fn definition() -> DefinitionDigest {
    DefinitionDigest::derive(&DefinitionContract {
        step_kind: "implement".into(),
        input_schema: "brief.v1".into(),
        output_schema: "candidate.v1".into(),
        required_facts: vec![],
        minimum_authority: "Automatic".into(),
        acceptance: "the candidate answers the brief".into(),
    })
    .unwrap()
}

fn producer() -> ProducerDigest {
    ProducerDigest::derive(&ProducerProfile {
        model: "model".into(),
        reasoning: "medium".into(),
        prompt: "implement".into(),
        tools: vec![],
        guides: vec![],
        context_policy: "bounded".into(),
        feedback: "none".into(),
    })
    .unwrap()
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
    String::from_utf8(git_bytes(dir, args, None))
        .unwrap()
        .trim()
        .to_string()
}

fn git_with_input(dir: &Path, args: &[&str], input: &[u8]) -> String {
    String::from_utf8(git_bytes(dir, args, Some(input)))
        .unwrap()
        .trim()
        .to_string()
}

fn git_bytes(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Vec<u8> {
    let mut child = test_git(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.unwrap_or_default()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}
