use std::collections::BTreeMap;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fiddle_runtime::agent::spend::SpendHook;
use fiddle_runtime::core::{
    effect_id, payload_hash, CapabilityId, DeploymentRule, Direction, EffectName, FactBinding,
    GenerationId, HumanDecisionRequirement, InvocationRef, RequestKey, WorkKey,
};
use fiddle_runtime::core::{DefinitionContract, DefinitionDigest, Digest, NodeId, NodeKey};
use fiddle_runtime::core::{ProducerDigest, ProducerProfile};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::artifact::{ArtifactKind, ArtifactRef, ObjectReader, ObjectWriter};
use fiddle_runtime::factory::decision::{
    decide, held, pending, persist, redirects as redirects_of, refuse, refused, ApprovalError,
    Current, Decision, InteractionSource, Interpreter, Outcome, Pending, Proposal, Question,
    Recorder, Response, Stale, Suspension, DECISION_NODE, REDIRECT_NODE, REJECTED_NODE,
};
use fiddle_runtime::factory::effect_delivery::{
    ByValue, Converged, ConvergentAdapter, DeliveryClass, DeliveryDescriptor, DeliveryEffects,
    DeliveryError, DeliveryExecutor, DeliveryProposal, DeliveryRequest, DestinationError, Fault,
    Grant, StepAuthority,
};
use fiddle_runtime::factory::gate::{pass, Closing, GateError, Gated, Gatekeeper, Passed};
use fiddle_runtime::factory::lease::{acquire, Admitted, Clock};
use fiddle_runtime::factory::record::{OutputBinding, WorkRecord};
use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
use fiddle_runtime::factory::registry::{ContractRequirements, EffectAuthority};
use fiddle_runtime::factory::retain::{retain_under, Retention};
use fiddle_runtime::git::GitCli;
use fiddle_runtime::human::interpret::InterpretationBounds;
use fiddle_runtime::human::validate::{Decider, Ignored};
use rig_core::completion::Usage;
use rig_core::test_utils::{MockCompletionModel, MockTurn};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const PROJECT: &str = "fiddle";
const INVOCATION: &str = "jira:ISP-A";
const NAMESPACE: &str = "fiddle/meta";
const PATIENT: Duration = Duration::from_secs(60);
const TERM_MS: u64 = 600_000;
const NOW_MS: u64 = 1_000;
const EFFECT: &str = "fixture.approval_applied";
const PAYLOAD: &str = "approved-body";
const REVISED: &str = "revised-body";
const REQUIREMENTS: &str = "answer the brief";
const ISSUE: &str = "jira:ISP-A/issue";
const QUESTION: &str = "May fiddle apply the retained candidate to the queue?";
const DECIDER: u64 = 4_201;
const STRANGER: u64 = 9_999;
const TOKENS_PER_READING: u64 = 17;
const EARLY: &str = "not before the release freeze";

static LINKED: &[DeliveryDescriptor] = &[DeliveryDescriptor {
    name: EFFECT,
    minimum: HumanDecisionRequirement::Human,
    delivery: DeliveryClass::Convergent,
}];

#[test]
fn validate_exact_approval_bindings_and_authoritative_redirection() {
    let measured = exercise(
        json!({"responses":["valid-approve","forged-trigger","wrong-actor","changed-candidate","changed-payload","changed-fact","redirect","unclear"]}),
    );
    println!("{measured}");
    assert_eq!(
        measured["only_exact_authorized_approve_applies"],
        json!(true)
    );
    assert_eq!(measured["redirect_changes_request"], json!(true));
    assert_eq!(measured["unclear_stays_suspended"], json!(true));
    assert_eq!(measured["selected_candidate_regenerated"], json!(false));
    assert_eq!(
        measured["outcomes"],
        json!({
            "valid-approve": "approved",
            "forged-trigger": "suspended:unanswered",
            "wrong-actor": "suspended:unanswered",
            "changed-candidate": "invalidated:candidate",
            "changed-payload": "invalidated:payload",
            "changed-fact": "invalidated:fact",
            "redirect": "redirected",
            "redirect-again": "redirected",
            "redirect-retry": "invalidated:request",
            "redirect-blind": "invalidated:redirected",
            "unclear": "suspended:unclear",
        }),
        "{measured}"
    );
    assert_eq!(
        measured["applied"],
        json!({
            "valid-approve": 1,
            "forged-trigger": 0,
            "wrong-actor": 0,
            "changed-candidate": 0,
            "changed-payload": 0,
            "changed-fact": 0,
            "redirect": 0,
            "redirect-retry": 0,
            "redirect-blind": 0,
            "redirect-again": 0,
            "unclear": 0,
        }),
        "{measured}"
    );
    assert_eq!(
        measured["interpreted"],
        json!({
            "valid-approve": 1,
            "forged-trigger": 0,
            "wrong-actor": 0,
            "changed-candidate": 0,
            "changed-payload": 0,
            "changed-fact": 0,
            "redirect": 1,
            "redirect-retry": 0,
            "redirect-blind": 0,
            "redirect-again": 0,
            "unclear": 1,
        }),
        "{measured}"
    );
    assert_eq!(
        measured["declined"],
        json!({
            "valid-approve": [],
            "forged-trigger": ["foreign_source"],
            "wrong-actor": ["actor_not_authorized"],
            "changed-candidate": [],
            "changed-payload": [],
            "changed-fact": [],
            "redirect": [],
            "redirect-retry": [],
            "redirect-blind": [],
            "redirect-again": [],
            "unclear": [],
        }),
        "{measured}"
    );
    assert_eq!(
        measured["deliveries"],
        json!({
            "valid-approve": "applied",
            "forged-trigger": "awaiting_decision",
            "wrong-actor": "awaiting_decision",
            "changed-candidate": "awaiting_decision",
            "changed-payload": "awaiting_decision",
            "changed-fact": "awaiting_decision",
            "redirect": "awaiting_decision",
            "redirect-retry": "awaiting_decision",
            "redirect-blind": "awaiting_decision",
            "redirect-again": "awaiting_decision",
            "unclear": "awaiting_decision",
        }),
        "{measured}"
    );
    assert_eq!(
        measured["interpretation_charged"],
        json!(true),
        "{measured}"
    );
}

#[test]
fn a_shared_budget_already_spent_interprets_no_further_reply() {
    let measured = exercise(json!({"responses":["valid-approve","unclear"],"spend_bound":10}));
    assert_eq!(
        measured["outcomes"],
        json!({"valid-approve": "suspended:budget_exhausted", "unclear": "suspended:budget_exhausted"}),
        "{measured}"
    );
    assert_eq!(
        measured["interpreted"],
        json!({"valid-approve": 1, "unclear": 0}),
        "the reading that reached the bound is the last one sent: {measured}"
    );
    assert_eq!(measured["spent"], json!(TOKENS_PER_READING), "{measured}");
    assert_eq!(measured["writes"], json!(0), "{measured}");
}

#[test]
fn an_approval_for_another_effect_is_revalidated_outside_the_model() {
    let measured = exercise(json!({"responses":["valid-approve","changed-effect"]}));
    assert_eq!(
        measured["outcomes"],
        json!({"valid-approve": "approved", "changed-effect": "invalidated:effect"}),
        "{measured}"
    );
    assert_eq!(
        measured["applied"],
        json!({"valid-approve": 1, "changed-effect": 0}),
        "{measured}"
    );
    assert_eq!(
        measured["interpreted"],
        json!({"valid-approve": 1, "changed-effect": 0}),
        "{measured}"
    );
}

#[test]
fn a_reply_answers_only_the_question_it_follows() {
    let measured =
        exercise(json!({"responses":["valid-approve","earlier-approve","answered-later"]}));
    assert_eq!(
        measured["outcomes"],
        json!({
            "valid-approve": "approved",
            "earlier-approve": "suspended:unanswered",
            "answered-later": "suspended:unanswered",
        }),
        "{measured}"
    );
    assert_eq!(
        measured["applied"],
        json!({"valid-approve": 1, "earlier-approve": 0, "answered-later": 0}),
        "{measured}"
    );
    assert_eq!(
        measured["interpreted"],
        json!({"valid-approve": 1, "earlier-approve": 0, "answered-later": 0}),
        "{measured}"
    );
    assert_eq!(
        measured["declined"]["answered-later"],
        json!(["not_an_answer"]),
        "{measured}"
    );
}

#[test]
fn a_redirect_is_named_by_its_reply_and_read_back_by_a_fresh_process() {
    let measured = exercise(json!({"responses":["redirect"]}));
    assert_eq!(
        measured["redirect_request_stable"],
        json!(true),
        "{measured}"
    );
    assert_eq!(
        measured["interpreted"]["redirect-again"],
        json!(0),
        "{measured}"
    );
    assert_eq!(measured["redirect_fresh_read"], json!(true), "{measured}");
}

#[test]
fn a_hand_built_decision_cannot_reach_the_delivery_executor() {
    let control = compile_probe(&delivery_probe("None"));
    let forged = compile_probe(&delivery_probe("Some(forged)"));
    let stderr = String::from_utf8_lossy(&forged.stderr);
    assert!(
        control.status.success(),
        "the control probe builds a request without a decision: {}",
        String::from_utf8_lossy(&control.stderr)
    );
    assert!(
        !forged.status.success()
            && stderr.contains("E0308")
            && stderr.contains("Approval")
            && stderr.contains("ResolvedDecision"),
        "a ResolvedDecision built by hand is not an approval the executor takes: {stderr}"
    );
}

fn delivery_probe(decision: &str) -> String {
    format!(
        "\
use fiddle_runtime::core::{{DecisionBinding, DecisionRequestId, EffectId, InterpretedHumanDecision, PayloadHash}};
use fiddle_runtime::effect::ResolvedDecision;
use fiddle_runtime::factory::effect_delivery::{{DeliveryProposal, DeliveryRequest, StepAuthority}};
use fiddle_runtime::factory::lease::AdmissionLease;
pub fn probe(lease: &AdmissionLease, step: &StepAuthority, proposal: &DeliveryProposal) {{
    let forged = ResolvedDecision::approved(
        DecisionBinding {{
            request: DecisionRequestId(\"0000000000000000\".to_string()),
            effect: EffectId(\"0000000000000000\".to_string()),
            payload: PayloadHash(\"0000000000000000\".to_string()),
            head_sha: \"deadbeef\".to_string(),
        }},
        &InterpretedHumanDecision::Approve,
    )
    .unwrap();
    let request = DeliveryRequest {{ lease, step, proposal, decision: {decision} }};
    let _ = request.decision.is_some();
}}
"
    )
}

fn rustc_program() -> PathBuf {
    let cargo = PathBuf::from(env!("CARGO"));
    let sibling = cargo.with_file_name("rustc");
    match sibling.is_file() {
        true => sibling,
        false => PathBuf::from("rustc"),
    }
}

fn compile_probe(source: &str) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let probe = dir.path().join("probe.rs");
    std::fs::write(&probe, source).unwrap();
    let deps = std::env::current_exe()
        .unwrap()
        .parent()
        .expect("the test binary lives in cargo's deps directory")
        .to_path_buf();
    let mut rlibs: Vec<PathBuf> = std::fs::read_dir(&deps)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("libfiddle_runtime-") && name.ends_with(".rlib")
                })
        })
        .collect();
    rlibs.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap()
    });
    let rlib = rlibs
        .pop()
        .expect("cargo builds fiddle_runtime's rlib beside this test binary");
    Command::new(rustc_program())
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "lib",
            "--emit",
            "metadata",
        ])
        .arg("-o")
        .arg(dir.path().join("probe.meta"))
        .arg("-L")
        .arg(format!("dependency={}", deps.display()))
        .arg("--extern")
        .arg(format!("fiddle_runtime={}", rlib.display()))
        .arg(&probe)
        .output()
        .expect("the toolchain that built this test can compile a probe")
}

