use fiddle_runtime::factory::plan::{Plan, PlanError};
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
#[capability(
    id = "fixture.echo",
    version = 1,
    input = EchoInput,
    output = EchoOutput,
    fallback = Either<u32, &'static str>
)]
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

    fn compose(&self, input: EchoInput) -> Result<Plan<EchoOutput>, PlanError> {
        let _ = input;
        unimplemented!()
    }
}

fn main() {}
