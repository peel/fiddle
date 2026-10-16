use std::any::Any;
use std::panic;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use fiddle_runtime::core::{CapabilityId, EffectName, HumanDecisionRequirement};
use fiddle_runtime::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::registry::{
    Capability, CapabilityDefinition, CapabilityDescriptor, ContractRequirements, EffectAuthority,
    ResourceClaim,
};
use serde_json::{json, Value};

const MALFORMED_DECLARATIONS: [&str; 5] = [
    "tests/compile_fail/capability_missing_input.rs",
    "tests/compile_fail/capability_unknown_key.rs",
    "tests/compile_fail/capability_duplicate_metadata.rs",
    "tests/compile_fail/capability_bad_compose.rs",
    "tests/compile_fail/capability_without_compose.rs",
];

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct EchoInput {
    text: String,
    times: u32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct EchoOutput {
    echoed: Vec<String>,
}

fn echo_requirements() -> ContractRequirements {
    ContractRequirements {
        facts: vec!["fixture.text".to_string()],
        authority: vec![EffectAuthority {
            effect: EffectName::parse("fixture.publish").unwrap(),
            minimum: HumanDecisionRequirement::Human,
        }],
        resources: vec![ResourceClaim {
            resource: "fixture.slot".to_string(),
            units: 1,
        }],
        acceptance: "the text is echoed the requested number of times".to_string(),
    }
}

struct Repeat {
    calls: Arc<AtomicUsize>,
    transform: fn(&str) -> String,
}

impl PureStep for Repeat {
    type Input = EchoInput;
    type Output = Vec<String>;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "the text is repeated".to_string(),
        }
    }

    fn run(&self, input: EchoInput) -> Result<Vec<String>, StepFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok((0..input.times)
            .map(|_| (self.transform)(&input.text))
            .collect())
    }
}

struct Wrap {
    calls: Arc<AtomicUsize>,
}

impl PureStep for Wrap {
    type Input = Vec<String>;
    type Output = EchoOutput;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "the repeats are wrapped".to_string(),
        }
    }

    fn run(&self, input: Vec<String>) -> Result<EchoOutput, StepFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(EchoOutput { echoed: input })
    }
}

fn echo_plan(
    calls: &Arc<AtomicUsize>,
    input: EchoInput,
    transform: fn(&str) -> String,
) -> Result<Plan<EchoOutput>, PlanError> {
    let flow = step(
        "repeat",
        Repeat {
            calls: Arc::clone(calls),
            transform,
        },
    )?
    .then(
        "wrap",
        Wrap {
            calls: Arc::clone(calls),
        },
    )?;
    Ok(Plan::new(input, flow))
}

fn verbatim(text: &str) -> String {
    text.to_string()
}

fn shouted(text: &str) -> String {
    text.to_uppercase()
}

#[derive(Capability)]
#[capability(id = "fixture.echo", version = 1, input = EchoInput, output = EchoOutput)]
struct Echo {
    calls: Arc<AtomicUsize>,
}

impl Echo {
    fn requirements() -> ContractRequirements {
        echo_requirements()
    }

    fn compose(&self, input: EchoInput) -> Result<Plan<EchoOutput>, PlanError> {
        echo_plan(&self.calls, input, verbatim)
    }
}

struct HandwrittenEcho {
    calls: Arc<AtomicUsize>,
}

impl CapabilityDefinition for HandwrittenEcho {
    type Input = EchoInput;
    type Output = EchoOutput;

    fn compose(&self, input: EchoInput) -> Result<Plan<EchoOutput>, PlanError> {
        echo_plan(&self.calls, input, verbatim)
    }

    fn descriptor() -> CapabilityDescriptor {
        CapabilityDescriptor {
            id: CapabilityId("fixture.echo"),
            revision: 1,
            input_schema: schemars::schema_for!(EchoInput).to_value(),
            output_schema: schemars::schema_for!(EchoOutput).to_value(),
            requirements: echo_requirements(),
            compose: handwritten_compose,
        }
    }
}

fn handwritten_compose(capability: &dyn Any, input: Value) -> Result<Plan<Value>, PlanError> {
    let capability = capability
        .downcast_ref::<HandwrittenEcho>()
        .ok_or_else(|| PlanError::WiringMismatch("HandwrittenEcho".to_string()))?;
    let input: EchoInput = serde_json::from_value(input)
        .map_err(|error| PlanError::BoundaryInput(error.to_string()))?;
    Ok(capability.compose(input)?.erase())
}