#[test]
fn a_recorded_redirect_refuses_every_later_reply_on_its_proposal() {
    let measured = exercise(json!({"responses":["redirect"]}));
    assert_eq!(
        measured["outcomes"]["redirect-blind"],
        json!("invalidated:redirected"),
        "{measured}"
    );
    assert_eq!(
        measured["applied"]["redirect-blind"],
        json!(0),
        "{measured}"
    );
    assert_eq!(
        measured["interpreted"]["redirect-blind"],
        json!(0),
        "{measured}"
    );
    assert_eq!(measured["writes"], json!(0), "{measured}");
}

#[test]
fn the_next_question_is_read_from_the_record_when_the_reply_is_decided() {
    let measured =
        exercise(json!({"responses":["valid-approve","answered-after-read","same-ordinal"]}));
    assert_eq!(
        measured["outcomes"],
        json!({
            "valid-approve": "approved",
            "answered-after-read": "suspended:unanswered",
            "same-ordinal": "suspended:unanswered",
        }),
        "{measured}"
    );
    assert_eq!(
        measured["applied"],
        json!({"valid-approve": 1, "answered-after-read": 0, "same-ordinal": 0}),
        "{measured}"
    );
    assert_eq!(
        measured["declined"],
        json!({
            "valid-approve": [],
            "answered-after-read": ["not_an_answer"],
            "same-ordinal": ["not_an_answer"],
        }),
        "{measured}"
    );
}

#[test]
fn the_reply_read_is_the_latest_by_position_and_a_tie_reads_none() {
    let measured = exercise(json!({"responses":["out-of-order","tied-replies"]}));
    assert_eq!(
        measured["read_early"]["out-of-order"],
        json!(false),
        "the channel listed the later reply first: {measured}"
    );
    assert_eq!(
        measured["outcomes"],
        json!({"out-of-order": "approved", "tied-replies": "suspended:conflicting"}),
        "{measured}"
    );
    assert_eq!(
        measured["interpreted"],
        json!({"out-of-order": 1, "tied-replies": 0}),
        "{measured}"
    );
    assert_eq!(
        measured["applied"],
        json!({"out-of-order": 1, "tied-replies": 0}),
        "{measured}"
    );
}

#[test]
fn an_approval_whose_proposal_was_redirected_before_delivery_is_refused() {
    let measured = exercise(json!({"responses":["approved-then-redirected"]}));
    assert_eq!(
        measured["outcomes"]["approved-then-redirected"],
        json!("approved"),
        "{measured}"
    );
    assert_eq!(
        measured["followed"]["approved-then-redirected"],
        json!("redirected"),
        "{measured}"
    );
    assert_eq!(
        measured["deliveries"]["approved-then-redirected"],
        json!("awaiting_decision"),
        "{measured}"
    );
    assert_eq!(measured["writes"], json!(0), "{measured}");
}

#[test]
fn an_approval_is_presented_to_the_executor_once() {
    let once = compile_probe(&presenting(
        "let _ = executor.converge(request, adapter).await;",
    ));
    let twice = compile_probe(&presenting(
        "let _ = executor.converge(request, adapter).await;\n    let _ = executor.converge(request, adapter).await;",
    ));
    let stderr = String::from_utf8_lossy(&twice.stderr);
    assert!(
        once.status.success(),
        "the control probe delivers one request: {}",
        String::from_utf8_lossy(&once.stderr)
    );
    assert!(
        !twice.status.success() && stderr.contains("E0382") && stderr.contains("request"),
        "a request and the approval it carries are spent by one delivery: {stderr}"
    );
}

fn presenting(body: &str) -> String {
    format!(
        "\
use fiddle_runtime::factory::effect_delivery::{{ConvergentAdapter, DeliveryExecutor, DeliveryRequest}};
pub async fn probe<A: ConvergentAdapter>(executor: &DeliveryExecutor<'_>, request: DeliveryRequest<'_>, adapter: &A) {{
    {body}
}}
"
    )
}

#[test]
fn a_proposal_is_read_back_only_as_it_was_retained() {
    let measured = exercise_retention();
    assert_eq!(
        measured,
        json!({
            "json_as_candidate": "not_a_candidate",
            "unwritable_repository": "unwritten",
            "stale_head": "conflict",
            "expired_lease": "unretained",
            "never_asked": "not_pending:0",
            "foreign_document": "diverged",
            "asked_twice": "not_pending:2",
            "objects_elsewhere": "unread",
            "as_retained": "pending",
            "redirect_misnamed": "diverged",
            "redirect_undecodable": "diverged",
            "redirect_foreign_corrupt": "accepted",
        })
    );
}

