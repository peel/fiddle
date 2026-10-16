use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use fiddle_runtime::core::{CapabilityId, DefinitionDigest};
use fiddle_runtime::factory::plan::{
    branch, fan_out, repeat, step, Flow, Plan, PlanError, PureStep, StepFailure,
};
use fiddle_runtime::factory::registry::{
    CapabilityDefinition, CapabilityDescriptor, ContractRequirements,
};
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Job {
    text: String,
    repeat_bound: u32,
    fan_out_bound: u32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Verdict {
    parity: String,
    value: u64,
}

fn pure(acceptance: &str) -> ContractRequirements {
    ContractRequirements {
        facts: vec![],
        authority: vec![],
        resources: vec![],
        acceptance: acceptance.to_string(),
    }
}

struct Counted<F> {
    calls: Arc<AtomicUsize>,
    apply: F,
    acceptance: &'static str,
}

macro_rules! counted_step {
    ($name:ident, $input:ty, $output:ty) => {
        struct $name(Counted<fn($input) -> $output>);

        impl PureStep for $name {
            type Input = $input;
            type Output = $output;

            fn requirements(&self) -> ContractRequirements {
                pure(self.0.acceptance)
            }

            fn run(&self, input: $input) -> Result<$output, StepFailure> {
                self.0.calls.fetch_add(1, Ordering::SeqCst);
                Ok((self.0.apply)(input))
            }
        }

        impl $name {
            fn new(
                calls: &Arc<AtomicUsize>,
                acceptance: &'static str,
                apply: fn($input) -> $output,
            ) -> Self {
                $name(Counted {
                    calls: Arc::clone(calls),
                    apply,
                    acceptance,
                })
            }
        }
    };
}

counted_step!(Measure, Job, u64);
counted_step!(Double, u64, u64);
counted_step!(Digits, u64, Vec<u64>);
counted_step!(Square, u64, u64);
counted_step!(Sum, Vec<u64>, u64);
counted_step!(Label, u64, Verdict);

fn digits(value: u64) -> Vec<u64> {
    value
        .to_string()
        .chars()
        .map(|c| u64::from(c.to_digit(10).unwrap_or(0)))
        .collect()
}

fn even(value: &u64) -> bool {
    value.is_multiple_of(2)
}

fn grown(value: &u64) -> bool {
    *value >= 20
}

struct Pipeline {
    calls: Arc<AtomicUsize>,
}

impl Pipeline {
    fn flow(&self, job: &Job) -> Result<Flow<Job, Verdict>, PlanError> {
        let calls = &self.calls;
        let measure = step(
            "measure",
            Measure::new(calls, "the text length is counted", |job| {
                job.text.len() as u64
            }),
        )?;
        let grow = repeat(
            "grow",
            job.repeat_bound,
            step("double", Double::new(calls, "the value doubles", |v| v * 2))?,
            grown,
        )?;
        let split = step("split", Digits::new(calls, "the digits are listed", digits))?;
        let squares = fan_out(
            "lanes",
            job.fan_out_bound,
            step(
                "square",
                Square::new(calls, "the digit is squared", |v| v * v),
            )?,
        )?
        .join(
            "sum",
            Sum::new(calls, "the squares are summed", |v| v.iter().sum()),
        )?;
        let route = branch(
            "route",
            even,
            step(
                "even",
                Label::new(calls, "an even value is labelled", |value| Verdict {
                    parity: "even".to_string(),
                    value,
                }),
            )?,
            step(
                "odd",
                Label::new(calls, "an odd value is labelled", |value| Verdict {
                    parity: "odd".to_string(),
                    value,
                }),
            )?,
        )?;
        Ok(measure
            .sequence(grow)
            .sequence(split)
            .sequence(squares)
            .sequence(route))
    }
}

impl CapabilityDefinition for Pipeline {
    type Input = Job;
    type Output = Verdict;

    fn compose(&self, input: Job) -> Result<Plan<Verdict>, PlanError> {
        let flow = self.flow(&input)?;
        Ok(Plan::new(input, flow))
    }

    fn descriptor() -> CapabilityDescriptor {
        CapabilityDescriptor::of::<Pipeline>(
            CapabilityId("fixture.pipeline"),
            1,
            pure("the verdict labels the parity of the summed squares"),
        )
    }
}

fn oracle(job: &Job) -> Option<Verdict> {
    let mut value = job.text.len() as u64;
    let mut reached = false;
    for _ in 0..job.repeat_bound {
        value *= 2;
        if value >= 20 {
            reached = true;
            break;
        }
    }
    let lanes = digits(value);
    match reached && lanes.len() <= job.fan_out_bound as usize {
        true => {
            let sum: u64 = lanes.iter().map(|d| d * d).sum();
            Some(Verdict {
                parity: if sum.is_multiple_of(2) { "even" } else { "odd" }.to_string(),
                value: sum,
            })
        }
        false => None,
    }
}

fn schema<T: schemars::JsonSchema>() -> Value {
    schemars::schema_for!(T).to_value()
}

fn exercise(input: Value) -> Value {
    let repeat_bound = input["repeat_bound"].as_u64().unwrap() as u32;
    let fan_out_bound = input["fan_out_bound"].as_u64().unwrap() as u32;
    let invalid_bound = input["invalid_bound"].as_u64().unwrap() as u32;
    let job = Job {
        text: "hello".to_string(),
        repeat_bound,
        fan_out_bound,
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let pipeline = Pipeline {
        calls: Arc::clone(&calls),
    };

    let descriptor = Pipeline::descriptor();
    let plan = pipeline.compose(job.clone()).unwrap();
    let erased = (descriptor.compose)(&pipeline, serde_json::to_value(&job).unwrap()).unwrap();
    let zero_repeat = pipeline.compose(Job {
        repeat_bound: invalid_bound,
        ..job.clone()
    });
    let zero_fan_out = pipeline.compose(Job {
        fan_out_bound: invalid_bound,
        ..job.clone()
    });
    let calls_during_construction = calls.load(Ordering::SeqCst);

    let nodes = plan.nodes().to_vec();
    let paths: Vec<String> = nodes.iter().map(|n| n.path.as_str().to_string()).collect();
    let unique: BTreeSet<&String> = paths.iter().collect();
    let declared = 1 + repeat_bound as usize + 1 + fan_out_bound as usize + 1 + 2;

    let schemas_match = nodes.iter().all(|node| {
        let (input_schema, output_schema) = match node.path.as_str() {
            "measure" => (schema::<Job>(), schema::<u64>()),
            "split" => (schema::<u64>(), schema::<Vec<u64>>()),
            "sum" => (schema::<Vec<u64>>(), schema::<u64>()),
            "route/then/even" | "route/else/odd" => (schema::<u64>(), schema::<Verdict>()),
            _ => (schema::<u64>(), schema::<u64>()),
        };
        node.input_schema == input_schema && node.output_schema == output_schema
    }) && descriptor.input_schema == schema::<Job>()
        && descriptor.output_schema == schema::<Verdict>();
    let edges_typed = nodes.iter().all(|node| {
        node.depends_on.iter().all(|dependency| {
            let upstream = nodes.iter().find(|n| &n.path == dependency).unwrap();
            match node.path.as_str() {
                "sum" => upstream.output_schema == schema::<u64>(),
                lane if lane.starts_with("lanes/") => {
                    upstream.output_schema == schema::<Vec<u64>>()
                }
                _ => upstream.output_schema == node.input_schema,
            }
        })
    });
    let definitions: HashSet<DefinitionDigest> = nodes.iter().map(|n| n.definition).collect();

    let ran = plan.run().unwrap();
    let typed: Verdict = ran.output;
    let calls_after_run = calls.load(Ordering::SeqCst);
    let ran_erased = erased.run().unwrap();
    let executed: Vec<String> = ran
        .executed
        .iter()
        .map(|n| n.as_str().to_string())
        .collect();

    let exhausted = pipeline
        .compose(Job {
            repeat_bound: 1,
            ..job.clone()
        })
        .unwrap()
        .run();
    let excess = pipeline
        .compose(Job {
            fan_out_bound: 1,
            ..job.clone()
        })
        .unwrap()
        .run();
    let malformed = (descriptor.compose)(&pipeline, json!({"text": 5}));

    json!({
        "typed_output_preserved": Some(&typed) == oracle(&job).as_ref()
            && ran_erased.output == serde_json::to_value(&typed).unwrap(),
        "finite_nodes": nodes.len() == declared
            && unique.len() == nodes.len()
            && executed.iter().all(|path| unique.contains(path))
            && executed.len() < nodes.len(),
        "zero_bound_rejected": matches!(zero_repeat, Err(PlanError::ZeroBound { construct: "repeat", .. }))
            && matches!(zero_fan_out, Err(PlanError::ZeroBound { construct: "fan_out", .. })),
        "io_during_construction": calls_during_construction != 0,
        "steps_ran_on_run": calls_after_run == executed.len(),
        "descriptor_schemas_match": schemas_match && edges_typed,
        "definitions_distinct": definitions.len() == 7,
        "contract_digest_derived": descriptor.contract().is_ok(),
        "exhausted_repeat_refused": matches!(exhausted, Err(PlanError::RepeatExhausted { bound: 1, .. })),
        "excess_fan_out_refused": matches!(excess, Err(PlanError::FanOutExceeded { bound: 1, items: 2, .. })),
        "boundary_input_refused": matches!(malformed, Err(PlanError::BoundaryInput(_))),
        "executed": executed,
        "paths": paths,
    })
}

#[test]
fn introduce_typed_execution_contracts_and_bounded_composition_primitives() {
    let measured = exercise(json!({"repeat_bound":2,"fan_out_bound":3,"invalid_bound":0}));
    assert_eq!(measured["typed_output_preserved"], json!(true));
    assert_eq!(measured["finite_nodes"], json!(true));
    assert_eq!(measured["zero_bound_rejected"], json!(true));
    assert_eq!(measured["io_during_construction"], json!(false));
}

#[test]
fn the_expanded_plan_names_every_bounded_node_and_runs_only_the_taken_ones() {
    let measured = exercise(json!({"repeat_bound":2,"fan_out_bound":3,"invalid_bound":0}));
    assert_eq!(measured["steps_ran_on_run"], json!(true), "{measured:#}");
    assert_eq!(measured["descriptor_schemas_match"], json!(true));
    assert_eq!(measured["definitions_distinct"], json!(true));
    assert_eq!(measured["contract_digest_derived"], json!(true));
    assert_eq!(measured["exhausted_repeat_refused"], json!(true));
    assert_eq!(measured["excess_fan_out_refused"], json!(true));
    assert_eq!(measured["boundary_input_refused"], json!(true));
    assert_eq!(
        measured["paths"],
        json!([
            "measure",
            "grow/0/double",
            "grow/1/double",
            "split",
            "lanes/0/square",
            "lanes/1/square",
            "lanes/2/square",
            "sum",
            "route/then/even",
            "route/else/odd"
        ])
    );
    assert_eq!(
        measured["executed"],
        json!([
            "measure",
            "grow/0/double",
            "grow/1/double",
            "split",
            "lanes/0/square",
            "lanes/1/square",
            "sum",
            "route/then/even"
        ])
    );
}
