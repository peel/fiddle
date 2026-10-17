use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use fiddle_runtime::core::{NodeId, ProducerProfile};
use fiddle_runtime::factory::plan::{
    branch, fan_out, repeat, schema_of, step, Construct, Flow, NodeDescriptor, Payload, Plan,
    PlanError, PureStep, StepFailure,
};
use fiddle_runtime::factory::registry::ContractRequirements;
use fiddle_runtime::factory::schema::{canonical_elements, canonical_schema};
use fiddle_runtime::factory::validate::{
    preflight, ContractDigest, EdgeKind, PreflightError, Validated,
};
use serde_json::{json, Value};

const TRACKER_FACT: &str = "tracker.issue";
const ACCEPTANCE: &str = "the draft answers every point of the brief";

thread_local! {
    static PREDICATE_CALLS: Cell<usize> = const { Cell::new(0) };
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Brief {
    topic: String,
    points: Vec<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[schemars(description = "A ticket carries the same request as a brief, under another Rust name.")]
struct Ticket {
    #[schemars(description = "The points the draft covers.")]
    points: Vec<String>,
    #[schemars(description = "The subject of the draft.")]
    topic: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Draft {
    text: String,
    rounds: u32,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Note {
    claim: String,
    holds: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Tally {
    held: u32,
    failed: u32,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Verdict {
    accepted: bool,
    held: u32,
}

#[derive(Clone)]
struct FakeModel {
    requests: Arc<AtomicUsize>,
    profile: ProducerProfile,
}

impl FakeModel {
    fn new(model: &str) -> FakeModel {
        FakeModel {
            requests: Arc::new(AtomicUsize::new(0)),
            profile: profile(model),
        }
    }

    fn sharing(&self, model: &str) -> FakeModel {
        FakeModel {
            requests: Arc::clone(&self.requests),
            profile: profile(model),
        }
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

fn profile(model: &str) -> ProducerProfile {
    ProducerProfile {
        model: model.to_string(),
        reasoning: "high".to_string(),
        prompt: "draft the answer".to_string(),
        tools: vec!["read".to_string()],
        guides: vec!["style".to_string()],
        context_policy: "brief-only".to_string(),
        feedback: "per-round".to_string(),
    }
}

fn requirements(facts: &[&str], acceptance: &str) -> ContractRequirements {
    ContractRequirements {
        facts: facts.iter().map(|fact| fact.to_string()).collect(),
        authority: vec![],
        resources: vec![],
        acceptance: acceptance.to_string(),
    }
}

struct ModelStep<I> {
    model: FakeModel,
    read: fn(I) -> String,
    acceptance: &'static str,
}

impl<I: Payload + Sync> PureStep for ModelStep<I> {
    type Input = I;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements(&[TRACKER_FACT], self.acceptance)
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(self.model.profile.clone())
    }

    fn run(&self, input: I) -> Result<Draft, StepFailure> {
        self.model.requests.fetch_add(1, Ordering::SeqCst);
        Ok(Draft {
            text: (self.read)(input),
            rounds: 0,
        })
    }
}

struct Pure<I, O> {
    acceptance: &'static str,
    apply: fn(I) -> O,
}

impl<I: Payload + Sync, O: Payload + Sync> PureStep for Pure<I, O> {
    type Input = I;
    type Output = O;

    fn requirements(&self) -> ContractRequirements {
        requirements(&[], self.acceptance)
    }

    fn run(&self, input: I) -> Result<O, StepFailure> {
        Ok((self.apply)(input))
    }
}

fn pure<I, O>(acceptance: &'static str, apply: fn(I) -> O) -> Pure<I, O> {
    Pure { acceptance, apply }
}

fn read_brief(brief: Brief) -> String {
    format!("{} {}", brief.topic, brief.points.join(" "))
}

fn read_ticket(ticket: Ticket) -> String {
    format!("{} {}", ticket.topic, ticket.points.join(" "))
}

fn revise(draft: Draft) -> Draft {
    Draft {
        text: draft.text,
        rounds: draft.rounds + 1,
    }
}

fn revised(draft: &Draft) -> bool {
    draft.rounds >= 1
}

fn claims(draft: Draft) -> Vec<String> {
    draft.text.split_whitespace().map(str::to_string).collect()
}

fn check(claim: String) -> Note {
    Note {
        holds: !claim.is_empty(),
        claim,
    }
}

fn tally(notes: Vec<Note>) -> Tally {
    let held = notes.iter().filter(|note| note.holds).count() as u32;
    Tally {
        held,
        failed: notes.len() as u32 - held,
    }
}

fn passing(tally: &Tally) -> bool {
    PREDICATE_CALLS.with(|calls| calls.set(calls.get() + 1));
    tally.failed == 0
}

fn accept(tally: Tally) -> Verdict {
    Verdict {
        accepted: true,
        held: tally.held,
    }
}

fn reject(tally: Tally) -> Verdict {
    Verdict {
        accepted: false,
        held: tally.held,
    }
}

fn review<I: Payload + Sync>(
    model: &FakeModel,
    read: fn(I) -> String,
    acceptance: &'static str,
) -> Result<Flow<I, Verdict>, PlanError> {
    review_split_at(model, read, acceptance, "split")
}

fn review_split_at<I: Payload + Sync>(
    model: &FakeModel,
    read: fn(I) -> String,
    acceptance: &'static str,
    split_at: &str,
) -> Result<Flow<I, Verdict>, PlanError> {
    let draft = step(
        "draft",
        ModelStep {
            model: model.clone(),
            read,
            acceptance,
        },
    )?;
    let polish = repeat(
        "polish",
        2,
        step("revise", pure("the draft is revised once", revise))?,
        revised,
    )?;
    let split = step(split_at, pure("the draft is split into claims", claims))?;
    let lanes = fan_out(
        "lanes",
        3,
        step("check", pure("a claim is checked", check))?,
    )?
    .join("tally", pure("the notes are tallied", tally))?;
    let route = branch(
        "route",
        passing,
        step("accept", pure("a clean tally is accepted", accept))?,
        step("reject", pure("a failed tally is rejected", reject))?,
    )?;
    draft
        .sequence(polish)?
        .sequence(split)?
        .sequence(lanes)?
        .sequence(route)
}

fn brief() -> Brief {
    Brief {
        topic: "ship".to_string(),
        points: vec!["fast".to_string(), "safe".to_string()],
    }
}

fn ticket() -> Ticket {
    Ticket {
        points: vec!["fast".to_string(), "safe".to_string()],
        topic: "ship".to_string(),
    }
}

fn reviewed(model: &FakeModel, acceptance: &'static str) -> Plan<Verdict> {
    Plan::new(brief(), review(model, read_brief, acceptance).unwrap())
}

fn bound_facts() -> BTreeSet<String> {
    BTreeSet::from([TRACKER_FACT.to_string()])
}

fn paths(nodes: &[NodeDescriptor]) -> Vec<String> {
    nodes
        .iter()
        .map(|node| node.path.as_str().to_string())
        .collect()
}

fn node<'a>(nodes: &'a mut [NodeDescriptor], path: &str) -> &'a mut NodeDescriptor {
    nodes
        .iter_mut()
        .find(|node| node.path.as_str() == path)
        .unwrap_or_else(|| panic!("the fixture plan has no node `{path}`"))
}

fn id(path: &str) -> NodeId {
    NodeId::parse(path).unwrap()
}

fn validated<T: Payload>(plan: &Plan<T>) -> Validated {
    plan.preflight(&bound_facts()).unwrap()
}

fn contract<T: Payload>(plan: &Plan<T>) -> ContractDigest {
    validated(plan).contract
}

fn definitions(nodes: &[NodeDescriptor]) -> Vec<String> {
    nodes
        .iter()
        .map(|node| node.definition.0.to_string())
        .collect()
}

fn checked(plan: &Plan<Verdict>, nodes: &[NodeDescriptor]) -> Result<Validated, PreflightError> {
    preflight(plan.input_schema(), nodes, &bound_facts())
}

fn refusal(case: &str, model: &FakeModel, base: &Plan<Verdict>) -> Value {
    let mut nodes = base.nodes().to_vec();
    let (outcome, refused, corrected) = match case {
        "duplicate-node" => {
            let duplicated = step(
                "draft",
                ModelStep {
                    model: model.clone(),
                    read: read_brief,
                    acceptance: ACCEPTANCE,
                },
            )
            .and_then(|flow| flow.then("draft", pure("the draft is revised once", revise)))
            .map(|flow| Plan::new(brief(), flow))
            .unwrap();
            let distinct = step(
                "draft",
                ModelStep {
                    model: model.clone(),
                    read: read_brief,
                    acceptance: ACCEPTANCE,
                },
            )
            .and_then(|flow| flow.then("revise", pure("the draft is revised once", revise)))
            .map(|flow| Plan::new(brief(), flow))
            .unwrap();
            let corrected = distinct.preflight(&bound_facts()).is_ok();
            let outcome = duplicated.run().map(|_| ()).map_err(|error| match error {
                PlanError::Preflight(refusal) => refusal,
                other => panic!("the duplicate plan failed outside preflight: {other}"),
            });
            let refused = matches!(
                &outcome,
                Err(PreflightError::DuplicatePath { path }) if path == "draft"
            );
            (outcome, refused, corrected)
        }
        "cycle" => {
            node(&mut nodes, "draft")
                .depends_on
                .push(id("route/then/accept"));
            let outcome = checked(base, &nodes).map(|_| ());
            let refused = matches!(
                &outcome,
                Err(PreflightError::Cycle { through, .. })
                    if through.iter().any(|path| path == "draft")
                        && through.iter().any(|path| path == "route/then/accept")
            );
            (outcome, refused, checked(base, base.nodes()).is_ok())
        }
        "unbounded-repeat" => {
            for descriptor in nodes.iter_mut() {
                for enclosure in descriptor.within.iter_mut() {
                    if let Construct::Repeat { bound, .. } = &mut enclosure.construct {
                        *bound = u32::MAX;
                    }
                }
            }
            let outcome = checked(base, &nodes).map(|_| ());
            let refused = matches!(
                &outcome,
                Err(PreflightError::Unbounded { path, at, bound, .. })
                    if path == "polish/0/revise" && at == "polish" && *bound == u32::MAX
            );
            (outcome, refused, checked(base, base.nodes()).is_ok())
        }
        "unsupported-edge" => {
            node(&mut nodes, "tally").input_schema = schema_of::<Vec<Draft>>();
            let outcome = checked(base, &nodes).map(|_| ());
            let refused = matches!(
                &outcome,
                Err(PreflightError::UnsupportedEdge { from, to, .. })
                    if from == "lanes/0/check" && to == "tally"
            );
            (outcome, refused, checked(base, base.nodes()).is_ok())
        }
        "missing-port" => {
            nodes.retain(|descriptor| descriptor.path.as_str() != "split");
            let outcome = checked(base, &nodes).map(|_| ());
            let refused = matches!(
                &outcome,
                Err(PreflightError::MissingPort { path, port })
                    if path == "lanes/0/check" && port == "split"
            );
            (outcome, refused, checked(base, base.nodes()).is_ok())
        }
        "missing-fact" => {
            let outcome = base.preflight(&BTreeSet::new()).map(|_| ());
            let refused = matches!(
                &outcome,
                Err(PreflightError::MissingFact { path, fact })
                    if path == "draft" && fact == TRACKER_FACT
            );
            (outcome, refused, base.preflight(&bound_facts()).is_ok())
        }
        other => panic!("no fixture builds the invalid case `{other}`"),
    };
    json!({
        "refused": refused,
        "corrected_accepted": corrected,
        "reason": outcome.err().map(|error| error.to_string()),
    })
}

fn exercise(input: Value) -> Value {
    let model = FakeModel::new("model-a");
    let base = reviewed(&model, ACCEPTANCE);

    let cases: Vec<&str> = input["invalid"]
        .as_array()
        .map(|cases| cases.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let refusals: serde_json::Map<String, Value> = cases
        .iter()
        .map(|case| (case.to_string(), refusal(case, &model, &base)))
        .collect();
    let all_invalid_refused = !refusals.is_empty()
        && refusals.values().all(|outcome| {
            outcome["refused"] == json!(true) && outcome["corrected_accepted"] == json!(true)
        });

    let rebuilt = reviewed(&model, ACCEPTANCE);
    let renamed = Plan::new(ticket(), review(&model, read_ticket, ACCEPTANCE).unwrap());
    let moved = reviewed(&model, "the draft answers the brief and cites a source");
    let producer_only_change = input["producer_only_change"] == json!(true);
    let other = match producer_only_change {
        true => reviewed(&model.sharing("model-b"), ACCEPTANCE),
        false => reviewed(&model, ACCEPTANCE),
    };

    let producer_at = |plan: &Plan<Verdict>| {
        plan.nodes()
            .iter()
            .find(|node| node.path.as_str() == "draft")
            .and_then(|node| node.producer)
    };
    let base_paths = paths(base.nodes());
    let paths_stable = !base_paths.is_empty()
        && base_paths == paths(rebuilt.nodes())
        && base_paths == paths(other.nodes())
        && base_paths == paths(renamed.nodes());
    let producers_differ = producer_at(&base).is_some()
        && producer_at(&other).is_some()
        && producer_at(&base) != producer_at(&other);
    let producer_keeps_definition_digest = producers_differ
        && definitions(base.nodes()) == definitions(other.nodes())
        && contract(&base) == contract(&other);
    let moved_definitions: Vec<String> = base
        .nodes()
        .iter()
        .zip(moved.nodes())
        .filter(|(left, right)| left.definition != right.definition)
        .map(|(left, _)| left.path.as_str().to_string())
        .collect();

    json!({
        "all_invalid_refused": all_invalid_refused,
        "refusals": refusals,
        "paths_stable": paths_stable,
        "paths": base_paths,
        "producers_differ": producers_differ,
        "producer_keeps_definition_digest": producer_keeps_definition_digest,
        "renamed_keeps_contract": definitions(base.nodes()) == definitions(renamed.nodes())
            && contract(&base) == contract(&renamed),
        "renamed_schema_differs": base.input_schema() != renamed.input_schema(),
        "acceptance_change_moves_contract": contract(&base) != contract(&moved),
        "moved_definitions": moved_definitions,
        "paid_calls": model.requests(),
    })
}

#[test]
fn validate_finite_expanded_plans_and_semantic_contract_digests() {
    let measured = exercise(
        json!({"invalid":["duplicate-node","cycle","unbounded-repeat","unsupported-edge","missing-port"],"producer_only_change":true}),
    );
    assert_eq!(measured["all_invalid_refused"], json!(true));
    assert_eq!(measured["paths_stable"], json!(true));
    assert_eq!(measured["producer_keeps_definition_digest"], json!(true));
    assert_eq!(measured["paid_calls"], json!(0));
}

#[test]
fn every_refusal_names_its_node_and_its_corrected_twin_passes() {
    let measured = exercise(
        json!({"invalid":["duplicate-node","cycle","unbounded-repeat","unsupported-edge","missing-port","missing-fact"],"producer_only_change":true}),
    );
    let refusals = &measured["refusals"];
    for case in [
        "duplicate-node",
        "cycle",
        "unbounded-repeat",
        "unsupported-edge",
        "missing-port",
        "missing-fact",
    ] {
        assert_eq!(
            refusals[case]["refused"],
            json!(true),
            "{case}: {measured:#}"
        );
        assert_eq!(
            refusals[case]["corrected_accepted"],
            json!(true),
            "{case}: {measured:#}"
        );
    }
    assert_eq!(
        refusals["duplicate-node"]["reason"],
        json!("more than one node of the plan has the path `draft`")
    );
    assert_eq!(
        refusals["cycle"]["reason"],
        json!("the node `draft` depends on itself through `draft` <- `route/then/accept` <- `tally` <- `lanes/0/check` <- `split` <- `polish/0/revise` <- `draft`")
    );
    assert_eq!(
        refusals["unbounded-repeat"]["reason"],
        json!("the node `polish/0/revise` is inside the repeat at `polish`, which declares a bound of 4294967295; a bound is between 1 and 1024")
    );
    assert_eq!(
        refusals["unsupported-edge"]["reason"],
        json!("the edge from `lanes/0/check` to `tally` is not supported: the collect edge of depth 1 carries a schema the target does not read")
    );
    assert_eq!(
        refusals["missing-port"]["reason"],
        json!("the node `lanes/0/check` reads from `split`, and the plan has no node at that path")
    );
    assert_eq!(
        refusals["missing-fact"]["reason"],
        json!("the node `draft` requires the fact `tracker.issue`, and preflight holds no binding for it")
    );
    assert_eq!(measured["paid_calls"], json!(0));
}

#[test]
fn producer_and_rust_spelling_changes_keep_the_contract_and_an_acceptance_change_moves_it() {
    let measured = exercise(json!({"invalid":[],"producer_only_change":true}));
    assert_eq!(measured["producers_differ"], json!(true));
    assert_eq!(measured["producer_keeps_definition_digest"], json!(true));
    assert_eq!(measured["renamed_schema_differs"], json!(true));
    assert_eq!(measured["renamed_keeps_contract"], json!(true));
    assert_eq!(measured["acceptance_change_moves_contract"], json!(true));
    assert_eq!(measured["moved_definitions"], json!(["draft"]));
    assert_eq!(
        measured["paths"],
        json!([
            "draft",
            "polish/0/revise",
            "polish/1/revise",
            "split",
            "lanes/0/check",
            "lanes/1/check",
            "lanes/2/check",
            "tally",
            "route/then/accept",
            "route/else/reject"
        ])
    );

    let unchanged = exercise(json!({"invalid":[],"producer_only_change":false}));
    assert_eq!(unchanged["producers_differ"], json!(false));
    assert_eq!(unchanged["producer_keeps_definition_digest"], json!(false));
}

#[test]
fn preflight_derives_edge_kinds_from_enclosures_and_reports_branches_as_alternatives() {
    let model = FakeModel::new("model-a");
    let plan = reviewed(&model, ACCEPTANCE);
    let before = PREDICATE_CALLS.with(Cell::get);
    let validated = validated(&plan);
    let predicate_calls = PREDICATE_CALLS.with(Cell::get) - before;

    let kind = |from: Option<&str>, to: &str| {
        validated
            .edges
            .iter()
            .find(|edge| edge.from.as_ref().map(NodeId::as_str) == from && edge.to.as_str() == to)
            .map(|edge| edge.kind)
            .unwrap_or_else(|| panic!("no edge from {from:?} to `{to}`"))
    };
    assert_eq!(kind(None, "draft"), EdgeKind::Value);
    assert_eq!(kind(Some("draft"), "polish/0/revise"), EdgeKind::Value);
    assert_eq!(
        kind(Some("polish/0/revise"), "polish/1/revise"),
        EdgeKind::Value
    );
    assert_eq!(
        kind(Some("split"), "lanes/1/check"),
        EdgeKind::Element { depth: 1 }
    );
    assert_eq!(
        kind(Some("lanes/2/check"), "tally"),
        EdgeKind::Collect { depth: 1 }
    );
    assert_eq!(kind(Some("tally"), "route/else/reject"), EdgeKind::Value);
    let declared: usize = plan.nodes().iter().map(|node| node.depends_on.len()).sum();
    let entries = plan
        .nodes()
        .iter()
        .filter(|node| node.depends_on.is_empty())
        .count();
    assert_eq!(validated.edges.len(), declared + entries);

    assert_eq!(validated.alternatives.len(), 1);
    let alternative = &validated.alternatives[0];
    assert_eq!(alternative.at, id("route"));
    assert_eq!(alternative.then, vec![id("route/then/accept")]);
    assert_eq!(alternative.otherwise, vec![id("route/else/reject")]);
    assert_eq!(predicate_calls, 0);
    assert_eq!(model.requests(), 0);
}

#[test]
fn preflight_refuses_each_unsupported_edge_bound_and_dialect_at_its_node() {
    let model = FakeModel::new("model-a");
    let base = reviewed(&model, ACCEPTANCE);
    let refused = |mutate: &dyn Fn(&mut Vec<NodeDescriptor>)| {
        let mut nodes = base.nodes().to_vec();
        mutate(&mut nodes);
        checked(&base, &nodes).map(|_| ()).unwrap_err().to_string()
    };

    assert_eq!(
        refused(&|nodes| node(nodes, "lanes/1/check")
            .depends_on
            .push(id("lanes/0/check"))),
        "the edge from `lanes/0/check` to `lanes/1/check` is not supported: it joins lane 0 and lane 1 of the fan-out at `lanes`"
    );
    assert_eq!(
        refused(&|nodes| node(nodes, "route/else/reject")
            .depends_on
            .push(id("route/then/accept"))),
        "the edge from `route/then/accept` to `route/else/reject` is not supported: it joins the then and else arms of the branch at `route`"
    );
    assert_eq!(
        refused(&|nodes| node(nodes, "polish/1/revise")
            .depends_on
            .push(id("draft"))),
        "the edge from `draft` to `polish/1/revise` is not supported: it enters iteration 1 of the repeat at `polish` from outside it"
    );
    assert_eq!(
        refused(&|nodes| node(nodes, "split").output_schema = schema_of::<String>()),
        "the edge from `split` to `lanes/0/check` is not supported: the element edge of depth 1 carries a schema the target does not read"
    );
    assert_eq!(
        refused(&|nodes| node(nodes, "polish/1/revise").input_schema = schema_of::<Note>()),
        "the edge from `polish/0/revise` to `polish/1/revise` is not supported: the value edge carries a schema the target does not read"
    );
    assert_eq!(
        refused(&|nodes| {
            let draft = node(nodes, "draft");
            draft.input_schema["$schema"] = json!("http://json-schema.org/draft-07/schema#");
        }),
        "the node `draft` declares its input schema in the dialect `http://json-schema.org/draft-07/schema#`; preflight supports only `https://json-schema.org/draft/2020-12/schema`"
    );
    assert_eq!(
        refused(&|nodes| {
            for enclosure in node(nodes, "lanes/2/check").within.iter_mut() {
                if let Construct::FanOut { lane, .. } = &mut enclosure.construct {
                    *lane = 7;
                }
            }
        }),
        "the node `lanes/2/check` is position 7 of the fan-out at `lanes`, past its bound of 3"
    );
    assert_eq!(
        refused(&|nodes| node(nodes, "draft").depends_on.push(id("draft"))),
        "the node `draft` depends on itself through `draft` <- `draft`"
    );
    assert_eq!(checked(&base, base.nodes()).map(|_| ()), Ok(()));
}

#[test]
fn a_valid_plan_passes_preflight_and_runs_its_model_once() {
    let model = FakeModel::new("model-a");
    let before = PREDICATE_CALLS.with(Cell::get);
    let ran = reviewed(&model, ACCEPTANCE).run().unwrap();
    assert_eq!(model.requests(), 1);
    assert_eq!(PREDICATE_CALLS.with(Cell::get) - before, 1);
    assert!(ran.output.accepted);
    assert_eq!(ran.output.held, 3);
    assert!(ran
        .executed
        .iter()
        .any(|path| path.as_str() == "route/then/accept"));
}

fn checks_first() -> Plan<Tally> {
    let flow = fan_out(
        "lanes",
        3,
        step("check", pure("a claim is checked", check)).unwrap(),
    )
    .and_then(|lanes| lanes.join("tally", pure("the notes are tallied", tally)))
    .unwrap();
    Plan::new(vec!["fast".to_string(), "safe".to_string()], flow)
}

#[test]
fn the_contract_digest_moves_with_each_semantic_change_alone_and_holds_under_noise() {
    let model = FakeModel::new("model-a");
    let base = reviewed(&model, ACCEPTANCE);
    let digest = |input: &Value, nodes: &[NodeDescriptor]| {
        preflight(input, nodes, &bound_facts())
            .map(|validated| validated.contract)
            .unwrap_or_else(|refusal| panic!("a changed plan must still pass preflight: {refusal}"))
    };
    let baseline = digest(base.input_schema(), base.nodes());
    assert_eq!(baseline, contract(&base));

    let mut one_edge = base.nodes().to_vec();
    node(&mut one_edge, "split")
        .depends_on
        .retain(|port| port.as_str() != "polish/0/revise");
    assert_ne!(one_edge, base.nodes());

    let mut wider_repeat = base.nodes().to_vec();
    for descriptor in wider_repeat.iter_mut() {
        for enclosure in descriptor.within.iter_mut() {
            if let Construct::Repeat { bound, .. } = &mut enclosure.construct {
                *bound = 3;
            }
        }
    }
    assert_ne!(wider_repeat, base.nodes());

    let mut wider_fan_out = base.nodes().to_vec();
    for descriptor in wider_fan_out.iter_mut() {
        for enclosure in descriptor.within.iter_mut() {
            if let Construct::FanOut { bound, .. } = &mut enclosure.construct {
                *bound = 4;
            }
        }
    }
    assert_ne!(wider_fan_out, base.nodes());

    let renamed_node = Plan::new(
        brief(),
        review_split_at(&model, read_brief, ACCEPTANCE, "divide").unwrap(),
    );
    assert_eq!(definitions(renamed_node.nodes()), definitions(base.nodes()));

    let lanes = checks_first();
    let list = digest(lanes.input_schema(), lanes.nodes());
    let unique_input = schema_of::<BTreeSet<String>>();
    assert_ne!(&unique_input, lanes.input_schema());

    let moved = [
        (
            "one dependency edge",
            digest(base.input_schema(), &one_edge),
        ),
        (
            "the repeat bound",
            digest(base.input_schema(), &wider_repeat),
        ),
        (
            "the fan-out bound",
            digest(base.input_schema(), &wider_fan_out),
        ),
        ("one node path", contract(&renamed_node)),
    ];
    for (change, changed) in moved {
        assert_ne!(
            changed, baseline,
            "{change} left the contract digest unchanged"
        );
    }
    assert_eq!(
        preflight(&unique_input, lanes.nodes(), &bound_facts())
            .map(|_| ())
            .unwrap_err()
            .to_string(),
        "the edge from `the plan input` to `lanes/0/check` is not supported: the element edge of depth 1 meets an array that constrains more than its items"
    );

    let producer_only = reviewed(&model.sharing("model-b"), ACCEPTANCE);
    let renamed_type = Plan::new(ticket(), review(&model, read_ticket, ACCEPTANCE).unwrap());
    assert_eq!(contract(&producer_only), baseline);
    assert_eq!(contract(&renamed_type), baseline);
    assert_eq!(digest(&schema_of::<Vec<String>>(), lanes.nodes()), list);
    assert_eq!(model.requests(), 0);
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Tree {
    label: String,
    children: Vec<Tree>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Arbor {
    label: String,
    children: Vec<Arbor>,
}

mod one {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct S {
        pub p: Vec<X>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct X {
        pub q: Vec<Y>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct Y {
        pub r: Vec<X>,
    }
}

mod two {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct S {
        pub p: Vec<Z>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct Z {
        pub q: Vec<X>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct X {
        pub r: Vec<X>,
    }
}

fn prune(tree: Tree) -> Tree {
    Tree {
        label: tree.label,
        children: vec![],
    }
}

fn count(trees: Vec<Tree>) -> u32 {
    trees.len() as u32
}

fn leaf(label: &str) -> Tree {
    Tree {
        label: label.to_string(),
        children: vec![],
    }
}

fn definition_of(input: Value) -> String {
    requirements(&[], "the payload is read")
        .definition("pure", &input, &schema_of::<u32>())
        .unwrap()
        .0
        .to_string()
}

#[test]
fn a_recursive_payload_runs_through_a_fan_out_and_join() {
    let flow = fan_out(
        "lanes",
        3,
        step("prune", pure("a tree is pruned", prune)).unwrap(),
    )
    .and_then(|lanes| lanes.join("count", pure("the trees are counted", count)))
    .unwrap();
    let forest = vec![
        Tree {
            label: "root".to_string(),
            children: vec![leaf("a"), leaf("b")],
        },
        leaf("c"),
    ];
    let ran = Plan::new(forest, flow).run();
    assert_eq!(ran.map(|ran| ran.output), Ok(2));
}

#[test]
fn mutually_recursive_shapes_that_differ_do_not_share_a_canonical_form() {
    let first = schema_of::<one::S>();
    let second = schema_of::<two::S>();
    assert_ne!(canon(&first), canon(&second));
    assert_ne!(definition_of(first), definition_of(second));
}

#[test]
fn renaming_a_recursive_type_keeps_its_definition_digest() {
    assert_ne!(schema_of::<Vec<Tree>>(), schema_of::<Vec<Arbor>>());
    assert_eq!(
        definition_of(schema_of::<Vec<Tree>>()),
        definition_of(schema_of::<Vec<Arbor>>())
    );
    assert_eq!(
        definition_of(schema_of::<Tree>()),
        definition_of(schema_of::<Arbor>())
    );
    assert_eq!(
        Some(canon(&schema_of::<Tree>())),
        canonical_elements(&schema_of::<Vec<Tree>>(), 1).unwrap()
    );
}

#[test]
fn the_canonical_form_orders_object_keys_by_name() {
    let mut reversed = serde_json::Map::new();
    reversed.insert("type".to_string(), json!("object"));
    reversed.insert("required".to_string(), json!(["b", "a"]));
    reversed.insert(
        "properties".to_string(),
        json!({"b": {"type": "string"}, "a": {"type": "integer"}}),
    );
    let text = canon(&Value::Object(reversed)).to_string();
    assert_eq!(
        text,
        r#"[{"edges":{"properties/a":1,"properties/b":2},"keywords":{"required":["a","b"],"type":"object"}},{"edges":{},"keywords":{"type":"integer"}},{"edges":{},"keywords":{"type":"string"}}]"#
    );
}

#[test]
fn a_named_reference_to_the_root_binds_like_the_root_reference() {
    let node = json!({
        "type": "object",
        "properties": {"next": {"type": "array", "items": {"$ref": "#/$defs/Node"}}}
    });
    let mut named = node.clone();
    named["$defs"] = json!({ "Node": node.clone() });
    let anonymous = json!({
        "type": "object",
        "properties": {"next": {"type": "array", "items": {"$ref": "#"}}}
    });
    let mut unrelated = anonymous.clone();
    unrelated["$defs"] = json!({
        "Other": {"type": "object", "properties": {"next": {"type": "string"}}}
    });
    assert_eq!(canon(&named), canon(&anonymous));
    assert_eq!(canon(&unrelated), canon(&anonymous));
    assert_eq!(
        canon(&anonymous),
        json!([
            {"edges": {"properties/next": 1}, "keywords": {"type": "object"}},
            {"edges": {"items": 0}, "keywords": {"type": "array"}}
        ])
    );
}

fn canon(schema: &Value) -> Value {
    canonical_schema(schema).unwrap()
}

fn definition_result(input: &Value) -> Result<String, PlanError> {
    requirements(&[], "the payload is read")
        .definition("pure", input, &schema_of::<u32>())
        .map(|digest| digest.0.to_string())
}

mod nested {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct S {
        pub a: Nest,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct Nest(pub Vec<Nest>);
}

mod flat {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct S2 {
        pub a: Vec<S2>,
    }
}

mod enum_named {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct S {
        pub a: E,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub enum E {
        V { b: Box<E> },
    }
}

mod enum_inline {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct S2 {
        pub a: E2,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    #[schemars(inline)]
    pub enum E2 {
        V { b: Box<S2> },
    }
}

mod tuple_text {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct Foo {
        pub x: String,
    }
}

mod tuple_number {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct Foo {
        pub x: u32,
    }
}

mod tuple_renamed {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct Bar {
        pub x: String,
    }
}

mod component {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct N0 {
        pub f1: Vec<N1>,
        pub f2: Vec<N2>,
        pub f3: Vec<N3>,
        pub f4: Vec<N4>,
        pub f5: Vec<N5>,
        pub f6: Vec<N6>,
        pub f7: Vec<N7>,
        pub f8: Vec<N8>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct N1 {
        pub f0: Vec<N0>,
        pub f2: Vec<N2>,
        pub f3: Vec<N3>,
        pub f4: Vec<N4>,
        pub f5: Vec<N5>,
        pub f6: Vec<N6>,
        pub f7: Vec<N7>,
        pub f8: Vec<N8>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct N2 {
        pub f0: Vec<N0>,
        pub f1: Vec<N1>,
        pub f3: Vec<N3>,
        pub f4: Vec<N4>,
        pub f5: Vec<N5>,
        pub f6: Vec<N6>,
        pub f7: Vec<N7>,
        pub f8: Vec<N8>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct N3 {
        pub f0: Vec<N0>,
        pub f1: Vec<N1>,
        pub f2: Vec<N2>,
        pub f4: Vec<N4>,
        pub f5: Vec<N5>,
        pub f6: Vec<N6>,
        pub f7: Vec<N7>,
        pub f8: Vec<N8>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct N4 {
        pub f0: Vec<N0>,
        pub f1: Vec<N1>,
        pub f2: Vec<N2>,
        pub f3: Vec<N3>,
        pub f5: Vec<N5>,
        pub f6: Vec<N6>,
        pub f7: Vec<N7>,
        pub f8: Vec<N8>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct N5 {
        pub f0: Vec<N0>,
        pub f1: Vec<N1>,
        pub f2: Vec<N2>,
        pub f3: Vec<N3>,
        pub f4: Vec<N4>,
        pub f6: Vec<N6>,
        pub f7: Vec<N7>,
        pub f8: Vec<N8>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct N6 {
        pub f0: Vec<N0>,
        pub f1: Vec<N1>,
        pub f2: Vec<N2>,
        pub f3: Vec<N3>,
        pub f4: Vec<N4>,
        pub f5: Vec<N5>,
        pub f7: Vec<N7>,
        pub f8: Vec<N8>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct N7 {
        pub f0: Vec<N0>,
        pub f1: Vec<N1>,
        pub f2: Vec<N2>,
        pub f3: Vec<N3>,
        pub f4: Vec<N4>,
        pub f5: Vec<N5>,
        pub f6: Vec<N6>,
        pub f8: Vec<N8>,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct N8 {
        pub f0: Vec<N0>,
        pub f1: Vec<N1>,
        pub f2: Vec<N2>,
        pub f3: Vec<N3>,
        pub f4: Vec<N4>,
        pub f5: Vec<N5>,
        pub f6: Vec<N6>,
        pub f7: Vec<N7>,
    }
}

mod shared {
    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D0 {
        pub a: D1,
        pub b: D1,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D1 {
        pub a: D2,
        pub b: D2,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D2 {
        pub a: D3,
        pub b: D3,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D3 {
        pub a: D4,
        pub b: D4,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D4 {
        pub a: D5,
        pub b: D5,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D5 {
        pub a: D6,
        pub b: D6,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D6 {
        pub a: D7,
        pub b: D7,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D7 {
        pub a: D8,
        pub b: D8,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D8 {
        pub a: D9,
        pub b: D9,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D9 {
        pub a: D10,
        pub b: D10,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D10 {
        pub a: D11,
        pub b: D11,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D11 {
        pub a: D12,
        pub b: D12,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D12 {
        pub a: D13,
        pub b: D13,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D13 {
        pub a: D14,
        pub b: D14,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D14 {
        pub a: D15,
        pub b: D15,
    }

    #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    pub struct D15 {
        pub x: String,
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Rows(Vec<(String, Box<Rows>)>);

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Grid(String, Box<Grid>);

fn opened(cell: Grid) -> u32 {
    cell.0.len() as u32
}

fn summed(lengths: Vec<u32>) -> u32 {
    lengths.iter().sum()
}

#[test]
fn a_struct_holding_a_recursive_list_differs_from_a_list_of_itself() {
    assert_ne!(
        definition_result(&schema_of::<nested::S>()).unwrap(),
        definition_result(&schema_of::<flat::S2>()).unwrap()
    );
}

#[test]
fn an_inline_recursive_enum_differs_from_a_named_one() {
    assert_ne!(
        definition_result(&schema_of::<enum_named::S>()).unwrap(),
        definition_result(&schema_of::<enum_inline::S2>()).unwrap()
    );
}

#[test]
fn a_tuple_element_moves_with_its_fields_and_holds_under_a_rename() {
    let text = definition_result(&schema_of::<Vec<(String, tuple_text::Foo)>>()).unwrap();
    let number = definition_result(&schema_of::<Vec<(String, tuple_number::Foo)>>()).unwrap();
    let renamed = definition_result(&schema_of::<Vec<(String, tuple_renamed::Bar)>>()).unwrap();
    assert_ne!(text, number);
    assert_eq!(text, renamed);
}

#[test]
fn an_element_edge_from_rows_to_a_cell_is_refused() {
    let flow = fan_out(
        "lanes",
        2,
        step("open", pure("a cell is opened", opened)).unwrap(),
    )
    .and_then(|lanes| lanes.join("sum", pure("the lengths are summed", summed)))
    .unwrap();
    let cells = Plan::new(Vec::<Grid>::new(), flow);
    let facts = bound_facts();
    assert!(preflight(cells.input_schema(), cells.nodes(), &facts).is_ok());
    let refusal = preflight(&schema_of::<Rows>(), cells.nodes(), &facts)
        .map(|_| ())
        .unwrap_err()
        .to_string();
    assert_eq!(
        refusal,
        "the edge from `the plan input` to `lanes/0/open` is not supported: the element edge of depth 1 carries a schema the target does not read"
    );
}

#[test]
fn a_reference_preflight_cannot_resolve_refuses() {
    let holder = json!({"type": "object", "properties": {"x": {"type": "string"}}});
    let refusals: Vec<String> = [
        json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "$ref": "#/$defs/H/properties/x", "$defs": {"H": holder.clone()}}),
        json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "array", "items": {"$ref": "#binder/0"}}),
        json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "array", "items": {"$ref": "#/$defs/Missing"}}),
        json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "array", "items": {"$ref": "https://example.com/other"}}),
        json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "string", "x-extra": 1}),
    ]
    .iter()
    .map(|schema| match definition_result(schema) {
        Ok(digest) => format!("accepted as {digest}"),
        Err(refusal) => refusal.to_string(),
    })
    .collect();
    assert_eq!(
        refusals,
        vec![
            "the schema cannot be compared: the reference `#/$defs/H/properties/x` names neither `#` nor one whole entry of `$defs`".to_string(),
            "the schema cannot be compared: the reference `#binder/0` names neither `#` nor one whole entry of `$defs`".to_string(),
            "the schema cannot be compared: the reference `#/$defs/Missing` names no entry of `$defs`".to_string(),
            "the schema cannot be compared: the reference `https://example.com/other` names neither `#` nor one whole entry of `$defs`".to_string(),
            "the schema cannot be compared: the keyword `x-extra` is not one preflight can compare".to_string(),
        ]
    );
    let escaped = json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "array", "items": {"$ref": "#/$defs/A~1B%20C"}, "$defs": {"A/B C": holder.clone()}});
    let plain = json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "array", "items": {"$ref": "#/$defs/H"}, "$defs": {"H": holder}});
    assert_eq!(
        definition_result(&escaped).unwrap(),
        definition_result(&plain).unwrap()
    );
}

#[test]
fn a_strongly_connected_component_and_a_shared_dag_stay_linear() {
    let component = canon(&schema_of::<component::N0>());
    assert_eq!(component.as_array().map(Vec::len), Some(18));
    assert!(
        component.to_string().len() < 4096,
        "{}",
        component.to_string().len()
    );
    let dag = canon(&schema_of::<shared::D0>());
    assert_eq!(dag.as_array().map(Vec::len), Some(17));
    assert!(dag.to_string().len() < 4096, "{}", dag.to_string().len());
}

#[test]
fn a_titled_root_alias_matches_the_anonymous_root() {
    let node = json!({
        "type": "object",
        "properties": {"next": {"type": "array", "items": {"$ref": "#/$defs/Node"}}}
    });
    let mut named = node.clone();
    named["title"] = json!("Node");
    named["$defs"] = json!({ "Node": node.clone() });
    let anonymous = json!({
        "type": "object",
        "properties": {"next": {"type": "array", "items": {"$ref": "#"}}}
    });
    assert_eq!(canon(&named), canon(&anonymous));
}

#[test]
fn the_canonical_numbering_follows_sorted_edge_labels() {
    let schema = json!({
        "type": "array",
        "items": {"type": "string"},
        "$ref": "#/$defs/A",
        "$defs": {"A": {"type": "array", "minItems": 1}}
    });
    assert_eq!(
        canon(&schema).to_string(),
        r#"[{"edges":{"$ref":1,"items":2},"keywords":{"type":"array"}},{"edges":{},"keywords":{"minItems":1,"type":"array"}},{"edges":{},"keywords":{"type":"string"}}]"#
    );
}

const DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[schemars(extend("x-extra" = 1))]
struct Tagged {
    name: String,
}

fn tag(tagged: Tagged) -> u32 {
    tagged.name.len() as u32
}

fn refusal_of(nodes: &[NodeDescriptor], plan: &Plan<Verdict>) -> String {
    checked(plan, nodes).map(|_| ()).unwrap_err().to_string()
}

fn chain(links: usize) -> Value {
    let mut definitions = serde_json::Map::new();
    for link in 0..links {
        definitions.insert(
            format!("D{link}"),
            json!({"type": "array", "items": {"$ref": format!("#/$defs/D{}", link + 1)}}),
        );
    }
    definitions.insert(format!("D{links}"), json!({"type": "string"}));
    json!({"$schema": DIALECT, "$ref": "#/$defs/D0", "$defs": definitions})
}

#[test]
fn a_typed_step_names_the_segment_and_port_of_a_schema_it_cannot_compare() {
    let refusal = step("tag", pure("the tag is measured", tag))
        .map(|_| ())
        .unwrap_err()
        .to_string();
    assert_eq!(
        refusal,
        "the step at `tag` declares an input schema that cannot be compared: the keyword `x-extra` is not one preflight can compare"
    );
}

#[test]
fn preflight_names_the_node_and_port_of_a_schema_it_cannot_compare() {
    let model = FakeModel::new("model-a");
    let base = reviewed(&model, ACCEPTANCE);
    let mut nodes = base.nodes().to_vec();
    node(&mut nodes, "split").output_schema = json!({
        "$schema": DIALECT,
        "type": "array",
        "items": {"$ref": "#/$defs/Missing"}
    });
    assert_eq!(
        refusal_of(&nodes, &base),
        "the node `split` declares an output schema preflight cannot compare: the reference `#/$defs/Missing` names no entry of `$defs`"
    );
    assert!(checked(&base, base.nodes()).is_ok());
}

#[test]
fn an_element_or_collect_edge_refuses_an_array_that_constrains_more_than_its_items() {
    let model = FakeModel::new("model-a");
    let base = reviewed(&model, ACCEPTANCE);
    let collected = |extend: &dyn Fn(&mut Value)| {
        let mut nodes = base.nodes().to_vec();
        let mut schema = schema_of::<Vec<Note>>();
        extend(&mut schema);
        node(&mut nodes, "tally").input_schema = schema;
        refusal_of(&nodes, &base)
    };
    let collect_refusal = "the edge from `lanes/0/check` to `tally` is not supported: the collect edge of depth 1 meets an array that constrains more than its items";
    assert_eq!(
        collected(&|schema| {
            schema["minItems"] = json!(3);
            schema["maxItems"] = json!(3);
        }),
        collect_refusal
    );
    assert_eq!(
        collected(&|schema| schema["allOf"] = json!([{"maxItems": 0}])),
        collect_refusal
    );
    assert_eq!(
        collected(&|schema| {
            schema["$ref"] = json!("#/$defs/I");
            schema["$defs"]["I"] = json!({"items": {"type": "integer"}});
        }),
        collect_refusal
    );
    let mut nodes = base.nodes().to_vec();
    let mut split = schema_of::<Vec<String>>();
    split["prefixItems"] = json!([{"type": "integer"}]);
    node(&mut nodes, "split").output_schema = split;
    assert_eq!(
        refusal_of(&nodes, &base),
        "the edge from `split` to `lanes/0/check` is not supported: the element edge of depth 1 meets an array that constrains more than its items"
    );
    assert!(checked(&base, base.nodes()).is_ok());
}

#[test]
fn a_malformed_keyword_names_the_keyword_that_holds_it() {
    let refusal = definition_result(&json!({"$schema": DIALECT, "type": "array", "items": 3}))
        .unwrap_err()
        .to_string();
    assert_eq!(
        refusal,
        "the schema cannot be compared: the keyword `items` does not hold an object or a boolean"
    );
}

#[test]
fn a_schema_graph_past_its_node_limit_refuses_and_a_smaller_one_passes() {
    let refusal = definition_result(&chain(2100)).unwrap_err().to_string();
    assert_eq!(
        refusal,
        "the schema cannot be compared: the schema graph passes 4096 nodes"
    );
    assert!(definition_result(&chain(500)).is_ok());
}