struct Scenario {
    response: Option<Response>,
    answer: &'static str,
    current: Changed,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Changed {
    Nothing,
    Candidate,
    Payload,
    Fact,
    Effect,
    Request,
}

fn scenario(name: &'static str, source: &InteractionSource) -> Scenario {
    let from = |source: &InteractionSource, author: u64, body: &str| {
        Some(Response {
            source: source.clone(),
            ordinal: 0,
            reference: format!("comment-{name}"),
            author: Decider::GitHubAuthor(author),
            body: body.to_string(),
        })
    };
    let approve = r#"{"decision":"approve","redirect":null,"evidence":"approve"}"#;
    let trigger = InteractionSource {
        channel: "trigger".to_string(),
        conversation: INVOCATION.to_string(),
    };
    let (response, answer, current) = match name {
        "valid-approve" => (from(source, DECIDER, "approve"), approve, Changed::Nothing),
        "forged-trigger" => (
            from(&trigger, DECIDER, "approve"),
            approve,
            Changed::Nothing,
        ),
        "wrong-actor" => (from(source, STRANGER, "approve"), approve, Changed::Nothing),
        "changed-candidate" => (
            from(source, DECIDER, "approve"),
            approve,
            Changed::Candidate,
        ),
        "changed-payload" => (from(source, DECIDER, "approve"), approve, Changed::Payload),
        "changed-fact" => (from(source, DECIDER, "approve"), approve, Changed::Fact),
        "changed-effect" => (from(source, DECIDER, "approve"), approve, Changed::Effect),
        "redirect" => (
            from(source, DECIDER, "use the staging queue instead"),
            r#"{"decision":"redirect","redirect":"use the staging queue","evidence":"use the staging queue instead"}"#,
            Changed::Nothing,
        ),
        "redirect-retry" => (from(source, DECIDER, "approve"), approve, Changed::Request),
        "redirect-again" => (
            None,
            r#"{"decision":"redirect","redirect":"send it to staging","evidence":"use the staging queue instead"}"#,
            Changed::Nothing,
        ),
        "earlier-approve" => (None, approve, Changed::Nothing),
        "answered-later" => (from(source, DECIDER, "approve"), approve, Changed::Nothing),
        "answered-after-read" => (from(source, DECIDER, "approve"), approve, Changed::Nothing),
        "same-ordinal" => (from(source, DECIDER, "approve"), approve, Changed::Nothing),
        "out-of-order" => (from(source, DECIDER, "approve"), approve, Changed::Nothing),
        "tied-replies" => (from(source, DECIDER, "approve"), approve, Changed::Nothing),
        "approved-then-redirected" => (from(source, DECIDER, "approve"), approve, Changed::Nothing),
        "redirect-blind" => (from(source, DECIDER, "approve"), approve, Changed::Nothing),
        "unclear" => (
            from(source, DECIDER, "maybe after lunch?"),
            r#"{"decision":"unclear","redirect":null,"evidence":"maybe after lunch?"}"#,
            Changed::Nothing,
        ),
        other => panic!("`{other}` is not a response this exercise can send"),
    };
    Scenario {
        response,
        answer,
        current,
    }
}

fn exercise(input: Value) -> Value {
    let named: Vec<&str> = input["responses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    let world = World::new();
    let authority = world.authority();
    let clock = FixedClock(NOW_MS);
    let cancel = CancellationToken::new();
    let deployment = Rule;
    let scope = scope(&deployment, &cancel);
    let admitted = admit(&authority, &clock, &scope);
    let writer = ObjectWriter::new(&world.clone).unwrap();
    let reader = ObjectReader::new(&world.clone).unwrap();
    let selected = world.candidate(&writer, "the retained answer");
    let regenerated = world.candidate(&writer, "a different answer");
    let selected_output = candidate_output(&admitted, &writer, &selected);
    let head = block(authority.read(&cancel)).unwrap().unwrap();
    match block(retain_under(
        &authority,
        &scope,
        &clock,
        &admitted.lease,
        &head,
        std::slice::from_ref(&selected_output),
    ))
    .unwrap()
    {
        Retention::Retained(_) => {}
        Retention::Conflict { .. } => panic!("the selected candidate races nothing"),
    }
    let candidates_before = retained_candidates(&world.remote_record());

    let destination = Destination::start();
    let adapter = ValueAdapter {
        address: destination.address,
    };
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = ContractRequirements {
        facts: vec![],
        authority: vec![EffectAuthority {
            effect: EffectName::parse(EFFECT).unwrap(),
            minimum: HumanDecisionRequirement::Human,
        }],
        resources: vec![],
        acceptance: "fixture".to_string(),
    };
    let step = StepAuthority {
        effects: vec![EffectName::parse(EFFECT).unwrap()],
    };
    let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
    let source = InteractionSource {
        channel: "github".to_string(),
        conversation: "peel/fiddle-acceptance#7".to_string(),
    };
    let actors = vec![Decider::GitHubAuthor(DECIDER)];
    let fact = FactBinding::observe(ISSUE, "r1", b"the issue as it was asked").unwrap();
    let moved_fact = FactBinding::observe(ISSUE, "r2", b"the issue edited since").unwrap();
    let spend = SpendHook::bounded_by(input["spend_bound"].as_u64());
    let bounds = InterpretationBounds {
        max_reply_bytes: 4_096,
        max_tokens: 256,
        deadline: Duration::from_secs(30),
    };
    let channel = Channel::default();

    let mut order: Vec<&'static str> = Vec::new();
    for name in &named {
        let name: &'static str = match *name {
            "valid-approve" => "valid-approve",
            "forged-trigger" => "forged-trigger",
            "wrong-actor" => "wrong-actor",
            "changed-candidate" => "changed-candidate",
            "changed-payload" => "changed-payload",
            "changed-fact" => "changed-fact",
            "changed-effect" => "changed-effect",
            "redirect" => "redirect",
            "unclear" => "unclear",
            "earlier-approve" => "earlier-approve",
            "answered-later" => "answered-later",
            "answered-after-read" => "answered-after-read",
            "same-ordinal" => "same-ordinal",
            "out-of-order" => "out-of-order",
            "tied-replies" => "tied-replies",
            "approved-then-redirected" => "approved-then-redirected",
            other => panic!("`{other}` is not a response this exercise can send"),
        };
        order.push(name);
        if name == "redirect" {
            order.push("redirect-again");
            order.push("redirect-retry");
            order.push("redirect-blind");
        }
    }

    let mut outcomes = serde_json::Map::new();
    let mut applied = serde_json::Map::new();
    let mut interpreted = serde_json::Map::new();
    let mut declined = serde_json::Map::new();
    let mut deliveries = serde_json::Map::new();
    let mut read_early = serde_json::Map::new();
    let mut followed = serde_json::Map::new();
    let mut redirects: BTreeMap<&str, (RequestKey, RequestKey, Direction)> = BTreeMap::new();
    let mut unclear_pending: Option<(Pending, bool)> = None;
    let mut readings = 0u64;
    let mut asked: BTreeMap<&str, Digest> = BTreeMap::new();

    for name in &order {
        let scenario = scenario(name, &source);
        let resource = match *name {
            "redirect-retry" | "redirect-again" | "redirect-blind" => "item-redirect".to_string(),
            other => format!("item-{other}"),
        };
        let recorder = Recorder {
            authority: &authority,
            scope: &scope,
            clock: &clock,
            lease: &admitted.lease,
            writer: &writer,
            reader: &reader,
        };
        let asked_for = |question: Question, resource: &str| Proposal {
            request: request_key(authority.work(), &[], &[]),
            source: source.clone(),
            question,
            actors: actors.clone(),
            candidate: selected.clone(),
            effect: effect_id(PROJECT, INVOCATION, EFFECT, resource),
            payload: payload_hash(PAYLOAD),
            facts: vec![fact.clone()],
        };
        let persisted = match *name {
            "redirect-retry" | "redirect-again" | "redirect-blind" => {
                block(pending(&authority, &reader, &cancel, asked["redirect"]))
            }
            _ => {
                let proposal = asked_for(channel.ask(&source), &resource);
                let head = block(authority.read(&cancel)).unwrap().unwrap();
                let persisted =
                    block(persist(&recorder, &head, &proposal)).unwrap_or_else(|error| {
                        panic!("{name}: the proposal was not persisted: {error}")
                    });
                asked.insert(name, persisted.id());
                let early = block(pending(&authority, &reader, &cancel, persisted.id()));
                let later_question = match *name {
                    "answered-later" | "answered-after-read" => Some(channel.ask(&source)),
                    "same-ordinal" => Some(Question {
                        reference: "a second question at the same position".to_string(),
                        ordinal: proposal.question.ordinal,
                    }),
                    _ => None,
                };
                if let Some(question) = later_question {
                    let next = asked_for(question, &format!("{resource}-next"));
                    let head = block(authority.read(&cancel)).unwrap().unwrap();
                    block(persist(&recorder, &head, &next)).unwrap();
                }
                match *name {
                    "answered-after-read" => early,
                    _ => block(pending(&authority, &reader, &cancel, persisted.id())),
                }
            }
        };
        let persisted = persisted.unwrap_or_else(|error| {
            panic!("{name}: the persisted proposal could not be read back: {error}")
        });

        let (directions, selected_ids): (Vec<Direction>, Vec<String>) = match scenario.current {
            Changed::Request => {
                let (_, _, direction) = &redirects["redirect"];
                (vec![direction.clone()], vec![direction.id.clone()])
            }
            _ => (vec![], vec![]),
        };
        let selected_refs: Vec<&str> = selected_ids.iter().map(String::as_str).collect();
        let current_candidate = match scenario.current {
            Changed::Candidate => regenerated.clone(),
            _ => selected.clone(),
        };
        let current_payload_text = match scenario.current {
            Changed::Payload => REVISED,
            _ => PAYLOAD,
        };
        let current_payload = payload_hash(current_payload_text);
        let current_effect = match scenario.current {
            Changed::Effect => effect_id(PROJECT, INVOCATION, EFFECT, "item-elsewhere"),
            _ => persisted.proposal().effect.clone(),
        };
        let current_facts = match scenario.current {
            Changed::Fact => vec![moved_fact.clone()],
            _ => vec![fact.clone()],
        };
        let current = Current {
            requirements: REQUIREMENTS,
            directions: &directions,
            selected: &selected_refs,
            candidate: &current_candidate,
            effect: &current_effect,
            payload: &current_payload,
            facts: &current_facts,
            actors: &actors,
        };
        let responses = match *name {
            "out-of-order" => {
                let early = Response {
                    body: EARLY.to_string(),
                    reference: "comment-out-of-order-early".to_string(),
                    ..copied(scenario.response.as_ref().unwrap())
                };
                channel.read(Some(early));
                let mut all = channel.read(scenario.response);
                all.reverse();
                all
            }
            "tied-replies" => {
                let first = channel.read(scenario.response);
                let tied = first.last().map(|reply| Response {
                    reference: "comment-tied-replies-twin".to_string(),
                    ..copied(reply)
                });
                channel.append(tied)
            }
            _ => channel.read(scenario.response),
        };
        let model = MockCompletionModel::new([MockTurn::text(scenario.answer).with_usage(Usage {
            input_tokens: TOKENS_PER_READING,
            output_tokens: 0,
            total_tokens: TOKENS_PER_READING,
            ..Usage::new()
        })]);
        let decision = block(decide(
            &persisted,
            &current,
            &responses,
            Interpreter {
                model: model.clone(),
                question: QUESTION,
                bounds: &bounds,
                spend: &spend,
            },
            &recorder,
        ))
        .unwrap_or_else(|error| panic!("{name}: the decision was refused: {error}"));
        let mut calls = model.requests().len() as u64;
        let sent = serde_json::to_string(&model.requests()).unwrap();
        read_early.insert(name.to_string(), json!(sent.contains(EARLY)));
        if *name == "approved-then-redirected" {
            let redirecting = Response {
                body: "use the staging queue instead".to_string(),
                reference: "comment-approved-then-redirected-later".to_string(),
                ..copied(responses.last().unwrap())
            };
            let responses = channel.read(Some(redirecting));
            let model = MockCompletionModel::new([MockTurn::text(
                r#"{"decision":"redirect","redirect":"use the staging queue","evidence":"use the staging queue instead"}"#,
            )
            .with_usage(Usage {
                input_tokens: TOKENS_PER_READING,
                output_tokens: 0,
                total_tokens: TOKENS_PER_READING,
                ..Usage::new()
            })]);
            let later = block(decide(
                &persisted,
                &current,
                &responses,
                Interpreter {
                    model: model.clone(),
                    question: QUESTION,
                    bounds: &bounds,
                    spend: &spend,
                },
                &recorder,
            ))
            .unwrap();
            calls += model.requests().len() as u64;
            followed.insert(name.to_string(), json!(spelled(&later)));
        }
        readings += calls;

        let delivery = DeliveryProposal {
            effect: EffectName::parse(EFFECT).unwrap(),
            resource: resource.clone(),
            payload: current_payload_text.to_string(),
            epoch: admitted.lease.epoch(),
            precondition: None,
        };
        if let Outcome::Redirected(redirect) = &decision.outcome {
            redirects.insert(
                name,
                (
                    persisted.proposal().request,
                    redirect.request,
                    redirect.direction.clone(),
                ),
            );
        }
        outcomes.insert(name.to_string(), json!(spelled(&decision)));
        declined.insert(
            name.to_string(),
            json!(decision
                .declined
                .iter()
                .filter(|reply| reply.comment == format!("comment-{name}"))
                .map(|reply| reason_name(reply.reason))
                .collect::<Vec<_>>()),
        );
        let approval = match decision.outcome {
            Outcome::Approved(approval) => Some(approval),
            _ => None,
        };
        let before = destination.applied(&resource);
        let delivered = block(executor.converge(
            DeliveryRequest {
                lease: &admitted.lease,
                step: &step,
                proposal: &delivery,
                decision: approval,
            },
            &adapter,
        ));
        let after = destination.applied(&resource);

        if *name == "unclear" {
            let still = block(pending(&authority, &reader, &cancel, persisted.id()));
            unclear_pending = Some((persisted.clone(), still.is_ok_and(|held| held == persisted)));
        }

        applied.insert(name.to_string(), json!(after - before));
        interpreted.insert(name.to_string(), json!(calls));
        deliveries.insert(
            name.to_string(),
            json!(match &delivered {
                Ok(Converged::Applied) => "applied".to_string(),
                Ok(Converged::Held) => "held".to_string(),
                Err(error) => refusal(error),
            }),
        );
    }

    let writes = destination.writes();
    let only_exact_authorized_approve_applies = order.contains(&"valid-approve")
        && writes.len() == 1
        && writes[0] == ("item-valid-approve".to_string(), PAYLOAD.to_string())
        && applied
            .iter()
            .all(|(name, count)| *count == json!(u64::from(name == "valid-approve")))
        && ["forged-trigger", "wrong-actor"].iter().all(|name| {
            interpreted
                .get(*name)
                .is_none_or(|calls| *calls == json!(0))
        });
    let redirect_changes_request = redirects
        .get("redirect")
        .is_some_and(|(asked, redirected, _)| asked != redirected)
        && outcomes.get("redirect-retry") == Some(&json!("invalidated:request"))
        && applied.get("redirect") == Some(&json!(0))
        && applied.get("redirect-retry") == Some(&json!(0));
    let redirect_request_stable = match (redirects.get("redirect"), redirects.get("redirect-again"))
    {
        (Some((_, first, _)), Some((_, again, _))) => first == again,
        _ => false,
    };
    let redirect_fresh_read = match (asked.get("redirect"), redirects.get("redirect")) {
        (Some(proposal), Some((_, request, direction))) => {
            let fresh = world.fresh_authority("fresh");
            let fresh_reader = ObjectReader::new(&world.fresh_path("fresh")).unwrap();
            let recorded = block(redirects_of(&fresh, &fresh_reader, &cancel, *proposal));
            match recorded.as_deref() {
                Ok([only]) => {
                    let derived = request_key(
                        fresh.work(),
                        std::slice::from_ref(&only.direction),
                        &[only.direction.id.as_str()],
                    );
                    only.request == *request && derived == *request && only.direction == *direction
                }
                _ => false,
            }
        }
        _ => false,
    };
    let unclear_stays_suspended = outcomes.get("unclear") == Some(&json!("suspended:unclear"))
        && interpreted.get("unclear") == Some(&json!(1))
        && applied.get("unclear") == Some(&json!(0))
        && unclear_pending.as_ref().is_some_and(|(_, held)| *held);
    let record = world.remote_record();
    let candidates_after = retained_candidates(&record);
    let decisions = record
        .as_ref()
        .map(|record| {
            record
                .outputs
                .iter()
                .filter(|output| output.key.node.as_str() == DECISION_NODE)
                .count()
        })
        .unwrap_or_default();
    json!({
        "only_exact_authorized_approve_applies": only_exact_authorized_approve_applies,
        "redirect_changes_request": redirect_changes_request,
        "unclear_stays_suspended": unclear_stays_suspended,
        "selected_candidate_regenerated": candidates_before.is_empty()
            || candidates_before != candidates_after,
        "redirect_request_stable": redirect_request_stable,
        "redirect_fresh_read": redirect_fresh_read,
        "outcomes": outcomes,
        "applied": applied,
        "interpreted": interpreted,
        "declined": declined,
        "deliveries": deliveries,
        "read_early": read_early,
        "followed": followed,
        "writes": writes.len(),
        "asked": channel.asked(),
        "persisted_proposals": decisions,
        "candidates": candidates_after,
        "interpretation_charged": readings > 0 && spend.spent() == readings * TOKENS_PER_READING,
        "spent": spend.spent(),
    })
}

fn spelled(decision: &Decision) -> String {
    match &decision.outcome {
        Outcome::Approved(_) => "approved".to_string(),
        Outcome::Rejected { .. } => "rejected".to_string(),
        Outcome::Redirected(_) => "redirected".to_string(),
        Outcome::Suspended(Suspension::Unanswered) => "suspended:unanswered".to_string(),
        Outcome::Suspended(Suspension::Unclear) => "suspended:unclear".to_string(),
        Outcome::Suspended(Suspension::BudgetExhausted) => "suspended:budget_exhausted".to_string(),
        Outcome::Suspended(Suspension::Conflicting) => "suspended:conflicting".to_string(),
        Outcome::Invalidated { stale } => format!(
            "invalidated:{}",
            stale
                .iter()
                .map(|stale| match stale {
                    Stale::Request => "request",
                    Stale::Candidate => "candidate",
                    Stale::Effect => "effect",
                    Stale::Payload => "payload",
                    Stale::Fact { .. } => "fact",
                    Stale::Redirected => "redirected",
                })
                .collect::<Vec<_>>()
                .join("+")
        ),
    }
}

fn reason_name(reason: Ignored) -> String {
    serde_json::to_value(reason)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

fn refusal(error: &DeliveryError) -> String {
    match error {
        DeliveryError::AwaitingDecision { .. } => "awaiting_decision".to_string(),
        DeliveryError::PayloadDiverged { .. } => "payload_diverged".to_string(),
        other => other.to_string(),
    }
}

fn retained_candidates(record: &Option<WorkRecord>) -> Vec<String> {
    let mut held: Vec<String> = record
        .iter()
        .flat_map(|record| &record.outputs)
        .filter(|output| {
            output.key.node.as_str() != DECISION_NODE
                && !output.key.node.as_str().starts_with(REDIRECT_NODE)
        })
        .flat_map(|output| &output.artifacts)
        .filter(|artifact| artifact.kind == ArtifactKind::Candidate)
        .map(|artifact| artifact.object.as_str().to_string())
        .collect();
    held.sort();
    held
}

#[derive(Default)]
struct Channel {
    asked: Mutex<Vec<String>>,
    replies: Mutex<Vec<Response>>,
    written: Mutex<u64>,
}

fn copied(response: &Response) -> Response {
    Response {
        source: response.source.clone(),
        ordinal: response.ordinal,
        reference: response.reference.clone(),
        author: response.author.clone(),
        body: response.body.clone(),
    }
}

impl Channel {
    fn ask(&self, source: &InteractionSource) -> Question {
        let ordinal = self.next();
        let reference = format!(
            "{}:{} question {ordinal}",
            source.channel, source.conversation
        );
        self.asked.lock().unwrap().push(reference.clone());
        Question { reference, ordinal }
    }

    fn next(&self) -> u64 {
        let mut written = self.written.lock().unwrap();
        *written += 1;
        *written
    }

    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    fn append(&self, response: Option<Response>) -> Vec<Response> {
        let mut replies = self.replies.lock().unwrap();
        replies.extend(response);
        replies.iter().map(copied).collect()
    }

    fn read(&self, response: Option<Response>) -> Vec<Response> {
        let written = response.map(|response| Response {
            ordinal: self.next(),
            ..response
        });
        let mut replies = self.replies.lock().unwrap();
        replies.extend(written);
        replies.iter().map(copied).collect()
    }
}

fn candidate_output(
    admitted: &Admitted,
    writer: &ObjectWriter,
    candidate: &ArtifactRef,
) -> OutputBinding {
    let evidence = writer
        .blob(
            ArtifactKind::Evidence,
            b"the candidate passed its evaluation",
        )
        .unwrap();
    OutputBinding {
        key: NodeKey {
            generation: admitted.lease.generation(),
            node: NodeId::parse("implement/candidate").unwrap(),
            definition: DefinitionDigest::derive(&DefinitionContract {
                step_kind: "implement".into(),
                input_schema: "brief.v1".into(),
                output_schema: "candidate.v1".into(),
                required_facts: vec![],
                minimum_authority: "Automatic".into(),
                acceptance: "the candidate answers the brief".into(),
            })
            .unwrap(),
            input: Digest::of_fields("test.input", &[b"brief"]),
        },
        producer: ProducerDigest::derive(&ProducerProfile {
            model: "model".into(),
            reasoning: "medium".into(),
            prompt: "implement".into(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".into(),
            feedback: "none".into(),
        })
        .unwrap(),
        facts: vec![],
        artifacts: vec![candidate.clone(), evidence],
        evidence: vec![],
    }
}

fn request_key(work: &WorkKey, observed: &[Direction], selected: &[&str]) -> RequestKey {
    RequestKey::derive(work, REQUIREMENTS, observed, selected).unwrap()
}

struct Rule;

impl DeploymentPolicy for Rule {
    fn rule_for(&self, kind: &EffectName) -> DeploymentRule {
        match kind.as_str().starts_with("fixture.") {
            true => DeploymentRule::RequireHuman,
            false => DeploymentRule::Allow,
        }
    }
}

fn scope<'a>(deployment: &'a Rule, cancel: &'a CancellationToken) -> RecordScope<'a> {
    RecordScope {
        capability: CapabilityId("fixture.approval"),
        project: PROJECT,
        invocation_ref: INVOCATION,
        deployment,
        cancel,
    }
}

struct FixedClock(u64);

impl Clock for FixedClock {
    fn now_ms(&self) -> u64 {
        self.0
    }
}

fn admit(authority: &RecordAuthority, clock: &FixedClock, scope: &RecordScope<'_>) -> Admitted {
    let observed = block(authority.read(scope.cancel)).unwrap();
    let generation = GenerationId::of(&request_key(authority.work(), &[], &[]));
    match block(acquire(
        authority,
        scope,
        clock,
        observed.as_ref(),
        generation,
        "worker",
        TERM_MS,
    )) {
        Ok(Proceeded::Ran(admitted)) => admitted,
        Ok(Proceeded::Conflict { .. }) => panic!("the admission races nothing"),
        Err(error) => panic!("the admission was refused: {error}"),
    }
}

struct Destination {
    address: SocketAddr,
    held: Arc<Mutex<Held>>,
}

#[derive(Default)]
struct Held {
    value: BTreeMap<String, String>,
    writes: Vec<(String, String)>,
}

impl Destination {
    fn start() -> Destination {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let held = Arc::new(Mutex::new(Held::default()));
        let shared = Arc::clone(&held);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                serve(stream.unwrap(), &shared);
            }
        });
        Destination { address, held }
    }