#[derive(Capability)]
#[capability(id = "fixture.echo", version = 1, input = EchoInput, output = EchoOutput)]
struct ShoutingEcho {
    calls: Arc<AtomicUsize>,
}

impl ShoutingEcho {
    fn requirements() -> ContractRequirements {
        echo_requirements()
    }

    fn compose(&self, input: EchoInput) -> Result<Plan<EchoOutput>, PlanError> {
        echo_plan(&self.calls, input, shouted)
    }
}

#[derive(Capability)]
#[capability(id = "fixture.echo", version = 2, input = EchoInput, output = EchoOutput)]
struct RevisedEcho;

impl RevisedEcho {
    fn requirements() -> ContractRequirements {
        echo_requirements()
    }

    fn compose(&self, input: EchoInput) -> Result<Plan<EchoOutput>, PlanError> {
        echo_plan(&Arc::new(AtomicUsize::new(0)), input, verbatim)
    }
}

#[derive(Capability)]
#[capability(id = "fixture.reply", version = 1, input = EchoInput, output = Vec<String>)]
struct Reply;

impl Reply {
    fn requirements() -> ContractRequirements {
        echo_requirements()
    }

    fn compose(&self, input: EchoInput) -> Result<Plan<Vec<String>>, PlanError> {
        let flow = step(
            "repeat",
            Repeat {
                calls: Arc::new(AtomicUsize::new(0)),
                transform: verbatim,
            },
        )?;
        Ok(Plan::new(input, flow))
    }
}

fn wired<C: CapabilityDefinition<Input = EchoInput, Output = EchoOutput>>() {}

struct Behaviour {
    nodes: Vec<fiddle_runtime::factory::plan::NodeDescriptor>,
    output: Value,
    executed: Vec<String>,
    calls_while_composing: usize,
    calls_after_run: usize,
}

fn behaviour(
    descriptor: &CapabilityDescriptor,
    instance: &dyn Any,
    calls: &Arc<AtomicUsize>,
    input: &Value,
) -> Behaviour {
    let plan = (descriptor.compose)(instance, input.clone()).unwrap();
    let nodes = plan.nodes().to_vec();
    let calls_while_composing = calls.load(Ordering::SeqCst);
    let ran = plan.run().unwrap();
    Behaviour {
        nodes,
        output: ran.output,
        executed: ran
            .executed
            .iter()
            .map(|node| node.as_str().to_string())
            .collect(),
        calls_while_composing,
        calls_after_run: calls.load(Ordering::SeqCst),
    }
}

fn behaves_alike(left: &Behaviour, right: &Behaviour) -> bool {
    left.nodes == right.nodes && left.output == right.output && left.executed == right.executed
}

fn malformed_declarations_fail_to_compile() -> bool {
    panic::catch_unwind(|| {
        let cases = trybuild::TestCases::new();
        for declaration in MALFORMED_DECLARATIONS {
            cases.compile_fail(declaration);
        }
    })
    .is_ok()
}

fn measure_wiring(input: &Value) -> Value {
    let id = input["id"].as_str().unwrap();
    let version = input["version"].as_u64().unwrap();
    let boundary = json!({"text": "hi", "times": 3});
    wired::<Echo>();

    let generated_calls = Arc::new(AtomicUsize::new(0));
    let handwritten_calls = Arc::new(AtomicUsize::new(0));
    let echo = Echo {
        calls: Arc::clone(&generated_calls),
    };
    let handwritten_echo = HandwrittenEcho {
        calls: Arc::clone(&handwritten_calls),
    };

    let generated = Echo::descriptor();
    let handwritten = HandwrittenEcho::descriptor();
    let calls_while_describing =
        generated_calls.load(Ordering::SeqCst) + handwritten_calls.load(Ordering::SeqCst);

    let metadata_equal = generated == handwritten
        && generated.id.0 == id
        && u64::from(generated.revision) == version
        && generated.requirements == echo_requirements()
        && generated.contract() == handwritten.contract()
        && generated.contract().is_ok();

    let generated_run = behaviour(&generated, &echo, &generated_calls, &boundary);
    let handwritten_run = behaviour(
        &handwritten,
        &handwritten_echo,
        &handwritten_calls,
        &boundary,
    );
    let typed = CapabilityDefinition::compose(
        &echo,
        EchoInput {
            text: "hi".to_string(),
            times: 3,
        },
    )
    .unwrap()
    .run()
    .unwrap()
    .output;
    let impostor = (generated.compose)(&handwritten_echo, boundary.clone());
    let malformed_boundary = (generated.compose)(&echo, json!({"text": 5}));

    let schemas_match_types = generated.input_schema == schemars::schema_for!(EchoInput).to_value()
        && generated.output_schema == schemars::schema_for!(EchoOutput).to_value()
        && generated.input_schema != generated.output_schema;

    json!({
        "generated_equals_handwritten": metadata_equal
            && behaves_alike(&generated_run, &handwritten_run)
            && serde_json::to_value(&typed).unwrap() == generated_run.output,
        "schemas_match_types": schemas_match_types,
        "hidden_io": calls_while_describing != 0
            || generated_run.calls_while_composing != 0
            || handwritten_run.calls_while_composing != 0,
        "steps_ran_on_run": generated_run.calls_after_run == generated_run.executed.len()
            && handwritten_run.calls_after_run == handwritten_run.executed.len(),
        "impostor_refused": matches!(impostor, Err(PlanError::WiringMismatch(ref name)) if name.ends_with("::Echo")),
        "boundary_input_refused": matches!(malformed_boundary, Err(PlanError::BoundaryInput(_))),
        "output": generated_run.output,
        "typed_output": typed,
        "executed": generated_run.executed,
    })
}

