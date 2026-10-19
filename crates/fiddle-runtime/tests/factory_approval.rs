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
    decide, pending, persist, ApprovalError, Current, Decision, InteractionSource, Interpreter,
    Outcome, Pending, Proposal, Response, Stale, Suspension, DECISION_NODE,
};
use fiddle_runtime::factory::effect_delivery::{
    ByValue, Converged, ConvergentAdapter, DeliveryClass, DeliveryDescriptor, DeliveryEffects,
    DeliveryError, DeliveryExecutor, DeliveryProposal, DeliveryRequest, DestinationError, Fault,
    Grant, StepAuthority,
};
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
            "redirect-retry": "invalidated:request",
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
        json!({"valid-approve": "suspended:unclear", "unclear": "suspended:unclear"}),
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
        })
    );
}

struct Scenario {
    response: Response,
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
    let from = |source: &InteractionSource, author: u64, body: &str| Response {
        source: source.clone(),
        reference: format!("comment-{name}"),
        author: Decider::GitHubAuthor(author),
        body: body.to_string(),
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
            other => panic!("`{other}` is not a response this exercise can send"),
        };
        order.push(name);
        if name == "redirect" {
            order.push("redirect-retry");
        }
    }

    let mut outcomes = serde_json::Map::new();
    let mut applied = serde_json::Map::new();
    let mut interpreted = serde_json::Map::new();
    let mut declined = serde_json::Map::new();
    let mut deliveries = serde_json::Map::new();
    let mut redirects: BTreeMap<&str, (RequestKey, RequestKey, Direction)> = BTreeMap::new();
    let mut unclear_pending: Option<(Pending, bool)> = None;
    let mut readings = 0u64;

    for name in &order {
        let scenario = scenario(name, &source);
        let resource = match *name {
            "redirect-retry" => "item-redirect".to_string(),
            other => format!("item-{other}"),
        };
        let asked_request = request_key(authority.work(), &[], &[]);
        let proposal = Proposal {
            request: asked_request,
            source: source.clone(),
            actors: actors.clone(),
            candidate: selected.clone(),
            effect: effect_id(PROJECT, INVOCATION, EFFECT, &resource),
            payload: payload_hash(PAYLOAD),
            facts: vec![fact.clone()],
        };
        let persisted = match *name {
            "redirect-retry" => pending(&authority, &reader, &cancel, proposal.id()),
            _ => {
                let head = block(authority.read(&cancel)).unwrap().unwrap();
                let persisted = block(persist(
                    &authority,
                    &scope,
                    &clock,
                    &admitted.lease,
                    &head,
                    &writer,
                    &proposal,
                ))
                .unwrap_or_else(|error| panic!("{name}: the proposal was not persisted: {error}"));
                channel.ask(&source, persisted.id());
                pending(&authority, &reader, &cancel, persisted.id())
            }
        };
        let persisted = block(persisted).unwrap_or_else(|error| {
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
            _ => proposal.effect.clone(),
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
        let responses = channel.read(scenario.response);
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
        ))
        .unwrap_or_else(|error| panic!("{name}: the decision was refused: {error}"));
        let calls = model.requests().len() as u64;
        readings += calls;

        let delivery = DeliveryProposal {
            effect: EffectName::parse(EFFECT).unwrap(),
            resource: resource.clone(),
            payload: current_payload_text.to_string(),
            epoch: admitted.lease.epoch(),
            precondition: None,
        };
        let approval = match &decision.outcome {
            Outcome::Approved(approval) => Some(approval.decision()),
            _ => None,
        };
        let before = destination.applied(&resource);
        let delivered = block(executor.converge(
            &DeliveryRequest {
                lease: &admitted.lease,
                step: &step,
                proposal: &delivery,
                decision: approval,
            },
            &adapter,
        ));
        let after = destination.applied(&resource);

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
        if *name == "unclear" {
            let still = block(pending(&authority, &reader, &cancel, persisted.id()));
            unclear_pending = Some((persisted.clone(), still.is_ok_and(|held| held == persisted)));
        }

        outcomes.insert(name.to_string(), json!(spelled(&decision)));
        applied.insert(name.to_string(), json!(after - before));
        interpreted.insert(name.to_string(), json!(calls));
        declined.insert(
            name.to_string(),
            json!(decision
                .declined
                .iter()
                .map(|reply| reason_name(reply.reason))
                .collect::<Vec<_>>()),
        );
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
        "outcomes": outcomes,
        "applied": applied,
        "interpreted": interpreted,
        "declined": declined,
        "deliveries": deliveries,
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
        .filter(|output| output.key.node.as_str() != DECISION_NODE)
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
}

impl Channel {
    fn ask(&self, source: &InteractionSource, proposal: Digest) {
        self.asked.lock().unwrap().push(format!(
            "{}:{} {proposal}",
            source.channel, source.conversation
        ));
    }

    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    fn read(&self, response: Response) -> Vec<Response> {
        vec![response]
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
        let record_ref = format!("refs/heads/{NAMESPACE}/{}", self.work.as_str());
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
        block(persist(
            &authority,
            &scope,
            clock,
            &admitted.lease,
            observed,
            writer,
            proposal,
        ))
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
        Err(ApprovalError::Identity(_)) => "identity".to_string(),
        Err(ApprovalError::Unwritten { .. }) => "unwritten".to_string(),
        Err(ApprovalError::Unretained { .. }) => "unretained".to_string(),
        Err(ApprovalError::Conflict { .. }) => "conflict".to_string(),
        Err(ApprovalError::NotPending { count, .. }) => format!("not_pending:{count}"),
        Err(ApprovalError::Unread { .. }) => "unread".to_string(),
        Err(ApprovalError::Diverged { .. }) => "diverged".to_string(),
    }
}