    fn applied(&self, resource: &str) -> u64 {
        self.held
            .lock()
            .unwrap()
            .writes
            .iter()
            .filter(|(written, _)| written == resource)
            .count() as u64
    }

    fn writes(&self) -> Vec<(String, String)> {
        self.held.lock().unwrap().writes.clone()
    }
}

fn serve(mut stream: TcpStream, shared: &Mutex<Held>) {
    let Some((method, path, body)) = read_request(&mut stream) else {
        return;
    };
    let resource = path.rsplit('/').next().unwrap_or_default().to_string();
    let mut held = shared.lock().unwrap();
    let (status, answer) = match method.as_str() {
        "GET" => match held.value.get(&resource) {
            Some(value) => (200, value.clone()),
            None => (404, String::new()),
        },
        "PUT" => {
            held.value.insert(resource.clone(), body.clone());
            held.writes.push((resource, body));
            (200, "stored".to_string())
        }
        _ => (405, String::new()),
    };
    drop(held);
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Destination\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    );
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let end = loop {
        if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let length: usize = lines
        .filter_map(|line| line.split_once(": "))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, value)| value.trim().parse().unwrap());
    while buffer.len() < end + length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8_lossy(&buffer[end..end + length]).to_string();
    Some((method, path, body))
}

struct Unsettled;

impl DestinationError for Unsettled {
    fn fault(&self) -> Fault {
        Fault::Unreadable
    }
}

struct ValueAdapter {
    address: SocketAddr,
}

impl ValueAdapter {
    fn exchange(&self, method: &str, path: &str, body: &str) -> Option<(u16, String)> {
        let mut stream = TcpStream::connect(self.address).ok()?;
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: destination\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .ok()?;
        let mut response = String::new();
        stream.read_to_string(&mut response).ok()?;
        let (head, answer) = response.split_once("\r\n\r\n")?;
        let status = head.split(' ').nth(1)?.parse().ok()?;
        Some((status, answer.to_string()))
    }
}

impl ConvergentAdapter for ValueAdapter {
    type Error = Unsettled;

    fn observe(
        &self,
        grant: &Grant<ByValue>,
    ) -> impl Future<Output = Result<Option<String>, Unsettled>> {
        let answer = self.exchange("GET", &format!("/value/{}", grant.resource()), "");
        async move {
            match answer {
                Some((200, value)) => Ok(Some(value)),
                Some((404, _)) => Ok(None),
                _ => Err(Unsettled),
            }
        }
    }

    fn converge(&self, grant: &Grant<ByValue>) -> impl Future<Output = Result<(), Unsettled>> {
        let answer = self.exchange(
            "PUT",
            &format!("/value/{}", grant.resource()),
            grant.payload(),
        );
        async move {
            match answer {
                Some((200, _)) => Ok(()),
                _ => Err(Unsettled),
            }
        }
    }
}

