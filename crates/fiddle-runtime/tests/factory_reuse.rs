use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use fiddle_runtime::core::{
    Digest, Direction, FactBinding, GenerationId, InvocationRef, NodeId, NodeKey, ProducerDigest,
    ProducerProfile, RequestKey, WorkKey,
};
use fiddle_runtime::factory::artifact::{ArtifactKind, ObjectReader, ObjectWriter};
use fiddle_runtime::factory::plan::{fan_out, step, Plan, PureStep, StepFailure};
use fiddle_runtime::factory::record::OutputBinding;
use fiddle_runtime::factory::registry::ContractRequirements;
use fiddle_runtime::factory::reuse::{
    assess, assess_settled, ArtifactChecks, Assessment, Current, Reuse, ReuseError,
};
use serde_json::{json, Value};

const ISSUE: &str = "tracker/issue";
const RULES: &str = "repo/rules";
const COMMENTS: &str = "tracker/comments";
const DRAFT_ACCEPTANCE: &str = "the draft answers its brief";
const SELECT_ACCEPTANCE: &str = "the selection names the draft that passes every rule";
const REVISED_SELECT_ACCEPTANCE: &str = "the selection names the shortest draft that passes";
const LANE_0: &str = "variants/0/draft";
const LANE_1: &str = "variants/1/draft";
const SELECT: &str = "select";

#[test]
fn assess_reuse_from_relevant_facts_and_dependent_bindings() {
    let measured = exercise(
        json!({"changes":["unrelated-comment","same-content-new-revision","requirement","candidate","validator","producer","unavailable-fact"]}),
    );
    assert_eq!(measured["unrelated_retained"], json!(true));
    assert_eq!(measured["same_content_retained"], json!(true));
    assert_eq!(measured["producer_retained"], json!(true));
    assert_eq!(measured["dependent_invalidated"], json!(true));
    assert_eq!(measured["independent_retained"], json!(true));
    assert_eq!(measured["unavailable_blocks_mutation"], json!(true));
}

