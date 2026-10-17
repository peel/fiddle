use std::process::ExitCode;

use fiddle_runtime::effect::{install, registered, EffectDescriptor};
use fiddle_runtime::factory::registry::{CapabilityRegistry, Registered};
use serde_json::{json, Value};

static EFFECTS: &[EffectDescriptor] = &[capability_extension::PUBLISH_EFFECT];

const USAGE: &str = "usage: capability-extension list | describe <id> | compose <id> <input-json>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(answer) => {
            println!("{answer:#}");
            ExitCode::SUCCESS
        }
        Err(refusal) => {
            eprintln!("{refusal}");
            ExitCode::from(2)
        }
    }
}

fn run(args: &[String]) -> Result<Value, String> {
    install(EFFECTS).map_err(|error| error.to_string())?;
    let registry =
        CapabilityRegistry::assemble(capability_extension::registrations(), &registered())
            .map_err(|error| error.to_string())?;
    match args {
        [command] if command == "list" => Ok(Value::Array(
            registry.capabilities().map(described).collect(),
        )),
        [command, id] if command == "describe" => registry
            .describe(id)
            .map(described)
            .ok_or_else(|| format!("no linked capability is named `{id}`")),
        [command, id, input] if command == "compose" => {
            let input: Value = serde_json::from_str(input).map_err(|error| error.to_string())?;
            let plan = registry
                .compose(id, input)
                .map_err(|error| error.to_string())?;
            let nodes: Vec<&str> = plan.nodes().iter().map(|node| node.path.as_str()).collect();
            let nodes = json!(nodes);
            let ran = plan.run().map_err(|error| error.to_string())?;
            let executed: Vec<&str> = ran.executed.iter().map(|node| node.as_str()).collect();
            Ok(json!({"nodes": nodes, "executed": executed, "output": ran.output}))
        }
        _ => Err(USAGE.to_string()),
    }
}

fn described(entry: &Registered) -> Value {
    let descriptor = entry.descriptor();
    let requirements = &descriptor.requirements;
    json!({
        "id": descriptor.id.0,
        "revision": descriptor.revision,
        "contract": entry.contract().0.to_string(),
        "input_schema": descriptor.input_schema,
        "output_schema": descriptor.output_schema,
        "facts": requirements.facts,
        "authority": requirements
            .authority
            .iter()
            .map(|entry| json!({"effect": entry.effect.as_str(), "minimum": format!("{:?}", entry.minimum)}))
            .collect::<Vec<_>>(),
        "resources": requirements
            .resources
            .iter()
            .map(|claim| json!({"resource": claim.resource, "units": claim.units}))
            .collect::<Vec<_>>(),
        "acceptance": requirements.acceptance,
    })
}