struct World {
    _dir: tempfile::TempDir,
    remote: PathBuf,
    clone: PathBuf,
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
        let clone = dir.path().join("clone");
        git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
        git(&clone, &["config", "user.name", "fiddle test"]);
        git(&clone, &["config", "user.email", "test@example.invalid"]);
        let invocation = INVOCATION.parse::<InvocationRef>().unwrap();
        World {
            _dir: dir,
            remote,
            clone,
            work: WorkKey::derive(PROJECT, &invocation).unwrap(),
        }
    }

    fn authority(&self) -> RecordAuthority {
        let git = GitCli::new(
            PathBuf::from("git"),
            String::new(),
            "FIDDLE_GITHUB_TOKEN",
            PATIENT,
        );
        block(RecordAuthority::open(
            &self.clone,
            path(&self.remote),
            NAMESPACE,
            self.work.clone(),
            git,
            &CancellationToken::new(),
        ))
        .unwrap()
    }

    fn fresh_path(&self, name: &str) -> PathBuf {
        self._dir.path().join(name)
    }

    fn fresh_authority(&self, name: &str) -> RecordAuthority {
        let fresh = self.fresh_path(name);
        git(
            self._dir.path(),
            &["clone", "-q", path(&self.remote), path(&fresh)],
        );
        let git = GitCli::new(
            PathBuf::from("git"),
            String::new(),
            "FIDDLE_GITHUB_TOKEN",
            PATIENT,
        );
        block(RecordAuthority::open(
            &fresh,
            path(&self.remote),
            NAMESPACE,
            self.work.clone(),
            git,
            &CancellationToken::new(),
        ))
        .unwrap()
    }

    fn candidate(&self, writer: &ObjectWriter, answer: &str) -> ArtifactRef {
        let file = writer
            .blob(
                ArtifactKind::Json,
                json!({"answer": answer}).to_string().as_bytes(),
            )
            .unwrap();
        writer.candidate(&[("answer.json", &file)], answer).unwrap()
    }

    fn remote_record(&self) -> Option<WorkRecord> {
        let verify = tempfile::tempdir().unwrap();
        git(verify.path(), &["init", "-q", "-b", "main"]);
        let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", self.work.as_str());
        let fetched = test_git(verify.path())
            .args(["fetch", "-q", "--no-tags", path(&self.remote), &record_ref])
            .output()
            .unwrap();
        if !fetched.status.success() {
            return None;
        }
        let shown = test_git(verify.path())
            .args(["cat-file", "blob", "FETCH_HEAD:record.json"])
            .output()
            .unwrap();
        shown
            .status
            .success()
            .then(|| WorkRecord::decode(&shown.stdout).unwrap())
    }
}

fn block<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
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

fn exercise_retention() -> Value {
    let world = World::new();
    let authority = world.authority();
    let clock = FixedClock(NOW_MS);
    let cancel = CancellationToken::new();
    let deployment = Rule;
    let scope = scope(&deployment, &cancel);
    let admitted = admit(&authority, &clock, &scope);
    let writer = ObjectWriter::new(&world.clone).unwrap();
    let reader = ObjectReader::new(&world.clone).unwrap();
    let selected = world.candidate(&writer, "the retained answer");
    let source = InteractionSource {
        channel: "github".to_string(),
        conversation: "peel/fiddle-acceptance#7".to_string(),
    };
    let proposal_for = |resource: &str| Proposal {
        request: request_key(authority.work(), &[], &[]),
        source: source.clone(),
        question: Question {
            reference: format!("question-{resource}"),
            ordinal: 1,
        },
        actors: vec![Decider::GitHubAuthor(DECIDER)],
        candidate: selected.clone(),
        effect: effect_id(PROJECT, INVOCATION, EFFECT, resource),
        payload: payload_hash(PAYLOAD),
        facts: vec![FactBinding::observe(ISSUE, "r1", b"the issue").unwrap()],
    };
    let head = || block(authority.read(&cancel)).unwrap().unwrap();
    let persisted = |observed: &fiddle_runtime::factory::record::RecordHead,
                     clock: &FixedClock,
                     writer: &ObjectWriter,
                     proposal: &Proposal| {
        let recorder = Recorder {
            authority: &authority,
            scope: &scope,
            clock,
            lease: &admitted.lease,
            writer,
            reader: &reader,
        };
        block(persist(&recorder, observed, proposal))
    };
    let mut measured = serde_json::Map::new();

    let not_a_commit = writer.blob(ArtifactKind::Json, b"{}").unwrap();
    let mut json_as_candidate = proposal_for("item-json");
    json_as_candidate.candidate = not_a_commit;
    measured.insert(
        "json_as_candidate".into(),
        json!(state(persisted(
            &head(),
            &clock,
            &writer,
            &json_as_candidate
        ))),
    );

    let plain = world.clone.parent().unwrap().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let unwritable = ObjectWriter::new(&plain).unwrap();
    measured.insert(
        "unwritable_repository".into(),
        json!(state(persisted(
            &head(),
            &clock,
            &unwritable,
            &proposal_for("item-plain")
        ))),
    );

    let stale = head();
    persisted(&stale, &clock, &writer, &proposal_for("item-first")).unwrap();
    measured.insert(
        "stale_head".into(),
        json!(state(persisted(
            &stale,
            &clock,
            &writer,
            &proposal_for("item-second")
        ))),
    );

    let late = FixedClock(NOW_MS + TERM_MS + 1);
    measured.insert(
        "expired_lease".into(),
        json!(state(persisted(
            &head(),
            &late,
            &writer,
            &proposal_for("item-late")
        ))),
    );

    let never = proposal_for("item-never");
    measured.insert(
        "never_asked".into(),
        json!(state(block(pending(
            &authority,
            &reader,
            &cancel,
            never.id()
        )))),
    );

    let asked = persisted(&head(), &clock, &writer, &proposal_for("item-asked")).unwrap();
    let record = head();
    let retained = record
        .record()
        .outputs
        .iter()
        .find(|output| output.key.input == asked.id())
        .unwrap()
        .clone();
    let foreign = proposal_for("item-foreign");
    let forged = OutputBinding {
        key: NodeKey {
            input: foreign.id(),
            ..retained.key.clone()
        },
        ..retained.clone()
    };
    retain_forged(&authority, &scope, &clock, &admitted, &record, forged);
    measured.insert(
        "foreign_document".into(),
        json!(state(block(pending(
            &authority,
            &reader,
            &cancel,
            foreign.id()
        )))),
    );

    let elsewhere = ObjectReader::new(&plain).unwrap();
    measured.insert(
        "objects_elsewhere".into(),
        json!(state(block(pending(
            &authority,
            &elsewhere,
            &cancel,
            asked.id()
        )))),
    );

    let read_back = block(pending(&authority, &reader, &cancel, asked.id()));
    let held = read_back
        .as_ref()
        .is_ok_and(|held| held.proposal() == asked.proposal() && held.id() == asked.id());
    measured.insert(
        "as_retained".into(),
        json!(match held {
            true => "pending".to_string(),
            false => state(read_back),
        }),
    );
    let several = OutputBinding {
        key: NodeKey {
            definition: DefinitionDigest(Digest::of_fields("test.other", &[b"definition"])),
            ..retained.key.clone()
        },
        ..retained.clone()
    };
    retain_forged(&authority, &scope, &clock, &admitted, &head(), several);
    measured.insert(
        "asked_twice".into(),
        json!(state(block(pending(
            &authority,
            &reader,
            &cancel,
            asked.id()
        )))),
    );

    let forged_redirect = |proposal: Digest, input: &[u8], document: &[u8]| {
        let bound = writer.blob(ArtifactKind::Evidence, document).unwrap();
        OutputBinding {
            key: NodeKey {
                node: NodeId::parse(&format!("{REDIRECT_NODE}/{proposal}")).unwrap(),
                input: Digest::of_fields("test.redirect", &[input]),
                ..retained.key.clone()
            },
            artifacts: vec![selected.clone(), bound],
            ..retained.clone()
        }
    };
    let misnamed = json!({
        "schema": "fiddle.decision.redirect.v1",
        "proposal": asked.id(),
        "reference": "reply-misnamed",
        "request": asked.proposal().request,
        "direction": "redirect-misnamed",
        "instruction": "use the staging queue",
    })
    .to_string();
    retain_forged(
        &authority,
        &scope,
        &clock,
        &admitted,
        &head(),
        forged_redirect(asked.id(), b"misnamed", misnamed.as_bytes()),
    );
    measured.insert(
        "redirect_misnamed".into(),
        json!(state(block(redirects_of(
            &authority,
            &reader,
            &cancel,
            asked.id()
        )))),
    );
    retain_forged(
        &authority,
        &scope,
        &clock,
        &admitted,
        &head(),
        forged_redirect(never.id(), b"undecodable", b"not a redirect"),
    );
    let clean = proposal_for("item-clean");
    measured.insert(
        "redirect_foreign_corrupt".into(),
        json!(state(block(redirects_of(
            &authority,
            &reader,
            &cancel,
            clean.id()
        )))),
    );
    measured.insert(
        "redirect_undecodable".into(),
        json!(state(block(redirects_of(
            &authority,
            &reader,
            &cancel,
            never.id()
        )))),
    );
    Value::Object(measured)
}

fn retain_forged(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &FixedClock,
    admitted: &Admitted,
    observed: &fiddle_runtime::factory::record::RecordHead,
    output: OutputBinding,
) {
    match block(retain_under(
        authority,
        scope,
        clock,
        &admitted.lease,
        observed,
        &[output],
    ))
    .unwrap()
    {
        Retention::Retained(_) => {}
        Retention::Conflict { .. } => panic!("the forged output races nothing"),
    }
}

fn state<T>(result: Result<T, ApprovalError>) -> String {
    match result {
        Ok(_) => "accepted".to_string(),
        Err(ApprovalError::NotACandidate) => "not_a_candidate".to_string(),
        Err(ApprovalError::Cancelled { .. }) => "cancelled".to_string(),
        Err(ApprovalError::Identity(_)) => "identity".to_string(),
        Err(ApprovalError::Unwritten { .. }) => "unwritten".to_string(),
        Err(ApprovalError::Unretained { .. }) => "unretained".to_string(),
        Err(ApprovalError::Conflict { .. }) => "conflict".to_string(),
        Err(ApprovalError::NotPending { count, .. }) => format!("not_pending:{count}"),
        Err(ApprovalError::Unread { .. }) => "unread".to_string(),
        Err(ApprovalError::Diverged { .. }) => "diverged".to_string(),
        Err(ApprovalError::Unrecorded) => "unrecorded".to_string(),
        Err(ApprovalError::Interrupted) => "interrupted".to_string(),
        Err(ApprovalError::AnsweredTwice { count, .. }) => format!("answered_twice:{count}"),
    }
}

