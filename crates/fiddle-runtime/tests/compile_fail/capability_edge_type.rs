use fiddle_runtime::factory::plan::{step, PureStep, StepFailure};
use fiddle_runtime::factory::registry::ContractRequirements;

fn requirements() -> ContractRequirements {
    ContractRequirements {
        facts: vec![],
        authority: vec![],
        resources: vec![],
        acceptance: "a fixture".to_string(),
    }
}

struct Name;

impl PureStep for Name {
    type Input = u64;
    type Output = String;

    fn requirements(&self) -> ContractRequirements {
        requirements()
    }

    fn run(&self, input: u64) -> Result<String, StepFailure> {
        Ok(input.to_string())
    }
}

struct Square;

impl PureStep for Square {
    type Input = u64;
    type Output = u64;

    fn requirements(&self) -> ContractRequirements {
        requirements()
    }

    fn run(&self, input: u64) -> Result<u64, StepFailure> {
        Ok(input * input)
    }
}

fn main() {
    let _ = step("name", Name).unwrap().then("square", Square);
}