#[test]
fn assess_each_change_against_each_node_with_reasons() {
    let measured = exercise(
        json!({"changes":["baseline","unrelated-comment","same-content-new-revision","requirement","candidate","validator","producer","unavailable-fact","changed-fact","judgment-producer","judgment-producer-kept","missing-artifact","unreadable-artifact","unavailable-lane-fact","unchecked-artifacts","no-output","unbound-fact","doubly-bound-fact","no-artifacts","new-request","unavailable-and-invalid","rules-content"]}),
    );
    assert_eq!(
        measured["table"],
        json!({
            "baseline": {LANE_0: "valid", LANE_1: "valid", SELECT: "valid"},
            "unrelated-comment": {LANE_0: "valid", LANE_1: "valid", SELECT: "valid"},
            "same-content-new-revision": {LANE_0: "valid", LANE_1: "valid", SELECT: "valid"},
            "requirement": {LANE_0: "invalid", LANE_1: "valid", SELECT: "invalid"},
            "candidate": {LANE_0: "valid", LANE_1: "valid", SELECT: "invalid"},
            "validator": {LANE_0: "valid", LANE_1: "valid", SELECT: "invalid"},
            "producer": {LANE_0: "valid", LANE_1: "valid", SELECT: "valid"},
            "unavailable-fact": {LANE_0: "valid", LANE_1: "valid", SELECT: "unavailable"},
            "changed-fact": {LANE_0: "invalid", LANE_1: "invalid", SELECT: "invalid"},
            "judgment-producer": {LANE_0: "valid", LANE_1: "valid", SELECT: "invalid"},
            "judgment-producer-kept": {LANE_0: "valid", LANE_1: "valid", SELECT: "valid"},
            "missing-artifact": {LANE_0: "valid", LANE_1: "invalid", SELECT: "invalid"},
            "unreadable-artifact": {LANE_0: "unavailable", LANE_1: "unavailable", SELECT: "unavailable"},
            "unavailable-lane-fact": {LANE_0: "unavailable", LANE_1: "unavailable", SELECT: "unavailable"},
            "unchecked-artifacts": {LANE_0: "unavailable", LANE_1: "unavailable", SELECT: "unavailable"},
            "no-output": {LANE_0: "valid", LANE_1: "valid", SELECT: "invalid"},
            "unbound-fact": {LANE_0: "invalid", LANE_1: "valid", SELECT: "invalid"},
            "doubly-bound-fact": {LANE_0: "invalid", LANE_1: "valid", SELECT: "invalid"},
            "no-artifacts": {LANE_0: "valid", LANE_1: "invalid", SELECT: "invalid"},
            "new-request": {LANE_0: "invalid", LANE_1: "invalid", SELECT: "invalid"},
            "unavailable-and-invalid": {LANE_0: "unavailable", LANE_1: "unavailable", SELECT: "unavailable"},
            "rules-content": {LANE_0: "valid", LANE_1: "valid", SELECT: "invalid"},
        }),
        "{measured}"
    );
    assert_eq!(
        measured["permits_mutation"],
        json!({
            "baseline": true,
            "unrelated-comment": true,
            "same-content-new-revision": true,
            "requirement": true,
            "candidate": true,
            "validator": true,
            "producer": true,
            "unavailable-fact": false,
            "changed-fact": true,
            "judgment-producer": true,
            "judgment-producer-kept": true,
            "missing-artifact": false,
            "unreadable-artifact": false,
            "unavailable-lane-fact": false,
            "unchecked-artifacts": false,
            "no-output": true,
            "unbound-fact": true,
            "doubly-bound-fact": true,
            "no-artifacts": false,
            "new-request": true,
            "unavailable-and-invalid": false,
            "rules-content": true,
        }),
        "{measured}"
    );
    let reasons = &measured["reasons"];
    let names = |change: &str, node: &str, needles: &[&str]| {
        let texts = reasons[change][node].as_array().unwrap_or_else(|| {
            panic!("no reasons for {node} under {change}: {measured}");
        });
        needles.iter().all(|needle| {
            texts
                .iter()
                .any(|text| text.as_str().is_some_and(|text| text.contains(needle)))
        })
    };
    assert!(names("requirement", LANE_0, &[LANE_0, "semantic input"]));
    assert!(names("requirement", SELECT, &[SELECT, LANE_0, "invalid"]));
    assert!(!names("requirement", SELECT, &[LANE_1]));
    assert!(names("candidate", SELECT, &[SELECT, "semantic input"]));
    assert!(names("validator", SELECT, &[SELECT, "definition"]));
    assert!(names("unavailable-fact", SELECT, &[RULES, SELECT]));
    assert!(names("changed-fact", LANE_0, &[ISSUE, "r1", "r2"]));
    assert!(names("judgment-producer", SELECT, &[SELECT, "producer"]));
    assert!(names(
        "missing-artifact",
        LANE_1,
        &[LANE_1, "json", "not in the repository"]
    ));
    assert!(names("missing-artifact", SELECT, &[LANE_1, "invalid"]));
    assert!(names(
        "unreadable-artifact",
        SELECT,
        &["artifact", LANE_0, "cannot be read"]
    ));
    assert!(names("unavailable-lane-fact", SELECT, &[ISSUE, LANE_0]));
    assert!(!names("unavailable-lane-fact", SELECT, &[RULES]));
    assert!(names(
        "unchecked-artifacts",
        LANE_0,
        &[LANE_0, "not checked"]
    ));
    assert!(names("no-output", SELECT, &[SELECT, "no accepted output"]));
    assert!(names("unbound-fact", LANE_0, &[ISSUE, "no revision"]));
    assert!(names(
        "doubly-bound-fact",
        LANE_0,
        &[ISSUE, "more than once"]
    ));
    assert!(names("new-request", LANE_1, &[LANE_1, "generation"]));
    assert!(names("no-artifacts", LANE_1, &[LANE_1, "no Git object"]));
    assert!(names("unavailable-and-invalid", SELECT, &[ISSUE, LANE_0]));
    assert!(!names("unavailable-and-invalid", SELECT, &["definition"]));
    assert!(names("rules-content", SELECT, &[SELECT, RULES, "r1", "r2"]));
    let blocking = &measured["blocking"];
    assert_eq!(blocking["baseline"], json!([]));
    assert!(blocking["unavailable-fact"]
        .as_array()
        .is_some_and(|sources| sources.len() == 1
            && sources[0].as_str().is_some_and(|text| text.contains(RULES))));
    assert!(blocking["missing-artifact"]
        .as_array()
        .is_some_and(|sources| sources.len() == 1
            && sources[0]
                .as_str()
                .is_some_and(|text| text.contains(LANE_1))));
    assert_eq!(
        measured["generation_kept_by_unrelated_comment"],
        json!(true)
    );
    assert_eq!(measured["producer_digest_moved"], json!(true));
}