#[test]
fn the_held_proposal_is_found_by_its_candidate_effect_and_payload() {
    let world = World::new();
    let authority = world.authority();
    let clock = FixedClock(NOW_MS);
    let cancel = CancellationToken::new();
    let deployment = Rule;
    let scope = scope(&deployment, &cancel);
    let admitted = admit(&authority, &clock, &scope);
    let writer = ObjectWriter::new(&world.clone).unwrap();
    let reader = ObjectReader::new(&world.clone).unwrap();
    let asked = world.candidate(&writer, "the retained answer");
    let other = world.candidate(&writer, "a different answer");
    let head = block(authority.read(&cancel)).unwrap().unwrap();
    match block(retain_under(
        &authority,
        &scope,
        &clock,
        &admitted.lease,
        &head,
        &[candidate_output(&admitted, &writer, &asked)],
    ))
    .unwrap()
    {
        Retention::Retained(_) => {}
        Retention::Conflict { .. } => panic!("the candidate races nothing"),
    }
    let effect = effect_id(PROJECT, INVOCATION, EFFECT, "item-held");
    let payload = payload_hash(PAYLOAD);
    let proposal = Proposal {
        request: request_key(authority.work(), &[], &[]),
        source: InteractionSource {
            channel: "jira".to_string(),
            conversation: "ISP-A".to_string(),
        },
        question: Question {
            reference: "jira:ISP-A/comment/1".to_string(),
            ordinal: 1,
        },
        actors: vec![Decider::GitHubAuthor(DECIDER)],
        candidate: asked.clone(),
        effect: effect.clone(),
        payload: payload.clone(),
        facts: vec![],
    };
    let recorder = Recorder {
        authority: &authority,
        scope: &scope,
        clock: &clock,
        lease: &admitted.lease,
        writer: &writer,
        reader: &reader,
    };
    let observed = block(authority.read(&cancel)).unwrap().unwrap();
    let persisted = block(persist(&recorder, &observed, &proposal)).unwrap();
    let found = |candidate: &ArtifactRef,
                 effect: &fiddle_runtime::core::EffectId,
                 payload: &fiddle_runtime::core::PayloadHash| {
        block(held(
            &authority, &reader, &cancel, candidate, effect, payload,
        ))
        .unwrap()
        .map(|pending| pending.id())
    };
    assert_eq!(
        found(&asked, &effect, &payload),
        Some(persisted.id()),
        "the proposal retained for this candidate, effect and payload is found again"
    );
    assert_eq!(
        found(&other, &effect, &payload),
        None,
        "a proposal for another candidate does not answer for this one"
    );
    assert_eq!(
        found(
            &asked,
            &effect_id(PROJECT, INVOCATION, EFFECT, "item-other"),
            &payload
        ),
        None,
        "a proposal for another effect does not answer for this one"
    );
    assert_eq!(
        found(&asked, &effect, &payload_hash(REVISED)),
        None,
        "a proposal for another payload does not answer for this one"
    );
    let document = block(authority.read(&cancel))
        .unwrap()
        .unwrap()
        .record()
        .outputs
        .iter()
        .find(|output| output.key.input == persisted.id())
        .unwrap()
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == ArtifactKind::Evidence)
        .unwrap()
        .clone();
    assert_eq!(
        state(block(held(
            &authority, &reader, &cancel, &document, &effect, &payload
        ))),
        "not_a_candidate",
        "the proposal's own document is not a candidate and finds no proposal"
    );
    let stopped = CancellationToken::new();
    stopped.cancel();
    assert_eq!(
        state(block(held(
            &authority, &reader, &stopped, &asked, &effect, &payload
        ))),
        "interrupted",
        "a cancelled read is reported as cancelled, not as a record that cannot be read"
    );
    let record = block(authority.read(&cancel)).unwrap().unwrap();
    let retained = record
        .record()
        .outputs
        .iter()
        .find(|output| output.key.input == persisted.id())
        .unwrap()
        .clone();
    let forged = OutputBinding {
        key: NodeKey {
            input: Digest::of_fields("test.forged", &[b"another proposal"]),
            ..retained.key.clone()
        },
        ..retained
    };
    retain_forged(&authority, &scope, &clock, &admitted, &record, forged);
    assert_eq!(
        state(block(held(
            &authority, &reader, &cancel, &asked, &effect, &payload
        ))),
        "diverged",
        "one retained proposal that does not hold its identity makes the search refuse"
    );
}

#[test]
fn the_latest_question_held_for_one_binding_is_the_one_found() {
    let world = World::new();
    let authority = world.authority();
    let clock = FixedClock(NOW_MS);
    let cancel = CancellationToken::new();
    let deployment = Rule;
    let scope = scope(&deployment, &cancel);
    let admitted = admit(&authority, &clock, &scope);
    let writer = ObjectWriter::new(&world.clone).unwrap();
    let reader = ObjectReader::new(&world.clone).unwrap();
    let candidate = world.candidate(&writer, "the retained answer");
    let head = || block(authority.read(&cancel)).unwrap().unwrap();
    match block(retain_under(
        &authority,
        &scope,
        &clock,
        &admitted.lease,
        &head(),
        &[candidate_output(&admitted, &writer, &candidate)],
    ))
    .unwrap()
    {
        Retention::Retained(_) => {}
        Retention::Conflict { .. } => panic!("the candidate races nothing"),
    }
    let effect = effect_id(PROJECT, INVOCATION, EFFECT, "item-asked-again");
    let payload = payload_hash(PAYLOAD);
    let recorder = Recorder {
        authority: &authority,
        scope: &scope,
        clock: &clock,
        lease: &admitted.lease,
        writer: &writer,
        reader: &reader,
    };
    let asking = |ordinal: u64| Proposal {
        request: request_key(authority.work(), &[], &[]),
        source: InteractionSource {
            channel: "jira".to_string(),
            conversation: "ISP-A".to_string(),
        },
        question: Question {
            reference: format!("jira:ISP-A/comment/{ordinal}"),
            ordinal,
        },
        actors: vec![Decider::GitHubAuthor(DECIDER)],
        candidate: candidate.clone(),
        effect: effect.clone(),
        payload: payload.clone(),
        facts: vec![],
    };
    let ids: BTreeMap<u64, Digest> = [7, 2, 9, 4]
        .into_iter()
        .map(|ordinal| {
            let persisted = block(persist(&recorder, &head(), &asking(ordinal))).unwrap();
            (ordinal, persisted.id())
        })
        .collect();
    let found = block(held(
        &authority, &reader, &cancel, &candidate, &effect, &payload,
    ))
    .unwrap()
    .map(|pending| pending.id());
    let named: Vec<(u64, String)> = ids
        .iter()
        .map(|(ordinal, id)| (*ordinal, id.to_string()))
        .collect();
    assert_eq!(
        found,
        Some(ids[&9]),
        "of four questions asked for one binding, the latest is found: {named:?}"
    );
}

