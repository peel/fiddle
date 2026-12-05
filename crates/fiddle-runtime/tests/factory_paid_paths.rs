mod fixture;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fiddle_runtime::agent::account::{
    Charge, Metering, Refused, RequestAccount, RequestEntry, STREAMING_UNACCOUNTED,
};
use fiddle_runtime::agent::spend::SpendHook;
use fiddle_runtime::agent::{
    attempt_briefed, judge_briefed, AgentBudget, AgentError, Brief, Declarations, Held, ToolHost,
    ToolReceipts,
};
use fiddle_runtime::core::TokenRates;
use fiddle_runtime::core::{
    AttemptId, BudgetLimits, CapabilityId, DeploymentRule, EffectName, GenerationId, InvocationRef,
    RequestKey, Spent, WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::budget::{
    CacheReport, EstimatedCost, PriceProfile, PriceRevision, Pricing, ProviderContract,
    ReasoningReport, Reservation, UsageShape,
};
use fiddle_runtime::factory::lease::{acquire, renew, AdmissionLease, Admitted, Clock};
use fiddle_runtime::factory::record::{Basis, Purpose, RecordHead};
use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
use fiddle_runtime::factory::reservation::{
    envelope_id, open_account, reserve, settle, EnvelopeRequest, Settled,
};
use fiddle_runtime::human::interpret::{interpret_cited, InterpretationBounds};
use fiddle_runtime::workspace::{Workspace, WorkspaceCommand};
use fiddle_runtime::{GitCli, Redaction};
use rig_core::completion::AssistantContent;
use rig_core::completion::{
    CompletionError, CompletionModel, CompletionRequest, CompletionResponse, Usage,
};
use rig_core::message::{ToolCall, ToolFunction};
use rig_core::streaming::StreamingCompletionResponse;
use rig_core::test_utils::{MockCompletionModel, MockTurn};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const READER: &str = "FIDDLE_PAID_PATHS_READER";
const NAMESPACE: &str = "fiddle/meta";
const PATIENT: Duration = Duration::from_secs(60);
const ACQUIRED_AT: u64 = 1_000;
const TERM_MS: u64 = 1_000_000_000;
const SHORT_TERM_MS: u64 = 10_000;
const DEADLINE: u64 = 5_000_000;
const IN_FLIGHT_MS: u64 = 300;
const OWNER: &str = "attempt";
const MAX_OUTPUT: u64 = 4_096;
const ROOMY_TOKENS: u64 = 10_000_000;
const PATH_MARK: &str = "PATH:";
const IMPLEMENTATION: &str = "implementation";
const EVALUATION: &str = "evaluation";
const INTERPRETATION: &str = "interpretation";
const RETRY: &str = "retry";
const WORKER: &str = "worker";
const CANCELLED: &str = "cancelled";
const OVERDUE: &str = "overdue";
const APPROVAL: &str = "yes, approve it";
const BODY_END: &str = "the-whole-body-arrived";

#[test]
fn debit_every_model_path_before_dispatch_within_its_envelope() {
    let measured = exercise(
        json!({"paid_paths":["implementation","evaluation","interpretation","retry","worker"],"shared_max_calls":3,"workspace_tool_calls":8}),
    );
    println!("{measured}");
    assert_eq!(measured["gateway_dispatches_at_most"], json!(3));
    assert_eq!(measured["all_paths_accounted"], json!(true));
    assert_eq!(measured["git_writes_per_model_turn"], json!(0));
    assert_eq!(measured["git_writes_per_workspace_tool"], json!(0));
    assert_eq!(
        measured["unknown_usage_conservatively_charged"],
        json!(true)
    );
    assert_eq!(measured["workspace_tool_calls"], json!(8), "{measured}");
    assert_eq!(
        measured["refused_paths_named_the_shared_bound"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["every_dispatch_held_a_reservation"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["token_bound_refused_before_dispatch"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["proven_unsent_request_released"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["cancelled_request_retained"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["overdue_request_retained"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["expired_refused_before_dispatch"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["cancelled_account_refuses_before_dispatch"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["settled_envelope_refuses_an_account"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["fresh_process_sees_spent_account"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["one_record_write_per_envelope_settlement"],
        json!(true),
        "{measured}"
    );
}

#[test]
#[ignore = "runs only as a reader process that debit_every_model_path_before_dispatch_within_its_envelope spawns"]
fn paid_paths_reader() {
    let order: Value = serde_json::from_str(
        &std::env::var(READER).expect("this test runs only as a spawned reader process"),
    )
    .unwrap();
    let work = work_key(order["invocation"].as_str().unwrap());
    let authority = block(open(
        Path::new(order["clone"].as_str().unwrap()),
        order["remote"].as_str().unwrap(),
        work,
    ));
    let head = block(authority.read(&CancellationToken::new()))
        .unwrap()
        .expect("the record exists on the remote");
    let envelopes: Vec<Value> = head
        .record()
        .reservations
        .iter()
        .map(|entry| {
            json!({
                "id": entry.id.to_string(),
                "allowance": entry.allowance.spent(),
                "settlement": entry.settlement,
            })
        })
        .collect();
    println!("READ {}", json!({"envelopes": envelopes}));
}

#[test]
fn an_account_opens_only_on_an_open_envelope_its_lease_admits_and_meters_each_request() {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(opening())
}

async fn opening() {
    let world = World::new();
    let work = work_key("jira:ISP-P2");
    let generation = generation_of(&work);
    let authority = open(&world.clone_of("a"), path(&world.remote), work.clone()).await;
    let clock = Arc::new(TestClock::at(ACQUIRED_AT));
    let cancel = CancellationToken::new();
    let (lease, head) =
        leased_for(&authority, clock.as_ref(), None, generation, SHORT_TERM_MS).await;
    let head = stored(
        open_account(
            &authority,
            &scope(&cancel),
            clock.as_ref(),
            Some(&head),
            generation,
            BudgetLimits {
                max_calls: 100,
                max_processed_tokens: 100 * ROOMY_TOKENS,
                max_cost_micros: Some(u64::MAX / 4),
                expires_at_unix_ms: DEADLINE,
            },
            Spent {
                calls: 2,
                processed_tokens: ROOMY_TOKENS,
                cost_micros: 1_000,
            },
            Some(&pricing("r1")),
        )
        .await,
    );
    let session = Session {
        world: &world,
        work: &work,
        authority: &authority,
        clock: clock.clone(),
        lease: &lease,
        cancel: &cancel,
        generation,
    };
    let priced_allowance = reserve_priced(4, ROOMY_TOKENS, 1_000_000_000);
    let head = stored(
        reserve(
            &authority,
            &scope(&cancel),
            clock.as_ref(),
            &lease,
            &head,
            EnvelopeRequest {
                label: "priced".to_string(),
                purpose: Purpose::Implementation,
                allowance: priced_allowance,
            },
        )
        .await,
    );
    let priced = envelope_id(generation, lease.epoch(), "priced");
    let opened = |id, metering| {
        RequestAccount::open(&head, &lease, id, metering, clock.clone(), &cancel)
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    assert_eq!(
        opened(priced, tokens_only()),
        Err("max_cost_micros needs a price profile, and none is selected".to_string()),
        "a priced envelope does not pay for a request it cannot price"
    );
    assert_eq!(
        opened(priced, Metering::Priced(pricing("r2"))),
        Err(format!(
            "the envelope {priced} prices requests at revision r1, and the selected price \
             profile is revision r2"
        ))
    );
    assert_eq!(
        opened(
            priced,
            Metering::Tokens(ProviderContract {
                caps_output: false,
                ..contract()
            })
        ),
        Err(
            "the provider contract cannot bound a request: the provider does not enforce a \
             maximum output token count"
                .to_string()
        )
    );
    let unknown = envelope_id(generation, lease.epoch(), "never reserved");
    assert_eq!(
        opened(unknown, Metering::Priced(pricing("r1"))),
        Err(format!(
            "the record holds no envelope {unknown} for the admitted generation"
        ))
    );
    assert_eq!(opened(priced, Metering::Priced(pricing("r1"))), Ok(()));

    let account = session.account_metered(&head, priced, Metering::Priced(pricing("r1")));
    let gateway = Gateway::new(&account);
    gateway.script(
        "metered",
        [Step::answer(
            MockTurn::text("metered").with_usage(usage(100, 10)),
        )],
    );
    let unbounded = MockCompletionModel::new([])
        .completion_request(format!("{PATH_MARK}ceiling"))
        .build();
    let refused = account.model(gateway.clone()).completion(unbounded).await;
    assert_eq!(
        refused.as_ref().err().and_then(Refused::of),
        Some(&Refused::NoOutputCeiling { envelope: priced }),
        "a request with no maximum output is refused before dispatch: {:?}",
        refused.as_ref().err()
    );
    let streamed = account
        .model(gateway.clone())
        .stream(
            MockCompletionModel::new([])
                .completion_request(format!("{PATH_MARK}streamed"))
                .max_tokens(64)
                .build(),
        )
        .await;
    assert_eq!(
        streamed.err().map(|error| error.to_string()),
        Some(format!("ProviderError: {STREAMING_UNACCOUNTED}")),
        "a streamed request bypasses the debit, so the accounted model refuses it"
    );
    assert!(gateway.log().is_empty());
    assert!(account.statement().requests.is_empty());
    let metered = MockCompletionModel::new([])
        .completion_request(format!("{PATH_MARK}metered"))
        .max_tokens(64)
        .build();
    let estimate = serde_json::to_vec(&metered).unwrap().len() as u64;
    account
        .model(gateway.clone())
        .completion(metered)
        .await
        .expect("the metered request is answered");
    let statement = account.statement();
    assert_eq!(
        statement.requests,
        vec![RequestEntry {
            reserved: Spent {
                calls: 1,
                processed_tokens: estimate + 64,
                cost_micros: estimate * 5 + 64 * 8,
            },
            charged: Spent {
                calls: 1,
                processed_tokens: 110,
                cost_micros: 100 * 4 + 10 * 8,
            },
            charge: Charge::Reported,
        }],
        "the reservation prices every input token at the dearest input rate and the output \
         ceiling at the output rate; the settlement prices the reported use"
    );
    gateway.script("dropped", [Step::Dropped]);
    let dropped = account
        .model(gateway.clone())
        .completion(
            MockCompletionModel::new([])
                .completion_request(format!("{PATH_MARK}dropped"))
                .max_tokens(64)
                .build(),
        )
        .await;
    let Err(dropped) = dropped else {
        panic!("a dropped connection answers nothing");
    };
    assert!(
        fiddle_runtime::agent::retry::never_arrived(&dropped).is_some(),
        "the row's own premise: the resend rule calls a connection dropped after the body unsent"
    );
    let statement = account.statement();
    assert_eq!(
        (statement.requests[1].charge, statement.requests[1].charged),
        (Charge::Retained, statement.requests[1].reserved),
        "the gateway read the whole body before it dropped the connection, so the request may \
         be billed and its allowance stays charged"
    );
    let head = session.settle_only(&head, priced, &account).await;

    let head = stored(
        reserve(
            &authority,
            &scope(&cancel),
            clock.as_ref(),
            &lease,
            &head,
            EnvelopeRequest {
                label: "empty".to_string(),
                purpose: Purpose::Implementation,
                allowance: reserve_priced(0, ROOMY_TOKENS, 1_000),
            },
        )
        .await,
    );
    let empty = envelope_id(generation, lease.epoch(), "empty");
    assert_eq!(
        RequestAccount::open(
            &head,
            &lease,
            empty,
            Metering::Priced(pricing("r1")),
            clock.clone(),
            &cancel
        )
        .map(|_| ())
        .map_err(|error| error.to_string()),
        Err("max_calls is 0, a bound no work can satisfy".to_string()),
        "an envelope that allows no call opens no account"
    );
    let empty_account_use =
        fiddle_runtime::factory::reservation::EnvelopeUse::Measured(Spent::default());
    let head = match settle(
        &authority,
        &scope(&cancel),
        clock.as_ref(),
        &lease,
        &head,
        empty,
        empty_account_use,
    )
    .await
    {
        Ok(Proceeded::Ran(Settled::Stored(head))) => *head,
        other => panic!("the empty envelope settles: {other:?}"),
    };

    let head = stored(
        reserve(
            &authority,
            &scope(&cancel),
            clock.as_ref(),
            &lease,
            &head,
            EnvelopeRequest {
                label: "shared".to_string(),
                purpose: Purpose::Implementation,
                allowance: reserve_priced(2, ROOMY_TOKENS, 1_000_000),
            },
        )
        .await,
    );
    let shared = envelope_id(generation, lease.epoch(), "shared");
    let reopen = || {
        RequestAccount::open(
            &head,
            &lease,
            shared,
            Metering::Priced(pricing("r1")),
            clock.clone(),
            &cancel,
        )
    };
    let first = reopen().expect("the first account opens");
    let clone = first.clone();
    assert_eq!(
        reopen().map(|_| ()).map_err(|error| error.to_string()),
        Err(format!(
            "the envelope {shared} already has a live account in this process; its clones \
             share the one allowance, and a second account would grant it twice"
        )),
        "a second open of a live envelope would hold a second full allowance"
    );
    drop(first);
    assert!(
        reopen().is_err(),
        "a clone keeps the account live, so the envelope still refuses a second account"
    );
    let gateway = Gateway::new(&clone);
    gateway.script(
        "shared",
        [Step::answer(
            MockTurn::text("shared").with_usage(usage(100, 10)),
        )],
    );
    clone
        .model(gateway.clone())
        .completion(
            MockCompletionModel::new([])
                .completion_request(format!("{PATH_MARK}shared"))
                .max_tokens(64)
                .build(),
        )
        .await
        .expect("the clone pays for its request");
    clock.set(lease.expires_at_ms());
    let lapsed = clone
        .model(gateway.clone())
        .completion(
            MockCompletionModel::new([])
                .completion_request(format!("{PATH_MARK}shared"))
                .max_tokens(64)
                .build(),
        )
        .await;
    assert_eq!(
        lapsed.as_ref().err().and_then(Refused::of),
        Some(&Refused::LeaseLapsed {
            envelope: shared,
            expires_at_ms: lease.expires_at_ms(),
        }),
        "a request after the admission lease expired is refused before dispatch"
    );
    clock.set(ACQUIRED_AT);
    let closed_at = clone.close();
    let closed = clone
        .model(gateway.clone())
        .completion(
            MockCompletionModel::new([])
                .completion_request(format!("{PATH_MARK}shared"))
                .max_tokens(64)
                .build(),
        )
        .await;
    assert_eq!(
        closed.as_ref().err().and_then(Refused::of),
        Some(&Refused::Closed { envelope: shared }),
        "an account closed for settlement sends no further request"
    );
    let spent = clone.statement();
    assert_eq!(
        closed_at,
        fiddle_runtime::factory::reservation::EnvelopeUse::Measured(spent.used())
    );
    assert_eq!(
        gateway.log().len(),
        1,
        "the gateway never saw the lapsed request"
    );
    drop(gateway);
    drop(clone);
    let reopened = reopen().expect("with every clone gone, the envelope opens again");
    assert!(reopened.statement().requests.is_empty());
    assert_eq!(spent.charged.calls, 1);
    drop(reopened);
    let head = match settle(
        &authority,
        &scope(&cancel),
        clock.as_ref(),
        &lease,
        &head,
        shared,
        fiddle_runtime::factory::reservation::EnvelopeUse::Measured(spent.used()),
    )
    .await
    {
        Ok(Proceeded::Ran(Settled::Stored(head))) => *head,
        other => panic!("the shared envelope settles: {other:?}"),
    };

    let head = stored(
        reserve(
            &authority,
            &scope(&cancel),
            clock.as_ref(),
            &lease,
            &head,
            EnvelopeRequest {
                label: "late".to_string(),
                purpose: Purpose::Implementation,
                allowance: reserve_priced(2, ROOMY_TOKENS, 1_000_000),
            },
        )
        .await,
    );
    let late = envelope_id(generation, lease.epoch(), "late");
    clock.set(ACQUIRED_AT + SHORT_TERM_MS);
    let lapsed = RequestAccount::open(
        &head,
        &lease,
        late,
        Metering::Priced(pricing("r1")),
        clock.clone(),
        &cancel,
    )
    .map(|_| ())
    .map_err(|error| error.to_string());
    assert!(
        lapsed
            .as_ref()
            .is_err_and(|refused| refused.contains("epoch 1") && refused.contains("expired")),
        "an expired lease opens no account: {lapsed:?}"
    );
    let (successor, head) = leased_for(
        &authority,
        clock.as_ref(),
        Some(&head),
        generation,
        SHORT_TERM_MS,
    )
    .await;
    assert_eq!(
        RequestAccount::open(
            &head,
            &successor,
            late,
            Metering::Priced(pricing("r1")),
            clock.clone(),
            &cancel
        )
        .map(|_| ())
        .map_err(|error| error.to_string()),
        Err(format!(
            "the envelope {late} was reserved at epoch 1, and the lease holds epoch 2"
        )),
        "a successor epoch opens no account on a lost envelope"
    );
    let measured = settle(
        &authority,
        &scope(&cancel),
        clock.as_ref(),
        &successor,
        &head,
        late,
        fiddle_runtime::factory::reservation::EnvelopeUse::Measured(Spent::default()),
    )
    .await;
    assert!(
        measured
            .as_ref()
            .is_err_and(|refused| refused.to_string().contains("settles it only as unknown")),
        "a successor epoch cannot know the lost use: {measured:?}"
    );
    match settle(
        &authority,
        &scope(&cancel),
        clock.as_ref(),
        &successor,
        &head,
        late,
        fiddle_runtime::factory::reservation::EnvelopeUse::Unknown,
    )
    .await
    {
        Ok(Proceeded::Ran(Settled::Stored(_))) => {}
        other => panic!("the successor settles the lost envelope as unknown: {other:?}"),
    }
    let remote = authority
        .read(&cancel)
        .await
        .unwrap()
        .expect("the record exists")
        .into_record();
    let entry = remote
        .reservations
        .iter()
        .find(|entry| entry.id == late)
        .expect("the remote holds the lost envelope");
    assert_eq!(
        entry
            .settlement
            .as_ref()
            .map(|settled| (settled.basis, settled.charged)),
        Some((Basis::Unknown, entry.allowance.spent())),
        "a successor epoch settles a lost envelope as unknown, at its full allowance"
    );
}

fn exercise(input: Value) -> Value {
    let paths: Vec<String> = serde_json::from_value(input["paid_paths"].clone()).unwrap();
    assert_eq!(
        paths,
        [IMPLEMENTATION, EVALUATION, INTERPRETATION, RETRY, WORKER],
        "the driver runs exactly these paths"
    );
    let shared_max_calls = input["shared_max_calls"].as_u64().unwrap();
    let workspace_tool_calls = input["workspace_tool_calls"].as_u64().unwrap() as usize;
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(measure(shared_max_calls, workspace_tool_calls))
}

async fn measure(shared_max_calls: u64, workspace_tool_calls: usize) -> Value {
    let world = World::new();
    let invocation = "jira:ISP-P1";
    let work = work_key(invocation);
    let generation = generation_of(&work);
    let authority = open(&world.clone_of("a"), path(&world.remote), work.clone()).await;
    let clock = Arc::new(TestClock::at(ACQUIRED_AT));
    let cancel = CancellationToken::new();
    let (lease, head) = leased(&authority, clock.as_ref(), generation).await;
    let mut head = stored(
        open_account(
            &authority,
            &scope(&cancel),
            clock.as_ref(),
            Some(&head),
            generation,
            BudgetLimits {
                max_calls: 100,
                max_processed_tokens: 100 * ROOMY_TOKENS,
                max_cost_micros: None,
                expires_at_unix_ms: DEADLINE,
            },
            Spent {
                calls: 2,
                processed_tokens: ROOMY_TOKENS,
                cost_micros: 0,
            },
            None,
        )
        .await,
    );
    let mut ledger = Ledger::default();
    let session = Session {
        world: &world,
        work: &work,
        authority: &authority,
        clock: clock.clone(),
        lease: &lease,
        cancel: &cancel,
        generation,
    };

    let (bounded, next) = session
        .envelope(&head, "bounded", shared_max_calls, ROOMY_TOKENS)
        .await;
    head = next;
    let bounded_account = session.account(&head, bounded);
    let gateway = Gateway::new(&bounded_account);
    gateway.script(
        IMPLEMENTATION,
        [
            Step::answer(searches(workspace_tool_calls).with_usage(usage(400, 40))),
            Step::answer(report().with_usage(usage(900, 60))),
        ],
    );
    gateway.script(WORKER, [Step::answer(report().with_usage(usage(300, 30)))]);
    gateway.script(
        INTERPRETATION,
        [Step::answer(approval().with_usage(usage(200, 20)))],
    );
    gateway.script(RETRY, [Step::answer(report().with_usage(usage(100, 10)))]);
    gateway.script(
        EVALUATION,
        [Step::answer(verdict().with_usage(usage(100, 10)))],
    );
    let writes_before_bounded = world.record_writes(&work);
    let (implementation_host, _implementation) = test_host();
    let implemented = repair(
        bounded_account.model(gateway.clone()),
        implementation_host.clone(),
        IMPLEMENTATION,
    )
    .await;
    let tools_run = implementation_host.receipts().calls.len();
    let worker = {
        let model = bounded_account.clone().model(gateway.clone());
        let (host, guard) = test_host();
        tokio::spawn(async move {
            let outcome = repair(model, host, WORKER).await;
            drop(guard);
            outcome
        })
        .await
        .unwrap()
    };
    let interpreted = interpret(bounded_account.model(gateway.clone())).await;
    let (retry_host, _retry) = test_host();
    let retried = repair(bounded_account.model(gateway.clone()), retry_host, RETRY).await;
    let (judge_host, _judge) = test_host();
    let judged = judge(
        bounded_account.model(gateway.clone()),
        judge_host,
        EVALUATION,
    )
    .await;
    let writes_during_bounded = world.record_writes(&work) - writes_before_bounded;
    let bounded_log = gateway.log();
    let bounded_statement = bounded_account.statement();
    let bounded_served = served(&bounded_log);
    let refused_paths_named_the_shared_bound = implemented.is_ok()
        && worker.is_ok()
        && names_calls(&interpreted.as_ref().err().cloned())
        && bounded_reason(&retried)
        && bounded_reason(&judged)
        && dispatched_paths(&bounded_log) == [IMPLEMENTATION, WORKER].map(String::from).to_vec();
    head = session
        .settle(&head, bounded, &bounded_account, &mut ledger)
        .await;
    let settled_envelope_refuses_an_account = matches!(
        RequestAccount::open(
            &head,
            &lease,
            bounded,
            tokens_only(),
            clock.clone(),
            &cancel
        ),
        Err(error) if error.to_string().contains("settled")
    );

    let (shared, next) = session.envelope(&head, "shared", 12, ROOMY_TOKENS).await;
    head = next;
    let shared_account = session.account(&head, shared);
    let gateway = Gateway::new(&shared_account);
    gateway.script(
        IMPLEMENTATION,
        [
            Step::answer(searches(workspace_tool_calls).with_usage(usage(400, 40))),
            Step::answer(report().with_usage(usage(900, 60))),
        ],
    );
    gateway.script(
        WORKER,
        [Step::answer(report().with_usage(Usage {
            input_tokens: 300,
            output_tokens: 30,
            total_tokens: 7,
            ..Usage::new()
        }))],
    );
    gateway.script(
        INTERPRETATION,
        [Step::answer(approval().with_usage(usage(200, 20)))],
    );
    gateway.script(
        RETRY,
        [
            Step::Unsent,
            Step::answer(report().with_usage(usage(100, 10))),
        ],
    );
    gateway.script(EVALUATION, [Step::answer(verdict())]);
    let writes_before_shared = world.record_writes(&work);
    let (implementation_host, _implementation) = test_host();
    let shared_implemented = repair(
        shared_account.model(gateway.clone()),
        implementation_host.clone(),
        IMPLEMENTATION,
    )
    .await;
    let shared_tools_run = implementation_host.receipts().calls.len();
    let shared_worker = {
        let model = shared_account.clone().model(gateway.clone());
        let (host, guard) = test_host();
        tokio::spawn(async move {
            let outcome = repair(model, host, WORKER).await;
            drop(guard);
            outcome
        })
        .await
        .unwrap()
    };
    let shared_interpreted = interpret(shared_account.model(gateway.clone())).await;
    let (retry_host, _retry) = test_host();
    let shared_retried = repair(shared_account.model(gateway.clone()), retry_host, RETRY).await;
    let (judge_host, _judge) = test_host();
    let shared_judged = judge(
        shared_account.model(gateway.clone()),
        judge_host,
        EVALUATION,
    )
    .await;
    let writes_during_shared = world.record_writes(&work) - writes_before_shared;
    let shared_log = gateway.log();
    let shared_statement = shared_account.statement();
    let shared_served = served(&shared_log);
    let all_shared_paths_answered = shared_implemented.is_ok()
        && shared_worker.is_ok()
        && shared_interpreted.is_ok()
        && shared_retried.is_ok()
        && shared_judged.is_ok();
    let unreported: Vec<_> = shared_statement
        .requests
        .iter()
        .filter(|request| request.charge == Charge::Unreported)
        .collect();
    let unknown_usage_conservatively_charged = unreported.len() == 2
        && unreported
            .iter()
            .all(|request| request.charged == request.reserved)
        && shared_log
            .iter()
            .filter(|dispatch| dispatch.served && !dispatch.usage_readable)
            .count()
            == 2;
    let released: Vec<_> = shared_statement
        .requests
        .iter()
        .filter(|request| request.charge == Charge::Released)
        .collect();
    let proven_unsent_request_released = released.len() == 1
        && released[0].charged == Spent::default()
        && shared_log
            .iter()
            .filter(|dispatch| !dispatch.served)
            .count()
            == 1;
    head = session
        .settle(&head, shared, &shared_account, &mut ledger)
        .await;

    let (tight, next) = session.envelope(&head, "tight", 5, 2_000).await;
    head = next;
    let tight_account = session.account(&head, tight);
    let gateway = Gateway::new(&tight_account);
    let (tight_host, _tight) = test_host();
    let tight_implemented = repair(
        tight_account.model(gateway.clone()),
        tight_host,
        IMPLEMENTATION,
    )
    .await;
    let tight_interpreted = interpret(tight_account.model(gateway.clone())).await;
    let token_bound_refused_before_dispatch = gateway.log().is_empty()
        && matches!(&tight_implemented, Err(AgentError::Bounded { reason }) if reason.contains("max_processed_tokens"))
        && tight_interpreted
            .as_ref()
            .err()
            .is_some_and(|refused| refused.contains("max_processed_tokens"))
        && tight_account.statement().requests.is_empty();
    head = session
        .settle(&head, tight, &tight_account, &mut ledger)
        .await;

    let (flight, next) = session.envelope(&head, "flight", 6, ROOMY_TOKENS).await;
    head = next;
    let flight_account = session.account(&head, flight);
    let gateway = Gateway::new(&flight_account);
    gateway.script(OVERDUE, [Step::Hang]);
    gateway.script(CANCELLED, [Step::Hang]);
    gateway.script(INTERPRETATION, [Step::Hang]);
    let writes_before_flight = world.record_writes(&work);
    clock.set(DEADLINE - IN_FLIGHT_MS);
    let (overdue_host, _overdue) = test_host();
    let overdue = repair(flight_account.model(gateway.clone()), overdue_host, OVERDUE).await;
    let after_overdue = flight_account.statement();
    let overdue_request_retained = matches!(&overdue, Err(AgentError::Bounded { reason }) if reason.contains("in flight"))
        && after_overdue.requests.len() == 1
        && after_overdue.requests[0].charge == Charge::Retained
        && after_overdue.requests[0].charged == after_overdue.requests[0].reserved
        && dispatched_paths(&gateway.log()) == [OVERDUE.to_string()];
    clock.set(DEADLINE);
    let (expired_host, _expired) = test_host();
    let expired = repair(flight_account.model(gateway.clone()), expired_host, OVERDUE).await;
    let expired_refused_before_dispatch = matches!(&expired, Err(AgentError::Bounded { reason }) if reason.contains("deadline"))
        && gateway.log().len() == 1
        && flight_account.statement().requests.len() == 1;
    clock.set(DEADLINE - 10 * IN_FLIGHT_MS);
    let (cancelled_host, _cancelled) = test_host();
    let cancelled_model = flight_account.model(gateway.clone());
    let in_flight = tokio::spawn(async move {
        let outcome = repair(cancelled_model, cancelled_host, CANCELLED).await;
        drop(_cancelled);
        outcome
    });
    gateway.arrived(CANCELLED).await;
    let interpreting_model = flight_account.model(gateway.clone());
    let interpreting = tokio::spawn(async move { interpret(interpreting_model).await });
    gateway.arrived(INTERPRETATION).await;
    flight_account.cancel();
    let cancelled = in_flight.await.unwrap();
    let interpretation_cancelled = interpreting.await.unwrap();
    let after_cancel = flight_account.statement();
    let cancelled_request_retained = matches!(cancelled, Err(AgentError::Cancelled))
        && cancelled_interpretation(&interpretation_cancelled, "in flight")
        && after_cancel.requests.len() == 3
        && after_cancel.requests[1..].iter().all(|request| {
            request.charge == Charge::Retained && request.charged == request.reserved
        })
        && dispatched_paths(&gateway.log())
            == [
                OVERDUE.to_string(),
                CANCELLED.to_string(),
                INTERPRETATION.to_string(),
            ];
    let refused_after_cancel = interpret(flight_account.model(gateway.clone())).await;
    let cancelled_account_refuses_before_dispatch =
        cancelled_interpretation(&refused_after_cancel, "was not sent")
            && gateway.log().len() == 3
            && flight_account.statement().requests.len() == 3;
    let writes_during_flight = world.record_writes(&work) - writes_before_flight;
    let flight_served = served(&gateway.log());
    let flight_statement = flight_account.statement();
    clock.set(ACQUIRED_AT);
    session
        .settle(&head, flight, &flight_account, &mut ledger)
        .await;

    let every_dispatch_held_a_reservation = bounded_log
        .iter()
        .chain(shared_log.iter())
        .chain(gateway.log().iter())
        .filter(|dispatch| dispatch.served)
        .all(|dispatch| dispatch.held_calls >= 1);
    let all_paths_accounted = every_dispatch_held_a_reservation
        && refused_paths_named_the_shared_bound
        && all_shared_paths_answered
        && dispatched_paths(&shared_log)
            == [IMPLEMENTATION, WORKER, INTERPRETATION, RETRY, EVALUATION]
                .map(String::from)
                .to_vec()
        && bounded_statement.charged.calls == bounded_served
        && shared_statement.charged.calls == shared_served
        && flight_statement.charged.calls == flight_served;

    let model_turns = bounded_served + shared_served + flight_served;
    let writes_during_runs = writes_during_bounded + writes_during_shared + writes_during_flight;
    let tools = (tools_run + shared_tools_run) as u64;

    let read = world.read_in_fresh_process(invocation);
    let fresh_process_sees_spent_account = ledger.settled.iter().all(|(id, charged)| {
        read["envelopes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|envelope| envelope["id"] == json!(id))
            .is_some_and(|envelope| {
                envelope["settlement"]["basis"] == json!(Basis::Measured)
                    && envelope["settlement"]["charged"] == json!(charged)
            })
    }) && ledger.settled.len() == 4
        && ledger.settled[&bounded.to_string()].calls == shared_max_calls;

    json!({
        "gateway_dispatches_at_most": bounded_served,
        "all_paths_accounted": all_paths_accounted,
        "git_writes_per_model_turn": per(writes_during_runs, model_turns),
        "git_writes_per_workspace_tool": per(writes_during_runs, tools),
        "unknown_usage_conservatively_charged": unknown_usage_conservatively_charged,
        "workspace_tool_calls": tools_run,
        "refused_paths_named_the_shared_bound": refused_paths_named_the_shared_bound,
        "every_dispatch_held_a_reservation": every_dispatch_held_a_reservation,
        "token_bound_refused_before_dispatch": token_bound_refused_before_dispatch,
        "proven_unsent_request_released": proven_unsent_request_released,
        "cancelled_request_retained": cancelled_request_retained,
        "overdue_request_retained": overdue_request_retained,
        "expired_refused_before_dispatch": expired_refused_before_dispatch,
        "cancelled_account_refuses_before_dispatch": cancelled_account_refuses_before_dispatch,
        "settled_envelope_refuses_an_account": settled_envelope_refuses_an_account,
        "fresh_process_sees_spent_account": fresh_process_sees_spent_account,
        "one_record_write_per_envelope_settlement": ledger.writes.iter().all(|writes| *writes == 1),
        "model_turns": model_turns,
        "writes_during_runs": writes_during_runs,
        "bounded_log": format!("{bounded_log:?}"),
        "shared_log": format!("{shared_log:?}"),
        "statements": [
            format!("{bounded_statement:?}"),
            format!("{shared_statement:?}"),
            format!("{flight_statement:?}"),
        ],
        "read": read,
        "outcomes": {
            "implemented": format!("{implemented:?}"),
            "worker": format!("{worker:?}"),
            "interpreted": format!("{:?}", interpreted.as_ref().err()),
            "retried": format!("{retried:?}"),
            "judged": format!("{judged:?}"),
            "tight_implemented": format!("{tight_implemented:?}"),
            "overdue": format!("{overdue:?}"),
            "expired": format!("{expired:?}"),
            "cancelled": format!("{cancelled:?}"),
            "shared": [
                format!("{shared_implemented:?}"),
                format!("{shared_worker:?}"),
                format!("{:?}", shared_interpreted.as_ref().err()),
                format!("{shared_retried:?}"),
                format!("{shared_judged:?}"),
            ],
        },
    })
}

fn per(writes: u64, events: u64) -> Value {
    match (writes, events) {
        (0, _) => json!(0),
        (_, 0) => json!("no event ran"),
        (writes, events) => json!(writes as f64 / events as f64),
    }
}

fn served(log: &[Dispatch]) -> u64 {
    log.iter().filter(|dispatch| dispatch.served).count() as u64
}

fn dispatched_paths(log: &[Dispatch]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for dispatch in log.iter().filter(|dispatch| dispatch.served) {
        if paths.last() != Some(&dispatch.path) {
            paths.push(dispatch.path.clone());
        }
    }
    paths
}

fn cancelled_interpretation(
    outcome: &Result<fiddle_runtime::human::interpret::Cited, String>,
    when: &str,
) -> bool {
    outcome.as_ref().err().is_some_and(|refused| {
        refused.starts_with("the interpretation was cancelled, so the reply was not interpreted")
            && refused.contains(when)
    })
}

fn names_calls(reason: &Option<String>) -> bool {
    reason
        .as_deref()
        .is_some_and(|reason| reason.contains("max_calls"))
}

fn bounded_reason<T: std::fmt::Debug>(outcome: &Result<T, AgentError>) -> bool {
    matches!(outcome, Err(AgentError::Bounded { reason }) if reason.contains("max_calls"))
}

#[derive(Default)]
struct Ledger {
    settled: BTreeMap<String, Spent>,
    writes: Vec<u64>,
}

struct Session<'a> {
    world: &'a World,
    work: &'a WorkKey,
    authority: &'a RecordAuthority,
    clock: Arc<TestClock>,
    lease: &'a AdmissionLease,
    cancel: &'a CancellationToken,
    generation: GenerationId,
}

impl Session<'_> {
    async fn envelope(
        &self,
        head: &RecordHead,
        label: &str,
        calls: u64,
        tokens: u64,
    ) -> (fiddle_runtime::core::Digest, RecordHead) {
        let head = stored(
            reserve(
                self.authority,
                &scope(self.cancel),
                self.clock.as_ref(),
                self.lease,
                head,
                EnvelopeRequest {
                    label: label.to_string(),
                    purpose: Purpose::Implementation,
                    allowance: Reservation {
                        calls,
                        processed_tokens: tokens,
                        cost: None,
                    },
                },
            )
            .await,
        );
        (
            envelope_id(self.generation, self.lease.epoch(), label),
            head,
        )
    }

    fn account(&self, head: &RecordHead, id: fiddle_runtime::core::Digest) -> RequestAccount {
        self.account_metered(head, id, tokens_only())
    }

    fn account_metered(
        &self,
        head: &RecordHead,
        id: fiddle_runtime::core::Digest,
        metering: Metering,
    ) -> RequestAccount {
        RequestAccount::open(
            head,
            self.lease,
            id,
            metering,
            self.clock.clone(),
            self.cancel,
        )
        .unwrap()
    }

    async fn settle_only(
        &self,
        head: &RecordHead,
        id: fiddle_runtime::core::Digest,
        account: &RequestAccount,
    ) -> RecordHead {
        self.settle(head, id, account, &mut Ledger::default()).await
    }

    async fn settle(
        &self,
        head: &RecordHead,
        id: fiddle_runtime::core::Digest,
        account: &RequestAccount,
        ledger: &mut Ledger,
    ) -> RecordHead {
        let before = self.world.record_writes(self.work);
        let used = account.used();
        let settled = settle(
            self.authority,
            &scope(self.cancel),
            self.clock.as_ref(),
            self.lease,
            head,
            id,
            used,
        )
        .await;
        let head = match settled {
            Ok(Proceeded::Ran(Settled::Stored(head))) => *head,
            other => panic!("the owner settles its envelope: {other:?}"),
        };
        ledger
            .writes
            .push(self.world.record_writes(self.work) - before);
        ledger
            .settled
            .insert(id.to_string(), account.statement().used());
        head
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

fn tokens_only() -> Metering {
    Metering::Tokens(contract())
}

fn rates() -> TokenRates {
    TokenRates {
        fresh_input: 4_000_000,
        cache_read: 1_000_000,
        cache_write: 5_000_000,
        output: 8_000_000,
    }
}

fn pricing(revision: &str) -> Pricing {
    Pricing::conservative(
        PriceProfile::new(revision, "USD", rates()).unwrap(),
        contract(),
    )
    .unwrap()
}

fn reserve_priced(calls: u64, tokens: u64, micros: u64) -> Reservation {
    Reservation {
        calls,
        processed_tokens: tokens,
        cost: Some(EstimatedCost {
            micros,
            revision: PriceRevision::new("r1").unwrap(),
            rates: rates(),
        }),
    }
}

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: input + output,
        ..Usage::new()
    }
}

fn searches(count: usize) -> MockTurn {
    MockTurn::from_contents((0..count).map(|call| {
        AssistantContent::ToolCall(ToolCall::new(
            format!("search_{call}"),
            ToolFunction::new("search_files".to_string(), json!({"text": "fn"})),
        ))
    }))
    .unwrap()
}

fn report() -> MockTurn {
    MockTurn::text(
        json!({"changed_files": [], "summary": "read the project", "claimed_complete": true})
            .to_string(),
    )
}

fn verdict() -> MockTurn {
    MockTurn::text(json!({"verdict": "accepted"}).to_string())
}

fn approval() -> MockTurn {
    MockTurn::text(
        json!({"decision": "approve", "redirect": null, "evidence": APPROVAL}).to_string(),
    )
}

fn agent_budget() -> AgentBudget {
    AgentBudget {
        max_turns: 8,
        max_tokens: MAX_OUTPUT,
        max_tokens_total: None,
        deadline: Duration::from_secs(60),
        max_changed_files: 16,
        tool_timeout: Duration::from_secs(60),
    }
}

fn marked(path: &str) -> &'static str {
    Box::leak(format!("{PATH_MARK}{path} Read the project and report.").into_boxed_str())
}

async fn repair<M>(
    model: M,
    host: ToolHost,
    path: &str,
) -> Result<fiddle_runtime::agent::RepairReport, AgentError>
where
    M: CompletionModel + 'static,
{
    attempt_briefed(
        model,
        &redaction(),
        host,
        agent_budget(),
        Brief {
            preamble: "You read a project and report what you found.",
            task: marked(path),
        },
        Held {
            shown: &[],
            declarations: Declarations::Unchecked,
            described: false,
        },
        None,
    )
    .await
}

async fn judge<M>(
    model: M,
    host: ToolHost,
    path: &str,
) -> Result<fiddle_runtime::agent::Verdict, AgentError>
where
    M: CompletionModel + 'static,
{
    judge_briefed(
        model,
        &redaction(),
        host,
        agent_budget(),
        Brief {
            preamble: "You judge a change. Answer with a verdict.",
            task: marked(path),
        },
        None,
    )
    .await
}

async fn interpret<M>(model: M) -> Result<fiddle_runtime::human::interpret::Cited, String>
where
    M: CompletionModel + 'static,
{
    interpret_cited(
        model,
        &format!("{PATH_MARK}{INTERPRETATION} May fiddle merge the change?"),
        APPROVAL,
        &InterpretationBounds {
            max_reply_bytes: 4_096,
            max_tokens: MAX_OUTPUT,
            deadline: Duration::from_secs(60),
        },
        &SpendHook::bounded_by(None),
    )
    .await
    .map_err(|refused| refused.to_string())
}

fn redaction() -> Redaction {
    Redaction::of("sk-paid-paths-must-not-appear-5e1c")
}

fn test_host() -> (ToolHost, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let repo = fixture::trivial_repo(dir.path());
    let cancel = CancellationToken::new();
    let workspace = Workspace::create(
        &repo,
        &dir.path().join("ws"),
        &AttemptId("01JQZX0000000000000000000".to_string()),
        cancel.clone(),
    )
    .expect("a workspace");
    let host = ToolHost {
        workspace: Arc::new(workspace),
        cancel,
        check: WorkspaceCommand {
            program: "git".to_string(),
            args: vec!["rev-parse".to_string(), "--is-inside-work-tree".to_string()],
            timeout: Duration::from_secs(30),
        },
        commands: Arc::new(Vec::new()),
        command_timeout: Duration::from_secs(30),
        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
    };
    (host, dir)
}

impl Step {
    fn answer(turn: MockTurn) -> Step {
        Step::Answer(Box::new(turn))
    }
}

enum Step {
    Answer(Box<MockTurn>),
    Unsent,
    Dropped,
    Hang,
}

#[derive(Clone, Debug)]
struct Dispatch {
    path: String,
    served: bool,
    held_calls: u64,
    usage_readable: bool,
}

struct GatewayState {
    scripts: Mutex<HashMap<String, VecDeque<Step>>>,
    log: Mutex<Vec<Dispatch>>,
    watched: RequestAccount,
    arrivals: Mutex<Vec<String>>,
    arrived: tokio::sync::Notify,
}

#[derive(Clone)]
struct Gateway {
    state: Arc<GatewayState>,
}

impl Gateway {
    fn new(watched: &RequestAccount) -> Gateway {
        Gateway {
            state: Arc::new(GatewayState {
                scripts: Mutex::new(HashMap::new()),
                log: Mutex::new(Vec::new()),
                watched: watched.clone(),
                arrivals: Mutex::new(Vec::new()),
                arrived: tokio::sync::Notify::new(),
            }),
        }
    }

    fn script<const N: usize>(&self, path: &str, steps: [Step; N]) {
        self.state
            .scripts
            .lock()
            .unwrap()
            .insert(path.to_string(), steps.into_iter().collect());
    }

    fn log(&self) -> Vec<Dispatch> {
        self.state.log.lock().unwrap().clone()
    }

    async fn arrived(&self, path: &str) {
        loop {
            let notified = self.state.arrived.notified();
            if self
                .state
                .arrivals
                .lock()
                .unwrap()
                .iter()
                .any(|arrival| arrival == path)
            {
                return;
            }
            notified.await;
        }
    }

    fn record(&self, path: &str, served: bool, usage_readable: bool) {
        let held_calls = self.state.watched.statement().held.calls;
        self.state.log.lock().unwrap().push(Dispatch {
            path: path.to_string(),
            served,
            held_calls,
            usage_readable,
        });
    }
}

fn path_of(request: &CompletionRequest) -> String {
    let sent = serde_json::to_string(request).unwrap();
    let start = sent
        .find(PATH_MARK)
        .expect("every scripted request names its path")
        + PATH_MARK.len();
    sent[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect()
}

async fn a_refused_connection() -> CompletionError {
    let refused = reqwest::Client::new()
        .get("http://127.0.0.1:9/v1/messages")
        .send()
        .await
        .expect_err("nothing listens on the discard port");
    assert!(refused.is_connect(), "the fixture's own premise: {refused}");
    CompletionError::HttpError(rig_core::http_client::Error::Instance(Box::new(refused)))
}

async fn a_connection_dropped_after_the_body() -> CompletionError {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let reader = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut received = Vec::new();
        let mut buffer = [0u8; 4096];
        while !String::from_utf8_lossy(&received).contains(BODY_END) {
            let read = socket.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            received.extend_from_slice(&buffer[..read]);
        }
        received
    });
    let dropped = reqwest::Client::new()
        .post(format!("http://{address}/v1/messages"))
        .body(format!("{{\"prompt\":\"{BODY_END}\"}}"))
        .send()
        .await
        .expect_err("the gateway closes the connection without an answer");
    let received = reader.join().unwrap();
    assert!(
        String::from_utf8_lossy(&received).contains(BODY_END),
        "the fixture's own premise: the gateway read the whole body"
    );
    assert!(
        !dropped.is_connect() && dropped.is_request() && !dropped.is_timeout(),
        "the fixture's own premise: {dropped:?}"
    );
    CompletionError::HttpError(rig_core::http_client::Error::Instance(Box::new(dropped)))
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
        let path = path_of(&request);
        let step = self
            .state
            .scripts
            .lock()
            .unwrap()
            .get_mut(&path)
            .and_then(VecDeque::pop_front);
        match step {
            Some(Step::Answer(turn)) => {
                let answered = MockCompletionModel::new([*turn]).completion(request).await;
                let readable = answered.as_ref().is_ok_and(|response| {
                    response.usage != Usage::new()
                        && response.usage.total_tokens
                            == response.usage.input_tokens + response.usage.output_tokens
                });
                self.record(&path, true, readable);
                answered
            }
            Some(Step::Unsent) => {
                self.record(&path, false, false);
                Err(a_refused_connection().await)
            }
            Some(Step::Dropped) => {
                self.record(&path, true, false);
                Err(a_connection_dropped_after_the_body().await)
            }
            Some(Step::Hang) => {
                self.record(&path, true, false);
                self.state.arrivals.lock().unwrap().push(path.clone());
                self.state.arrived.notify_waiters();
                std::future::pending().await
            }
            None => {
                self.record(&path, true, false);
                Err(CompletionError::ProviderError(format!(
                    "the script for `{path}` holds no further step"
                )))
            }
        }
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
        for name in ["a", "b"] {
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

    fn record_writes(&self, work: &WorkKey) -> u64 {
        let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work.as_str());
        let counted = test_git(&self.remote)
            .args(["rev-list", "--count", &record_ref])
            .output()
            .unwrap();
        let commits: u64 = match counted.status.success() {
            true => String::from_utf8(counted.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
            false => 0,
        };
        let refs = git(&self.remote, &["for-each-ref", "--format=%(refname)"])
            .lines()
            .count() as u64;
        commits + refs
    }

    fn read_in_fresh_process(&self, invocation: &str) -> Value {
        let order = json!({
            "clone": path(&self.clone_of("b")),
            "remote": path(&self.remote),
            "invocation": invocation,
        });
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "paid_paths_reader", "--nocapture"])
            .env(READER, order.to_string())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "the reader process failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let line = stdout
            .lines()
            .find_map(|line| line.strip_prefix("READ "))
            .unwrap_or_else(|| panic!("the reader printed no record: {stdout}"));
        serde_json::from_str(line).unwrap()
    }
}

fn scope(cancel: &CancellationToken) -> RecordScope<'_> {
    RecordScope {
        capability: CapabilityId("record.reservation"),
        project: "fiddle",
        invocation_ref: "jira:ISP-P1",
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

async fn open(repository: &Path, remote: &str, work: WorkKey) -> RecordAuthority {
    let git = GitCli::new(
        PathBuf::from("git"),
        String::new(),
        "FIDDLE_GITHUB_TOKEN",
        PATIENT,
    );
    RecordAuthority::open(
        repository,
        remote,
        NAMESPACE,
        work,
        git,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
}

async fn leased(
    authority: &RecordAuthority,
    clock: &TestClock,
    generation: GenerationId,
) -> (AdmissionLease, RecordHead) {
    leased_for(authority, clock, None, generation, TERM_MS).await
}

async fn leased_for(
    authority: &RecordAuthority,
    clock: &TestClock,
    observed: Option<&RecordHead>,
    generation: GenerationId,
    term_ms: u64,
) -> (AdmissionLease, RecordHead) {
    match acquire(
        authority,
        &scope(&CancellationToken::new()),
        clock,
        observed,
        generation,
        OWNER,
        term_ms,
    )
    .await
    {
        Ok(Proceeded::Ran(Admitted { lease, head })) => (lease, head),
        other => panic!("the attempt acquires the lease: {other:?}"),
    }
}

fn stored<E: std::fmt::Debug>(outcome: Result<Proceeded<RecordHead>, E>) -> RecordHead {
    match outcome {
        Ok(Proceeded::Ran(head)) => head,
        other => panic!("expected a stored record, got {other:?}"),
    }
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

#[test]
fn a_renewed_lease_extends_its_account_and_the_deadline_of_a_request_in_flight() {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(renewing())
}

async fn renewing() {
    const FIRST_TERM_MS: u64 = 3_000;
    const RENEWED_TERM_MS: u64 = 5_000;
    let world = World::new();
    let work = work_key("jira:ISP-P9");
    let generation = generation_of(&work);
    let authority = open(&world.clone_of("a"), path(&world.remote), work.clone()).await;
    let clock = Arc::new(TestClock::at(ACQUIRED_AT));
    let cancel = CancellationToken::new();
    let (lease, head) =
        leased_for(&authority, clock.as_ref(), None, generation, FIRST_TERM_MS).await;
    let head = stored(
        open_account(
            &authority,
            &scope(&cancel),
            clock.as_ref(),
            Some(&head),
            generation,
            BudgetLimits {
                max_calls: 100,
                max_processed_tokens: 100 * ROOMY_TOKENS,
                max_cost_micros: None,
                expires_at_unix_ms: DEADLINE,
            },
            Spent::default(),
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
                label: "renewed".to_string(),
                purpose: Purpose::Implementation,
                allowance: Reservation {
                    calls: 4,
                    processed_tokens: ROOMY_TOKENS,
                    cost: None,
                },
            },
        )
        .await,
    );
    let envelope = envelope_id(generation, lease.epoch(), "renewed");
    let account = RequestAccount::open(
        &head,
        &lease,
        envelope,
        tokens_only(),
        clock.clone(),
        &cancel,
    )
    .expect("the account opens under the first term");
    let gateway = Gateway::new(&account);
    gateway.script("slow", [Step::Hang]);
    let asked = |path: &str| {
        MockCompletionModel::new([])
            .completion_request(format!("{PATH_MARK}{path}"))
            .max_tokens(64)
            .build()
    };
    let started = std::time::Instant::now();
    let in_flight = {
        let model = account.model(gateway.clone());
        let request = asked("slow");
        tokio::spawn(async move { model.completion(request).await })
    };
    gateway.arrived("slow").await;
    let renewed = match renew(
        &authority,
        &scope(&cancel),
        clock.as_ref(),
        &head,
        &lease,
        RENEWED_TERM_MS,
    )
    .await
    {
        Ok(Proceeded::Ran(Admitted { lease, .. })) => lease,
        other => panic!("the current owner renews its lease: {other:?}"),
    };
    assert!(
        account.renewed(&renewed),
        "the account takes its own renewed lease"
    );
    assert_eq!(account.lease_expires_at_ms(), ACQUIRED_AT + RENEWED_TERM_MS);
    let overdue = in_flight.await.unwrap();
    let waited = started.elapsed();
    assert_eq!(
        overdue.as_ref().err().and_then(Refused::of),
        Some(&Refused::Overdue {
            envelope,
            expires_at_unix_ms: ACQUIRED_AT + RENEWED_TERM_MS,
        })
    );
    assert!(
        waited >= Duration::from_millis(RENEWED_TERM_MS),
        "the request in flight keeps the renewed deadline, not the first one: {waited:?}"
    );

    let other_work = work_key("jira:ISP-P10");
    let other_authority = open(
        &world.clone_of("b"),
        path(&world.remote),
        other_work.clone(),
    )
    .await;
    let (foreign, _) = leased_for(
        &other_authority,
        clock.as_ref(),
        None,
        generation_of(&other_work),
        10 * RENEWED_TERM_MS,
    )
    .await;
    assert!(
        !account.renewed(&foreign),
        "a lease of another generation does not extend this account"
    );
    assert_eq!(account.lease_expires_at_ms(), ACQUIRED_AT + RENEWED_TERM_MS);

    gateway.script(
        "after",
        [Step::answer(
            MockTurn::text("after").with_usage(usage(100, 10)),
        )],
    );
    clock.set(ACQUIRED_AT + FIRST_TERM_MS);
    account
        .model(gateway.clone())
        .completion(asked("after"))
        .await
        .expect("a request after the first term is paid under the renewed lease");
    clock.set(ACQUIRED_AT + RENEWED_TERM_MS);
    let lapsed = account
        .model(gateway.clone())
        .completion(asked("after"))
        .await;
    assert_eq!(
        lapsed.as_ref().err().and_then(Refused::of),
        Some(&Refused::LeaseLapsed {
            envelope,
            expires_at_ms: ACQUIRED_AT + RENEWED_TERM_MS,
        }),
        "the renewed lease still lapses at its own expiry"
    );
}

async fn logging_account(reference: &str, label: &str) -> (World, RequestAccount) {
    let world = World::new();
    let work = work_key(reference);
    let generation = generation_of(&work);
    let authority = open(&world.clone_of("a"), path(&world.remote), work.clone()).await;
    let clock = Arc::new(TestClock::at(ACQUIRED_AT));
    let cancel = CancellationToken::new();
    let (lease, head) =
        leased_for(&authority, clock.as_ref(), None, generation, SHORT_TERM_MS).await;
    let head = stored(
        open_account(
            &authority,
            &scope(&cancel),
            clock.as_ref(),
            Some(&head),
            generation,
            BudgetLimits {
                max_calls: 100,
                max_processed_tokens: 100 * ROOMY_TOKENS,
                max_cost_micros: None,
                expires_at_unix_ms: DEADLINE,
            },
            Spent {
                calls: 2,
                processed_tokens: ROOMY_TOKENS,
                cost_micros: 0,
            },
            None,
        )
        .await,
    );
    let session = Session {
        world: &world,
        work: &work,
        authority: &authority,
        clock: clock.clone(),
        lease: &lease,
        cancel: &cancel,
        generation,
    };
    let (id, head) = session.envelope(&head, label, 4, ROOMY_TOKENS).await;
    let account = session.account(&head, id);
    (world, account)
}

fn logged_request(path: &str) -> CompletionRequest {
    MockCompletionModel::new([])
        .completion_request(format!("{PATH_MARK}{path}"))
        .max_tokens(MAX_OUTPUT)
        .build()
}

#[test]
fn an_account_logs_one_model_call_for_each_answered_request() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let (_world, account) = logging_account("jira:ISP-P30", "logged").await;
        let calls = fiddle_runtime::ledger::Calls::new("toil", "a-model").unwrap();
        assert!(
            account.recording_calls(&calls),
            "a fresh account takes one call log"
        );
        let gateway = Gateway::new(&account);
        gateway.script(
            "logged",
            [Step::answer(
                MockTurn::text("one").with_usage(usage(100, 10)),
            )],
        );
        account
            .model(gateway.clone())
            .completion(logged_request("logged"))
            .await
            .unwrap();
        let logged = calls.taken();
        println!(
            "{} calls logged of {} requests answered",
            logged.len(),
            served(&gateway.log())
        );
        assert_eq!(logged.len() as u64, served(&gateway.log()));
        assert_eq!(logged[0].agent, "toil");
        assert_eq!(logged[0].model, "a-model");
        assert_eq!(
            logged[0]
                .tokens
                .as_ref()
                .map(|tokens| (tokens.input, tokens.output)),
            Some((100, 10))
        );
    });
}

#[test]
fn an_account_logs_no_model_call_for_a_refused_or_failed_request() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let (_world, account) = logging_account("jira:ISP-P31", "unlogged").await;
        let calls = fiddle_runtime::ledger::Calls::new("toil", "a-model").unwrap();
        assert!(account.recording_calls(&calls));
        assert!(
            !account
                .recording_calls(&fiddle_runtime::ledger::Calls::new("other", "b-model").unwrap()),
            "an account keeps the first call log it was given"
        );
        let gateway = Gateway::new(&account);
        gateway.script(
            "unlogged",
            [
                Step::Dropped,
                Step::Unsent,
                Step::answer(MockTurn::text("one").with_usage(usage(7, 3))),
            ],
        );
        let model = account.model(gateway.clone());
        let uncapped = MockCompletionModel::new([])
            .completion_request(format!("{PATH_MARK}unlogged"))
            .build();
        assert!(model.completion(uncapped).await.is_err());
        assert!(model.completion(logged_request("unlogged")).await.is_err());
        assert!(model.completion(logged_request("unlogged")).await.is_err());
        let before = calls.taken();
        println!(
            "{} calls logged after {} dispatches, {} served",
            before.len(),
            gateway.log().len(),
            served(&gateway.log())
        );
        assert_eq!(gateway.log().len(), 2, "{:?}", gateway.log());
        assert!(before.is_empty(), "{before:?}");
        model.completion(logged_request("unlogged")).await.unwrap();
        let after = calls.taken();
        assert_eq!(after.len(), 1, "{after:?}");
        assert_eq!(after[0].agent, "toil");
        assert_eq!(
            after[0]
                .tokens
                .as_ref()
                .map(|tokens| (tokens.input, tokens.output)),
            Some((7, 3))
        );
    });
}
