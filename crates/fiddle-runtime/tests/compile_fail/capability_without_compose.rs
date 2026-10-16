use fiddle_runtime::factory::registry::{Capability, ContractRequirements};

#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct EchoInput {
    text: String,
}

#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct EchoOutput {
    echoed: String,
}

#[derive(Capability)]
#[capability(id = "fixture.echo", version = 1, input = EchoInput, output = EchoOutput)]
struct Echo;

impl Echo {
    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "a fixture".to_string(),
        }
    }
}

fn main() {}