#[test]
fn a_rejection_is_read_back_for_its_proposal_and_no_other() {
    let world = World::new();
    let authority = world.authority();
    let clock = FixedClock(NOW_MS);
    let cancel = CancellationToken::new();
    let deployment = Rule;
    let scope = scope(&deployment, &cancel);
    let admitted = admit(&authority, &clock, &scope);
    let writer = ObjectWriter::new(&world.clone).unwrap();
    let reader = ObjectReader::new(&world.clone).unwrap();
    let candidate = world.candidate(&writer, "the retained answer");
    let head = block(authority.read(&cancel)).unwrap().unwrap();
    match block(retain_under(
        &authority,
        &scope,
        &clock,
        &admitted.lease,
        &head,
        &[candidate_output(&admitted, &writer, &candidate)],
    ))
    .unwrap()
    {
        Retention::Retained(_) => {}
        Retention::Conflict { .. } => panic!("the candidate races nothing"),
    }
    let recorder = Recorder {
        authority: &authority,
        scope: &scope,
        clock: &clock,
        lease: &admitted.lease,
        writer: &writer,
        reader: &reader,
    };
    let asking = |ordinal: u64| Proposal {
        request: request_key(authority.work(), &[], &[]),
        source: InteractionSource {
            channel: "jira".to_string(),
            conversation: "ISP-A".to_string(),
        },
        question: Question {
            reference: format!("jira:ISP-A/comment/{ordinal}"),
            ordinal,
        },
        actors: vec![Decider::GitHubAuthor(DECIDER)],
        candidate: candidate.clone(),
        effect: effect_id(PROJECT, INVOCATION, EFFECT, "item-rejected"),
        payload: payload_hash(PAYLOAD),
        facts: vec![],
    };
    let head = || block(authority.read(&cancel)).unwrap().unwrap();
    let first = block(persist(&recorder, &head(), &asking(1))).unwrap();
    let second = block(persist(&recorder, &head(), &asking(3))).unwrap();
    let third = block(persist(&recorder, &head(), &asking(5))).unwrap();
    let fourth = block(persist(&recorder, &head(), &asking(7))).unwrap();
    let fifth = block(persist(&recorder, &head(), &asking(9))).unwrap();
    let reason = fiddle_runtime::core::Published::of(EARLY);
    block(refuse(&recorder, &first, "jira:ISP-A/comment/2", &reason)).unwrap();
    let read = |id| block(refused(&authority, &reader, &cancel, id));
    assert_eq!(
        read(first.id())
            .unwrap()
            .map(|reason| reason.as_str().to_string()),
        Some(EARLY.to_string()),
        "a rejected proposal reads back its reason"
    );
    assert_eq!(
        read(second.id())
            .map(|reason| reason.map(|reason| reason.as_str().to_string()))
            .map_err(|error| error.to_string()),
        Ok(None),
        "a rejection of one proposal says nothing about another"
    );

    let template = head()
        .record()
        .outputs
        .iter()
        .find(|output| output.key.node.as_str() == format!("{REJECTED_NODE}/{}", first.id()))
        .unwrap()
        .clone();
    let keyed = |proposal: Digest| Digest::of_fields("decision.rejected", &[&proposal.0]);
    let forge = |at: Digest, input: Digest, schema: &str, names: Digest| {
        let document = writer
            .blob(
                ArtifactKind::Evidence,
                json!({
                    "schema": schema,
                    "proposal": names,
                    "reference": "jira:ISP-A/comment/10",
                    "reason": EARLY,
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        let forged = OutputBinding {
            key: NodeKey {
                node: NodeId::parse(&format!("{REJECTED_NODE}/{at}")).unwrap(),
                input,
                ..template.key.clone()
            },
            artifacts: vec![candidate.clone(), document],
            ..template.clone()
        };
        retain_forged(&authority, &scope, &clock, &admitted, &head(), forged);
    };
    let current = "fiddle.decision.rejected.v1";

    forge(second.id(), keyed(second.id()), current, first.id());
    assert_eq!(
        state(read(second.id())),
        "diverged",
        "a rejection that names another proposal is refused, not read as this one's"
    );

    forge(
        third.id(),
        keyed(third.id()),
        "fiddle.decision.rejected.v0",
        third.id(),
    );
    assert_eq!(
        state(read(third.id())),
        "diverged",
        "a rejection in another schema is refused, not read"
    );

    forge(
        fourth.id(),
        Digest::of_fields("test.rejected", &[&fourth.id().0]),
        current,
        fourth.id(),
    );
    assert_eq!(
        state(read(fourth.id())),
        "diverged",
        "a rejection retained under another key is refused, not read"
    );

    block(refuse(&recorder, &fifth, "jira:ISP-A/comment/10", &reason)).unwrap();
    forge(
        fifth.id(),
        Digest::of_fields("test.rejected", &[&fifth.id().0]),
        current,
        fifth.id(),
    );
    assert_eq!(
        state(read(fifth.id())),
        "answered_twice:2",
        "a proposal rejected twice is refused, not read from the first rejection found"
    );

    let stopped = CancellationToken::new();
    stopped.cancel();
    assert_eq!(
        state(block(refused(&authority, &reader, &stopped, first.id()))),
        "interrupted",
        "a cancelled read of a rejection is reported as cancelled"
    );

    let plain = world.clone.parent().unwrap().join("elsewhere");
    git(
        world.clone.parent().unwrap(),
        &["init", "-q", "-b", "main", path(&plain)],
    );
    let elsewhere = ObjectReader::new(&plain).unwrap();
    match block(refused(&authority, &elsewhere, &cancel, first.id())) {
        Err(ApprovalError::Unread { proposal, .. }) => assert_eq!(
            proposal,
            first.id(),
            "a rejection whose document cannot be read names the proposal it rejects, not its \
             own key"
        ),
        other => panic!(
            "a rejection whose document cannot be read is refused: {}",
            state(other)
        ),
    }
}

struct Keeper {
    asked: Mutex<Vec<String>>,
    open: Mutex<Option<(fiddle_runtime::core::decision::DecisionBinding, Question)>>,
    written: Mutex<u64>,
    replies: Mutex<Vec<Response>>,
    requirements: &'static str,
    answer: &'static str,
    interpreted: Mutex<usize>,
    closed: Mutex<Vec<String>>,
    forged: Mutex<Option<Decision>>,
    fails: Option<&'static str>,
    calls: Mutex<usize>,
    reuses_any: bool,
    gone: Mutex<bool>,
}

impl Keeper {
    fn answering(answer: &'static str) -> Keeper {
        Keeper {
            asked: Mutex::new(vec![]),
            open: Mutex::new(None),
            written: Mutex::new(0),
            replies: Mutex::new(vec![]),
            requirements: REQUIREMENTS,
            answer,
            interpreted: Mutex::new(0),
            closed: Mutex::new(vec![]),
            forged: Mutex::new(None),
            fails: None,
            calls: Mutex::new(0),
            reuses_any: false,
            gone: Mutex::new(false),
        }
    }

    fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }

    fn next(&self) -> u64 {
        let mut written = self.written.lock().unwrap();
        *written += 1;
        *written
    }

    fn reply(&self, author: Decider, body: &str) {
        let ordinal = self.next();
        self.replies.lock().unwrap().push(Response {
            source: self.source(),
            ordinal,
            reference: format!("jira:ISP-A/comment/{ordinal}"),
            author,
            body: body.to_string(),
        });
    }

    fn revised(&self, requirements: &'static str) -> Keeper {
        Keeper {
            asked: Mutex::new(vec![]),
            open: Mutex::new(self.open.lock().unwrap().clone()),
            written: Mutex::new(*self.written.lock().unwrap()),
            replies: Mutex::new(self.replies.lock().unwrap().iter().map(copied).collect()),
            requirements,
            ..Keeper::answering(self.answer)
        }
    }

    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    fn interpreted(&self) -> usize {
        *self.interpreted.lock().unwrap()
    }

    fn closed(&self) -> Vec<String> {
        self.closed.lock().unwrap().clone()
    }
}

#[async_trait::async_trait(?Send)]
impl Gatekeeper for Keeper {
    fn source(&self) -> InteractionSource {
        InteractionSource {
            channel: "jira".to_string(),
            conversation: "ISP-A".to_string(),
        }
    }

    fn actors(&self) -> Vec<Decider> {
        vec![Decider::GitHubAuthor(DECIDER)]
    }

    fn requirements(&self) -> &str {
        self.requirements
    }

    fn directions(&self) -> &[Direction] {
        &[]
    }

    async fn ask_or_reuse(
        &self,
        binding: &fiddle_runtime::core::decision::DecisionBinding,
        _cancel: &CancellationToken,
    ) -> Result<Question, String> {
        *self.calls.lock().unwrap() += 1;
        if self.fails == Some("ask") {
            return Err("the ticket refused the comment".to_string());
        }
        if let Some((asked, question)) = self.open.lock().unwrap().as_ref() {
            if asked == binding || self.reuses_any {
                return Ok(question.clone());
            }
        }
        let ordinal = self.next();
        self.asked.lock().unwrap().push(binding.effect.0.clone());
        let question = Question {
            reference: format!("jira:ISP-A/comment/{ordinal}"),
            ordinal,
        };
        *self.open.lock().unwrap() = Some((binding.clone(), question.clone()));
        Ok(question)
    }

    async fn responses(
        &self,
        _question: &Question,
        _cancel: &CancellationToken,
    ) -> Result<Option<Vec<Response>>, String> {
        if self.fails == Some("read") {
            return Err("the ticket could not be read".to_string());
        }
        if std::mem::take(&mut *self.gone.lock().unwrap()) {
            *self.open.lock().unwrap() = None;
            return Ok(None);
        }
        Ok(Some(
            self.replies.lock().unwrap().iter().map(copied).collect(),
        ))
    }

    async fn decide(
        &self,
        pending: &Pending,
        current: &Current<'_>,
        responses: &[Response],
        recorder: &Recorder<'_>,
    ) -> Result<Decision, ApprovalError> {
        if let Some(forged) = self.forged.lock().unwrap().take() {
            return Ok(forged);
        }
        let model = MockCompletionModel::new([MockTurn::text(self.answer)]);
        let spend = SpendHook::bounded_by(None);
        let bounds = InterpretationBounds {
            max_reply_bytes: 4_096,
            max_tokens: 256,
            deadline: Duration::from_secs(30),
        };
        let decided = decide(
            pending,
            current,
            responses,
            Interpreter {
                model: model.clone(),
                question: QUESTION,
                bounds: &bounds,
                spend: &spend,
            },
            recorder,
        )
        .await;
        *self.interpreted.lock().unwrap() += model.request_count();
        decided
    }

    async fn close(
        &self,
        question: &Question,
        closing: &Closing,
        _cancel: &CancellationToken,
    ) -> Result<(), String> {
        if self.fails == Some("close") {
            return Err("the ticket refused the closing note".to_string());
        }
        let said = match closing {
            Closing::Approved => "approved".to_string(),
            Closing::Rejected(reason) => reason.as_str().to_string(),
        };
        self.closed
            .lock()
            .unwrap()
            .push(format!("{}: {said}", question.reference));
        Ok(())
    }
}

fn gating<T>(run: impl FnOnce(&Recorder<'_>, &ArtifactRef) -> T) -> T {
    let world = World::new();
    let authority = world.authority();
    let clock = FixedClock(NOW_MS);
    let cancel = CancellationToken::new();
    let deployment = Rule;
    let scope = scope(&deployment, &cancel);
    let admitted = admit(&authority, &clock, &scope);
    let writer = ObjectWriter::new(&world.clone).unwrap();
    let reader = ObjectReader::new(&world.clone).unwrap();
    let candidate = world.candidate(&writer, "the retained answer");
    let head = block(authority.read(&cancel)).unwrap().unwrap();
    match block(retain_under(
        &authority,
        &scope,
        &clock,
        &admitted.lease,
        &head,
        &[candidate_output(&admitted, &writer, &candidate)],
    ))
    .unwrap()
    {
        Retention::Retained(_) => {}
        Retention::Conflict { .. } => panic!("the candidate races nothing"),
    }
    let recorder = Recorder {
        authority: &authority,
        scope: &scope,
        clock: &clock,
        lease: &admitted.lease,
        writer: &writer,
        reader: &reader,
    };
    run(&recorder, &candidate)
}

fn gated<'g>(candidate: &'g ArtifactRef, kind: &'g EffectName, resource: &'g str) -> Gated<'g> {
    Gated {
        candidate,
        kind,
        resource,
        payload: PAYLOAD,
        facts: &[],
    }
}

fn passed(result: Result<Passed, GateError>) -> String {
    match result {
        Ok(Passed::Approved(_)) => "approved".to_string(),
        Ok(Passed::Awaiting(_)) => "awaiting".to_string(),
        Ok(Passed::Rejected(reason)) => format!("rejected: {}", reason.as_str()),
        Err(GateError::Unasked(_)) => "unasked".to_string(),
        Err(GateError::Unread(_)) => "unread".to_string(),
        Err(GateError::Unrecorded(_)) => "unrecorded".to_string(),
        Err(GateError::Unclosed(_)) => "unclosed".to_string(),
        Err(GateError::Approval(error)) => format!("approval: {}", state::<()>(Err(error))),
    }
}

const APPROVE: &str = r#"{"decision":"approve","redirect":null,"evidence":"approve"}"#;

const REJECT: &str =
    r#"{"decision":"reject","redirect":null,"evidence":"not before the release freeze"}"#;

#[test]
fn the_gate_asks_once_and_waits_without_asking_again() {
    let keeper = Keeper::answering(APPROVE);
    let kind = EffectName::parse(EFFECT).unwrap();
    let passes = gating(|recorder, candidate| {
        let gate = gated(candidate, &kind, "item-gated");
        [
            passed(block(pass(&keeper, recorder, &gate))),
            passed(block(pass(&keeper, recorder, &gate))),
        ]
    });
    assert_eq!(
        (passes, keeper.calls(), keeper.asked(), keeper.interpreted()),
        (["awaiting".to_string(), "awaiting".to_string()], 1, 1, 0),
        "the first pass asks and waits, the second finds the kept proposal and waits without \
         asking, and the question is asked once"
    );
}

#[test]
fn an_entitled_approval_passes_and_a_rejection_is_kept_and_closed() {
    let outcome = |answer: &'static str, reply: &str| {
        let keeper = Keeper::answering(answer);
        let kind = EffectName::parse(EFFECT).unwrap();
        let passes = gating(|recorder, candidate| {
            let gate = gated(candidate, &kind, "item-answered");
            let asked = passed(block(pass(&keeper, recorder, &gate)));
            keeper.reply(Decider::GitHubAuthor(DECIDER), reply);
            let answered = passed(block(pass(&keeper, recorder, &gate)));
            let again = passed(block(pass(&keeper, recorder, &gate)));
            [asked, answered, again]
        });
        json!({
            "passes": passes,
            "asked": keeper.asked(),
            "interpreted": keeper.interpreted(),
            "closed": keeper.closed(),
        })
    };
    assert_eq!(
        outcome(APPROVE, "approve"),
        json!({
            "passes": ["awaiting", "approved", "approved"],
            "asked": 1,
            "interpreted": 1,
            "closed": ["jira:ISP-A/comment/1: approved", "jira:ISP-A/comment/1: approved"],
        }),
        "an entitled approval passes the gate, asked once, a rerun reads it from the record \
         without the model, and each approved pass closes the question"
    );
    assert_eq!(
        outcome(REJECT, EARLY),
        json!({
            "passes": ["awaiting", format!("rejected: {EARLY}"), format!("rejected: {EARLY}")],
            "asked": 1,
            "interpreted": 1,
            "closed": [
                format!("jira:ISP-A/comment/1: {EARLY}"),
                format!("jira:ISP-A/comment/1: {EARLY}"),
            ],
        }),
        "a rejection is kept, so the next pass is rejected from the record without the model, \
         and each rejected pass closes the question"
    );
}