#[test]
fn refuse_an_assessment_that_cannot_hold_every_node() {
    let measured = exercise_refusals();
    assert_eq!(
        measured,
        json!({
            "duplicate-path": "plan",
            "duplicate-path-twin": "assessed",
            "missing-input": "missing_input",
            "missing-input-twin": "assessed",
            "duplicate-fact": "duplicate_fact",
            "duplicate-fact-twin": "assessed",
            "unknown-input": "unknown_node",
            "unknown-input-twin": "assessed",
            "unknown-producer": "unknown_node",
            "unknown-producer-twin": "assessed",
        })
    );
}

#[test]
fn debug_of_artifact_checks_names_no_repository_path() {
    let world = world();
    let reader = ObjectReader::new(&world.not_a_repository).unwrap();
    let checks = ArtifactChecks::inspect(&reader, &world.outputs);
    let printed = format!("{checks:?}");
    let plain = world.not_a_repository.to_string_lossy().to_string();
    let canonical = world
        .not_a_repository
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let first = &world.outputs[0].artifacts[0];
    let raw = format!("{:?}", reader.resolve(first));
    assert!(raw.contains("Unreadable"), "{raw}");
    assert!(!raw.contains(&canonical), "{raw}");
    assert!(!printed.contains(&plain), "{printed}");
    assert!(!printed.contains(&canonical), "{printed}");
    assert!(!printed.contains("plain"), "{printed}");
    let every_artifact_named = world.outputs.iter().all(|output| {
        output.artifacts.iter().all(|artifact| {
            printed.contains(&format!(
                "{} {} of node `{}`: unreadable",
                artifact.kind.as_str(),
                artifact.object,
                output.key.node.as_str()
            ))
        })
    });
    assert!(every_artifact_named, "{printed}");
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Brief {
    text: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Draft {
    text: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Selection {
    chosen: u32,
}

struct DraftStep {
    model: &'static str,
}

impl PureStep for DraftStep {
    type Input = Brief;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        requirements(&[ISSUE], DRAFT_ACCEPTANCE)
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(profile(self.model))
    }

    fn run(&self, input: Brief) -> Result<Draft, StepFailure> {
        Ok(Draft { text: input.text })
    }
}

struct SelectStep {
    acceptance: &'static str,
}

impl PureStep for SelectStep {
    type Input = Vec<Draft>;
    type Output = Selection;

    fn requirements(&self) -> ContractRequirements {
        requirements(&[RULES], self.acceptance)
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(profile("judge"))
    }

    fn run(&self, _input: Vec<Draft>) -> Result<Selection, StepFailure> {
        Ok(Selection { chosen: 0 })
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

fn profile(model: &str) -> ProducerProfile {
    ProducerProfile {
        model: model.to_string(),
        reasoning: "high".to_string(),
        prompt: "answer the brief".to_string(),
        tools: vec!["read".to_string()],
        guides: vec!["style".to_string()],
        context_policy: "brief-only".to_string(),
        feedback: "final-gate".to_string(),
    }
}

fn plan(draft_model: &'static str, select_acceptance: &'static str) -> Plan<Selection> {
    let lane = step("draft", DraftStep { model: draft_model }).unwrap();
    let flow = fan_out("variants", 2, lane)
        .unwrap()
        .join(
            "select",
            SelectStep {
                acceptance: select_acceptance,
            },
        )
        .unwrap();
    let briefs = vec![
        Brief {
            text: "first".to_string(),
        },
        Brief {
            text: "second".to_string(),
        },
    ];
    Plan::new(briefs, flow)
}

fn node(path: &str) -> NodeId {
    NodeId::parse(path).unwrap()
}

fn input_digest(text: &str) -> Digest {
    Digest::of_fields("test.node-input", &[text.as_bytes()])
}

struct World {
    _dir: tempfile::TempDir,
    repository: std::path::PathBuf,
    elsewhere: std::path::PathBuf,
    not_a_repository: std::path::PathBuf,
    work: WorkKey,
    observed: Vec<Direction>,
    current: Current,
    outputs: Vec<OutputBinding>,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let repository = dir.path().join("repo");
    let elsewhere = dir.path().join("elsewhere");
    let not_a_repository = dir.path().join("plain");
    for path in [&repository, &elsewhere, &not_a_repository] {
        std::fs::create_dir_all(path).unwrap();
    }
    git(&repository, &["init", "-q", "-b", "main"]);
    git(&elsewhere, &["init", "-q", "-b", "main"]);

    let work = WorkKey::derive("fiddle", &"jira:ISP-42".parse::<InvocationRef>().unwrap()).unwrap();
    let observed = vec![Direction {
        id: "comment-1".to_string(),
        authorized: true,
    }];
    let request = RequestKey::derive(&work, "write two drafts", &observed, &["comment-1"]).unwrap();
    let generation = GenerationId::of(&request);
    let inputs = BTreeMap::from([
        (node(LANE_0), input_digest("brief first")),
        (node(LANE_1), input_digest("brief second")),
        (node(SELECT), input_digest("candidates of both lanes")),
    ]);
    let facts = vec![
        FactBinding::observe(ISSUE, "r1", b"the issue body").unwrap(),
        FactBinding::observe(RULES, "r1", b"every draft cites its brief").unwrap(),
        FactBinding::observe(COMMENTS, "r1", b"first comment").unwrap(),
    ];
    let current = Current {
        generation,
        inputs,
        facts,
        producers: BTreeMap::new(),
    };

    let writer = ObjectWriter::new(&repository).unwrap();
    let baseline = plan("model-a", SELECT_ACCEPTANCE);
    let outputs = baseline
        .nodes()
        .iter()
        .map(|descriptor| {
            let path = descriptor.path.as_str();
            let json = writer
                .blob(
                    ArtifactKind::Json,
                    json!({"node": path}).to_string().as_bytes(),
                )
                .unwrap();
            let evidence = writer
                .blob(
                    ArtifactKind::Evidence,
                    format!("{path}: accepted").as_bytes(),
                )
                .unwrap();
            let candidate = writer
                .candidate(&[("output.json", &json)], &format!("candidate {path}"))
                .unwrap();
            OutputBinding {
                key: NodeKey {
                    generation,
                    node: descriptor.path.clone(),
                    definition: descriptor.definition,
                    input: current.inputs[&descriptor.path],
                },
                producer: descriptor.producer.unwrap(),
                facts: current
                    .facts
                    .iter()
                    .filter(|fact| descriptor.requirements.facts.contains(&fact.source))
                    .cloned()
                    .collect(),
                artifacts: vec![json, candidate, evidence],
                evidence: vec![],
            }
        })
        .collect();
    World {
        _dir: dir,
        repository,
        elsewhere,
        not_a_repository,
        work,
        observed,
        current,
        outputs,
    }
}

struct Scenario {
    plan: Plan<Selection>,
    current: Current,
    outputs: Vec<OutputBinding>,
    reader: ObjectReader,
    inspected: bool,
}

fn scenario(world: &World, change: &str) -> Scenario {
    let mut current = world.current.clone();
    let mut outputs = world.outputs.clone();
    let mut reader = ObjectReader::new(&world.repository).unwrap();
    let mut draft_model = "model-a";
    let mut select_acceptance = SELECT_ACCEPTANCE;
    let mut inspected = true;
    let output_of = |outputs: &mut Vec<OutputBinding>, path: &str| -> usize {
        outputs
            .iter()
            .position(|output| output.key.node == node(path))
            .unwrap()
    };
    let replace_fact = |current: &mut Current, fact: FactBinding| {
        current.facts.retain(|held| held.source != fact.source);
        current.facts.push(fact);
    };
    match change {
        "baseline" => {}
        "unrelated-comment" => {
            let mut observed = world.observed.clone();
            observed.push(Direction {
                id: "comment-2".to_string(),
                authorized: false,
            });
            let request =
                RequestKey::derive(&world.work, "write two drafts", &observed, &["comment-1"])
                    .unwrap();
            current.generation = GenerationId::of(&request);
            replace_fact(
                &mut current,
                FactBinding::observe(COMMENTS, "r2", b"an unrelated second comment").unwrap(),
            );
        }
        "same-content-new-revision" => replace_fact(
            &mut current,
            FactBinding::observe(ISSUE, "r2", b"the issue body").unwrap(),
        ),
        "changed-fact" => replace_fact(
            &mut current,
            FactBinding::observe(ISSUE, "r2", b"the issue body, edited").unwrap(),
        ),
        "requirement" => {
            current
                .inputs
                .insert(node(LANE_0), input_digest("brief first, revised"));
        }
        "candidate" => {
            current
                .inputs
                .insert(node(SELECT), input_digest("candidates after a new lane 0"));
        }
        "validator" => select_acceptance = REVISED_SELECT_ACCEPTANCE,
        "producer" => draft_model = "model-b",
        "unavailable-fact" => current.facts.retain(|fact| fact.source != RULES),
        "judgment-producer" => {
            current.producers.insert(
                node(SELECT),
                ProducerDigest::derive(&profile("another-judge")).unwrap(),
            );
        }
        "judgment-producer-kept" => {
            current.producers.insert(
                node(SELECT),
                ProducerDigest::derive(&profile("judge")).unwrap(),
            );
        }
        "missing-artifact" => {
            let elsewhere = ObjectWriter::new(&world.elsewhere).unwrap();
            let absent = elsewhere
                .blob(ArtifactKind::Json, br#"{"node":"written elsewhere"}"#)
                .unwrap();
            let lane = outputs
                .iter_mut()
                .find(|output| output.key.node == node(LANE_1))
                .unwrap();
            lane.artifacts[0] = absent;
        }
        "unreadable-artifact" => {
            reader = ObjectReader::new(&world.not_a_repository).unwrap();
        }
        "unavailable-lane-fact" => current.facts.retain(|fact| fact.source != ISSUE),
        "unchecked-artifacts" => inspected = false,
        "unavailable-and-invalid" => {
            current.facts.retain(|fact| fact.source != ISSUE);
            select_acceptance = REVISED_SELECT_ACCEPTANCE;
        }
        "rules-content" => replace_fact(
            &mut current,
            FactBinding::observe(RULES, "r2", b"every draft cites two sources").unwrap(),
        ),
        "new-request" => {
            let request = RequestKey::derive(
                &world.work,
                "write three drafts",
                &world.observed,
                &["comment-1"],
            )
            .unwrap();
            current.generation = GenerationId::of(&request);
        }
        "no-output" => {
            let select = output_of(&mut outputs, SELECT);
            outputs.remove(select);
        }
        "unbound-fact" => {
            let lane = output_of(&mut outputs, LANE_0);
            outputs[lane].facts.clear();
        }
        "doubly-bound-fact" => {
            let lane = output_of(&mut outputs, LANE_0);
            let again = outputs[lane].facts[0].clone();
            outputs[lane].facts.push(again);
        }
        "no-artifacts" => {
            let lane = output_of(&mut outputs, LANE_1);
            outputs[lane].artifacts.clear();
        }
        other => panic!("no scenario named {other}"),
    }
    Scenario {
        plan: plan(draft_model, select_acceptance),
        current,
        outputs,
        reader,
        inspected,
    }
}

fn run(scenario: &Scenario) -> Result<Assessment, ReuseError> {
    let checks = match scenario.inspected {
        true => ArtifactChecks::inspect(&scenario.reader, &scenario.outputs),
        false => ArtifactChecks::default(),
    };
    assess(
        &scenario.plan,
        &scenario.current,
        &scenario.outputs,
        &checks,
    )
}

fn verdict(reuse: &Reuse) -> &'static str {
    match reuse {
        Reuse::Valid => "valid",
        Reuse::Invalid { .. } => "invalid",
        Reuse::Unavailable { .. } => "unavailable",
    }
}

fn texts(reuse: &Reuse) -> Vec<String> {
    match reuse {
        Reuse::Valid => vec![],
        Reuse::Invalid { reasons } => reasons.clone(),
        Reuse::Unavailable { sources } => sources.clone(),
    }
}

fn exercise(input: Value) -> Value {
    let world = world();
    let mut table = BTreeMap::new();
    let mut reasons = BTreeMap::new();
    let mut permits = BTreeMap::new();
    let mut blocking = BTreeMap::new();
    let mut assessed = BTreeMap::new();
    for change in input["changes"].as_array().unwrap() {
        let change = change.as_str().unwrap();
        let assessment = run(&scenario(&world, change)).unwrap();
        let verdicts: BTreeMap<String, &str> = assessment
            .nodes()
            .iter()
            .map(|(node, reuse)| (node.as_str().to_string(), verdict(reuse)))
            .collect();
        let explained: BTreeMap<String, Vec<String>> = assessment
            .nodes()
            .iter()
            .map(|(node, reuse)| (node.as_str().to_string(), texts(reuse)))
            .collect();
        table.insert(change.to_string(), verdicts);
        reasons.insert(change.to_string(), explained);
        permits.insert(change.to_string(), assessment.permits_mutation());
        blocking.insert(change.to_string(), assessment.blocking().to_vec());
        assessed.insert(change.to_string(), assessment);
    }

    let nodes_with = |change: &str, wanted: &str| -> BTreeSet<String> {
        table.get(change).map_or_else(BTreeSet::new, |verdicts| {
            verdicts
                .iter()
                .filter(|(_, verdict)| **verdict == wanted)
                .map(|(node, _)| node.clone())
                .collect()
        })
    };
    let all_three = |change: &str| {
        table
            .get(change)
            .is_some_and(|verdicts| verdicts.len() == 3)
    };
    let all_valid = |change: &str| all_three(change) && nodes_with(change, "valid").len() == 3;
    let set = |nodes: &[&str]| -> BTreeSet<String> {
        nodes.iter().map(|node| node.to_string()).collect()
    };

    let generation_kept_by_unrelated_comment = {
        let unrelated = scenario(&world, "unrelated-comment");
        unrelated.current.generation == world.current.generation
    };
    let producer_digest_moved = {
        let moved = scenario(&world, "producer");
        let lane = moved
            .plan
            .nodes()
            .iter()
            .find(|descriptor| descriptor.path == node(LANE_0))
            .and_then(|descriptor| descriptor.producer);
        let bound = world
            .outputs
            .iter()
            .find(|output| output.key.node == node(LANE_0))
            .map(|output| output.producer);
        lane.is_some() && bound.is_some() && lane != bound
    };

    let dependent_invalidated = all_three("requirement")
        && nodes_with("requirement", "invalid") == set(&[LANE_0, SELECT])
        && all_three("candidate")
        && nodes_with("candidate", "invalid") == set(&[SELECT])
        && all_three("validator")
        && nodes_with("validator", "invalid") == set(&[SELECT]);
    let independent_retained = nodes_with("requirement", "valid") == set(&[LANE_1])
        && nodes_with("candidate", "valid") == set(&[LANE_0, LANE_1])
        && nodes_with("validator", "valid") == set(&[LANE_0, LANE_1]);
    let unavailable_blocks_mutation = all_three("unavailable-fact")
        && nodes_with("unavailable-fact", "unavailable") == set(&[SELECT])
        && permits.get("unavailable-fact") == Some(&false)
        && blocking
            .get("unavailable-fact")
            .is_some_and(|sources| sources.iter().any(|source| source.contains(RULES)))
        && {
            let control = run(&scenario(&world, "baseline")).unwrap();
            control.permits_mutation() && control.blocking().is_empty()
        };

    json!({
        "unrelated_retained": generation_kept_by_unrelated_comment && all_valid("unrelated-comment"),
        "same_content_retained": all_valid("same-content-new-revision"),
        "producer_retained": producer_digest_moved && all_valid("producer"),
        "dependent_invalidated": dependent_invalidated,
        "independent_retained": independent_retained,
        "unavailable_blocks_mutation": unavailable_blocks_mutation,
        "table": table,
        "reasons": reasons,
        "permits_mutation": permits,
        "blocking": blocking,
        "generation_kept_by_unrelated_comment": generation_kept_by_unrelated_comment,
        "producer_digest_moved": producer_digest_moved,
    })
}

fn exercise_refusals() -> Value {
    let world = world();
    let outcome = |result: Result<Assessment, ReuseError>| match result {
        Ok(_) => "assessed",
        Err(ReuseError::Plan(_)) => "plan",
        Err(ReuseError::MissingInput(_)) => "missing_input",
        Err(ReuseError::DuplicateFact(_)) => "duplicate_fact",
        Err(ReuseError::UnknownNode { .. }) => "unknown_node",
    };
    let mut measured = BTreeMap::new();

    let base = scenario(&world, "baseline");
    let checks = ArtifactChecks::inspect(&base.reader, &base.outputs);
    let doubled = Plan::new(
        Brief {
            text: "one".to_string(),
        },
        step("brief", Identity)
            .unwrap()
            .then("brief", Identity)
            .unwrap(),
    );
    let single = Plan::new(
        Brief {
            text: "one".to_string(),
        },
        step("brief", Identity)
            .unwrap()
            .then("again", Identity)
            .unwrap(),
    );
    let mut doubled_current = base.current.clone();
    doubled_current.inputs = BTreeMap::from([(node("brief"), input_digest("brief"))]);
    let mut single_current = doubled_current.clone();
    single_current
        .inputs
        .insert(node("again"), input_digest("again"));
    measured.insert(
        "duplicate-path",
        outcome(assess(&doubled, &doubled_current, &base.outputs, &checks)),
    );
    measured.insert(
        "duplicate-path-twin",
        outcome(assess(&single, &single_current, &base.outputs, &checks)),
    );

    let mut missing = base.current.clone();
    missing.inputs.remove(&node(LANE_1));
    measured.insert(
        "missing-input",
        outcome(assess(&base.plan, &missing, &base.outputs, &checks)),
    );
    measured.insert(
        "missing-input-twin",
        outcome(assess(&base.plan, &base.current, &base.outputs, &checks)),
    );

    let mut duplicated = base.current.clone();
    duplicated
        .facts
        .push(FactBinding::observe(RULES, "r9", b"another reading").unwrap());
    measured.insert(
        "duplicate-fact",
        outcome(assess(&base.plan, &duplicated, &base.outputs, &checks)),
    );
    let mut distinct = base.current.clone();
    distinct
        .facts
        .push(FactBinding::observe("repo/owners", "r9", b"another reading").unwrap());
    measured.insert(
        "duplicate-fact-twin",
        outcome(assess(&base.plan, &distinct, &base.outputs, &checks)),
    );

    let mut stray_input = base.current.clone();
    stray_input
        .inputs
        .insert(node("elsewhere"), input_digest("elsewhere"));
    measured.insert(
        "unknown-input",
        outcome(assess(&base.plan, &stray_input, &base.outputs, &checks)),
    );
    let mut known_input = base.current.clone();
    known_input
        .inputs
        .insert(node(LANE_1), input_digest("brief second"));
    measured.insert(
        "unknown-input-twin",
        outcome(assess(&base.plan, &known_input, &base.outputs, &checks)),
    );
    let judge = ProducerDigest::derive(&profile("judge")).unwrap();
    let mut stray_producer = base.current.clone();
    stray_producer.producers.insert(node("elsewhere"), judge);
    measured.insert(
        "unknown-producer",
        outcome(assess(&base.plan, &stray_producer, &base.outputs, &checks)),
    );
    let mut known_producer = base.current.clone();
    known_producer.producers.insert(node(SELECT), judge);
    measured.insert(
        "unknown-producer-twin",
        outcome(assess(&base.plan, &known_producer, &base.outputs, &checks)),
    );
    json!(measured)
}

struct Identity;

impl PureStep for Identity {
    type Input = Brief;
    type Output = Brief;

    fn requirements(&self) -> ContractRequirements {
        requirements(&[], "the brief passes through")
    }

    fn run(&self, input: Brief) -> Result<Brief, StepFailure> {
        Ok(input)
    }
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_settled_node_still_needs_the_facts_it_reads() {
    let work = WorkKey::derive("fiddle", &"jira:ISP-R9".parse::<InvocationRef>().unwrap()).unwrap();
    let generation = GenerationId::of(&RequestKey::derive(&work, "read", &[], &[]).unwrap());
    let plan = Plan::new("brief".to_string(), step("read", ReadsIssue).unwrap());
    let settled = BTreeSet::from([node("read")]);
    let assessed = |facts: Vec<FactBinding>| {
        let current = Current {
            generation,
            inputs: BTreeMap::from([(node("read"), input_digest("brief"))]),
            facts,
            producers: BTreeMap::new(),
        };
        assess_settled(&plan, &current, &[], &ArtifactChecks::default(), &settled)
            .unwrap()
            .nodes()[&node("read")]
            .clone()
    };
    assert_eq!(
        assessed(vec![]),
        Reuse::Unavailable {
            sources: vec!["fact `tracker/issue` required by node `read`".to_string()]
        }
    );
    assert_eq!(
        assessed(vec![
            FactBinding::observe("tracker/issue", "r1", b"body").unwrap()
        ]),
        Reuse::Valid
    );
}

struct ReadsIssue;

impl PureStep for ReadsIssue {
    type Input = String;
    type Output = String;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec!["tracker/issue".to_string()],
            authority: vec![],
            resources: vec![],
            acceptance: "the issue is read".to_string(),
        }
    }

    fn run(&self, input: String) -> Result<String, StepFailure> {
        Ok(input)
    }
}