fn exercise(input: Value) -> Value {
    let mut measured = measure_wiring(&input);
    measured["malformed_declaration_compile_fails"] =
        json!(malformed_declarations_fail_to_compile());
    measured
}

#[test]
fn generate_capability_descriptors_and_wiring_with_a_derive() {
    let measured = exercise(json!({"id":"fixture.echo","version":1}));
    assert_eq!(measured["generated_equals_handwritten"], json!(true));
    assert_eq!(measured["schemas_match_types"], json!(true));
    assert_eq!(measured["malformed_declaration_compile_fails"], json!(true));
    assert_eq!(measured["hidden_io"], json!(false));
}

#[test]
fn generated_wiring_composes_through_the_declared_function_and_its_types() {
    let measured = measure_wiring(&json!({"id":"fixture.echo","version":1}));
    assert_eq!(measured["steps_ran_on_run"], json!(true), "{measured:#}");
    assert_eq!(measured["impostor_refused"], json!(true));
    assert_eq!(measured["boundary_input_refused"], json!(true));
    assert_eq!(measured["output"], json!({"echoed": ["hi", "hi", "hi"]}));
    assert_eq!(measured["typed_output"], measured["output"]);
    assert_eq!(measured["executed"], json!(["repeat", "wrap"]));
}

#[test]
fn a_declaration_that_differs_from_the_handwritten_one_is_told_apart() {
    let handwritten = HandwrittenEcho::descriptor();
    let handwritten_calls = Arc::new(AtomicUsize::new(0));
    let handwritten_run = behaviour(
        &handwritten,
        &HandwrittenEcho {
            calls: Arc::clone(&handwritten_calls),
        },
        &handwritten_calls,
        &json!({"text": "hi", "times": 2}),
    );

    let shouting_calls = Arc::new(AtomicUsize::new(0));
    let shouting = ShoutingEcho::descriptor();
    let shouting_run = behaviour(
        &shouting,
        &ShoutingEcho {
            calls: Arc::clone(&shouting_calls),
        },
        &shouting_calls,
        &json!({"text": "hi", "times": 2}),
    );
    assert_eq!(shouting, handwritten);
    assert!(!behaves_alike(&shouting_run, &handwritten_run));
    assert_eq!(shouting_run.output, json!({"echoed": ["HI", "HI"]}));
    assert_eq!(shouting_run.nodes, handwritten_run.nodes);

    let revised = RevisedEcho::descriptor();
    assert_ne!(revised, handwritten);
    assert_eq!(revised.revision, 2);
    assert_eq!(
        CapabilityDescriptor {
            revision: 1,
            ..revised
        },
        handwritten
    );

    let reply = Reply::descriptor();
    assert_ne!(reply, handwritten);
    assert_eq!(reply.id, CapabilityId("fixture.reply"));
    assert_eq!(reply.input_schema, handwritten.input_schema);
    assert_eq!(
        reply.output_schema,
        schemars::schema_for!(Vec<String>).to_value()
    );
    assert_ne!(reply.output_schema, handwritten.output_schema);
    assert_ne!(reply.contract(), handwritten.contract());
}