#[test]
fn a_keeper_that_cannot_ask_read_or_close_refuses_and_never_waits() {
    let kind = EffectName::parse(EFFECT).unwrap();
    let failing = |fails: &'static str, answer: &'static str| {
        let keeper = Keeper {
            fails: Some(fails),
            ..Keeper::answering(answer)
        };
        gating(|recorder, candidate| {
            let gate = gated(candidate, &kind, "item-failing");
            let first = passed(block(pass(&keeper, recorder, &gate)));
            keeper.reply(Decider::GitHubAuthor(DECIDER), EARLY);
            let second = passed(block(pass(&keeper, recorder, &gate)));
            [first, second]
        })
    };
    assert_eq!(
        json!({
            "ask": failing("ask", APPROVE),
            "read": failing("read", APPROVE),
            "close": failing("close", REJECT),
        }),
        json!({
            "ask": ["unasked", "unasked"],
            "read": ["awaiting", "unread"],
            "close": ["awaiting", "unclosed"],
        }),
        "a keeper that fails returns the failure, never a wait"
    );
}

#[test]
fn a_question_whose_proposal_was_not_kept_is_reused_not_asked_again() {
    let keeper = Keeper::answering(APPROVE);
    let kind = EffectName::parse(EFFECT).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let unwritable = ObjectWriter::new(elsewhere.path()).unwrap();
    let passes = gating(|recorder, candidate| {
        let gate = gated(candidate, &kind, "item-unkept");
        let unkept = Recorder {
            authority: recorder.authority,
            scope: recorder.scope,
            clock: recorder.clock,
            lease: recorder.lease,
            writer: &unwritable,
            reader: recorder.reader,
        };
        let lost = passed(block(pass(&keeper, &unkept, &gate)));
        let kept = passed(block(pass(&keeper, recorder, &gate)));
        let waited = passed(block(pass(&keeper, recorder, &gate)));
        [lost, kept, waited]
    });
    assert_eq!(
        (passes, keeper.asked()),
        (
            [
                "approval: unwritten".to_string(),
                "awaiting".to_string(),
                "awaiting".to_string()
            ],
            1
        ),
        "a question asked and then not kept is found again on the ticket, so it is asked once"
    );
}

#[test]
fn an_answer_for_another_proposal_is_refused_and_not_kept() {
    let kind = EffectName::parse(EFFECT).unwrap();
    let foreign = gating(|recorder, candidate| {
        let keeper = Keeper::answering(APPROVE);
        let gate = gated(candidate, &kind, "item-elsewhere");
        block(pass(&keeper, recorder, &gate)).unwrap();
        keeper.reply(Decider::GitHubAuthor(DECIDER), "approve");
        let pending = block(held(
            recorder.authority,
            recorder.reader,
            recorder.scope.cancel,
            candidate,
            &effect_id(PROJECT, INVOCATION, EFFECT, "item-elsewhere"),
            &payload_hash(PAYLOAD),
        ))
        .unwrap()
        .unwrap();
        let replies = keeper
            .replies
            .lock()
            .unwrap()
            .iter()
            .map(copied)
            .collect::<Vec<_>>();
        let effect = pending.proposal().effect.clone();
        let payload = pending.proposal().payload.clone();
        let actors = keeper.actors();
        let current = Current {
            requirements: REQUIREMENTS,
            directions: &[],
            selected: &[],
            candidate,
            effect: &effect,
            payload: &payload,
            facts: &[],
            actors: &actors,
        };
        block(keeper.decide(&pending, &current, &replies, recorder)).unwrap()
    });
    let keeper = Keeper::answering(APPROVE);
    *keeper.forged.lock().unwrap() = Some(foreign);
    let passes = gating(|recorder, candidate| {
        let gate = gated(candidate, &kind, "item-foreign");
        let asked = passed(block(pass(&keeper, recorder, &gate)));
        keeper.reply(Decider::GitHubAuthor(DECIDER), "approve");
        let forged = passed(block(pass(&keeper, recorder, &gate)));
        let honest = passed(block(pass(&keeper, recorder, &gate)));
        [asked, forged, honest]
    });
    assert_eq!(
        passes,
        [
            "awaiting".to_string(),
            "approval: diverged".to_string(),
            "approved".to_string()
        ],
        "an approval of another proposal is refused and kept nowhere, and the proposal's own \
         answer still approves it"
    );
}

#[test]
fn a_proposal_whose_request_changed_is_asked_again() {
    let kind = EffectName::parse(EFFECT).unwrap();
    let first = Keeper::answering(APPROVE);
    let (passes, revised) = gating(|recorder, candidate| {
        let gate = gated(candidate, &kind, "item-revised");
        let asked = passed(block(pass(&first, recorder, &gate)));
        first.reply(Decider::GitHubAuthor(DECIDER), "approve");
        let revised = first.revised("answer the revised brief");
        let changed = passed(block(pass(&revised, recorder, &gate)));
        let waited = passed(block(pass(&revised, recorder, &gate)));
        revised.reply(Decider::GitHubAuthor(DECIDER), "approve");
        let approved = passed(block(pass(&revised, recorder, &gate)));
        ([asked, changed, waited, approved], revised)
    });
    assert_eq!(
        json!({
            "passes": passes,
            "asked_first": first.asked(),
            "asked_again": revised.asked(),
            "interpreted": revised.interpreted(),
        }),
        json!({
            "passes": ["awaiting", "awaiting", "awaiting", "approved"],
            "asked_first": 1,
            "asked_again": 1,
            "interpreted": 1,
        }),
        "an answer to a proposal whose request changed is not read by the model, asks once more \
         about the proposal as it is now, and that answer approves it"
    );
}

#[test]
fn an_approval_kept_for_a_proposal_survives_a_later_change_of_its_request() {
    let kind = EffectName::parse(EFFECT).unwrap();
    let first = Keeper::answering(APPROVE);
    let (passes, revised) = gating(|recorder, candidate| {
        let gate = gated(candidate, &kind, "item-kept");
        let asked = passed(block(pass(&first, recorder, &gate)));
        first.reply(Decider::GitHubAuthor(DECIDER), "approve");
        let approved = passed(block(pass(&first, recorder, &gate)));
        let revised = first.revised("answer the revised brief");
        let kept = passed(block(pass(&revised, recorder, &gate)));
        ([asked, approved, kept], revised)
    });
    assert_eq!(
        json!({
            "passes": passes,
            "asked": first.asked() + revised.asked(),
            "interpreted": first.interpreted() + revised.interpreted(),
        }),
        json!({
            "passes": ["awaiting", "approved", "approved"],
            "asked": 1,
            "interpreted": 1,
        }),
        "a kept approval binds the candidate, effect and payload it approved, so a request \
         change after the approval still approves without asking or reading again"
    );
}

#[test]
fn a_rejection_decided_for_another_proposal_is_refused_and_not_kept() {
    let kind = EffectName::parse(EFFECT).unwrap();
    let foreign = gating(|recorder, candidate| {
        let keeper = Keeper::answering(REJECT);
        let gate = gated(candidate, &kind, "item-elsewhere");
        block(pass(&keeper, recorder, &gate)).unwrap();
        keeper.reply(Decider::GitHubAuthor(DECIDER), EARLY);
        let pending = block(held(
            recorder.authority,
            recorder.reader,
            recorder.scope.cancel,
            candidate,
            &effect_id(PROJECT, INVOCATION, EFFECT, "item-elsewhere"),
            &payload_hash(PAYLOAD),
        ))
        .unwrap()
        .unwrap();
        let replies = keeper
            .replies
            .lock()
            .unwrap()
            .iter()
            .map(copied)
            .collect::<Vec<_>>();
        let effect = pending.proposal().effect.clone();
        let payload = pending.proposal().payload.clone();
        let actors = keeper.actors();
        let current = Current {
            requirements: REQUIREMENTS,
            directions: &[],
            selected: &[],
            candidate,
            effect: &effect,
            payload: &payload,
            facts: &[],
            actors: &actors,
        };
        block(keeper.decide(&pending, &current, &replies, recorder)).unwrap()
    });
    let keeper = Keeper::answering(REJECT);
    *keeper.forged.lock().unwrap() = Some(foreign);
    let passes = gating(|recorder, candidate| {
        let gate = gated(candidate, &kind, "item-foreign");
        let asked = passed(block(pass(&keeper, recorder, &gate)));
        keeper.reply(Decider::GitHubAuthor(DECIDER), EARLY);
        let forged = passed(block(pass(&keeper, recorder, &gate)));
        let honest = passed(block(pass(&keeper, recorder, &gate)));
        [asked, forged, honest]
    });
    assert_eq!(
        (passes, keeper.closed().len()),
        (
            [
                "awaiting".to_string(),
                "approval: diverged".to_string(),
                format!("rejected: {EARLY}")
            ],
            1
        ),
        "a rejection of another proposal is refused and kept nowhere, and the proposal's own \
         answer still rejects it and closes its question once"
    );
}

#[test]
fn a_changed_proposal_asked_again_with_its_old_question_is_refused() {
    let kind = EffectName::parse(EFFECT).unwrap();
    let first = Keeper::answering(APPROVE);
    let passes = gating(|recorder, candidate| {
        let gate = gated(candidate, &kind, "item-reused");
        let asked = passed(block(pass(&first, recorder, &gate)));
        first.reply(Decider::GitHubAuthor(DECIDER), "approve");
        let careless = Keeper {
            reuses_any: true,
            ..first.revised("answer the revised brief")
        };
        let changed = passed(block(pass(&careless, recorder, &gate)));
        [asked, changed]
    });
    assert_eq!(
        passes,
        ["awaiting".to_string(), "unasked".to_string()],
        "a keeper that hands back the question already answered for the old proposal is refused, \
         so an old answer never reads as an answer to the changed proposal"
    );
}

#[test]
fn a_question_that_is_no_longer_open_is_asked_again() {
    let kind = EffectName::parse(EFFECT).unwrap();
    let keeper = Keeper::answering(APPROVE);
    let passes = gating(|recorder, candidate| {
        let gate = gated(candidate, &kind, "item-gone");
        let asked = passed(block(pass(&keeper, recorder, &gate)));
        *keeper.gone.lock().unwrap() = true;
        let gone = passed(block(pass(&keeper, recorder, &gate)));
        keeper.reply(Decider::GitHubAuthor(DECIDER), "approve");
        let approved = passed(block(pass(&keeper, recorder, &gate)));
        [asked, gone, approved]
    });
    assert_eq!(
        (passes, keeper.asked()),
        (
            [
                "awaiting".to_string(),
                "awaiting".to_string(),
                "approved".to_string()
            ],
            2
        ),
        "a question that is closed or gone before it is answered is asked again, and the answer \
         to the new question approves"
    );
}
