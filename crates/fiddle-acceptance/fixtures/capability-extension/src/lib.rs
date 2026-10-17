use fiddle_runtime::core::{EffectName, HumanDecisionRequirement};
use fiddle_runtime::effect::{DynEffect, EffectDescriptor, EffectError, Executor, StepParams};
use fiddle_runtime::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::registry::{
    Capability, ContractRequirements, EffectAuthority, Registration, ResourceClaim,
};

pub const PUBLISH: &str = "fixture.publish";

pub const PUBLISH_EFFECT: EffectDescriptor = EffectDescriptor {
    name: PUBLISH,
    minimum: HumanDecisionRequirement::Human,
    construct: unshipped,
};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct EchoInput {
    pub text: String,
    pub times: u32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct EchoOutput {
    pub echoed: Vec<String>,
}

struct Repeat;

impl PureStep for Repeat {
    type Input = EchoInput;
    type Output = EchoOutput;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "the text is repeated the requested number of times".to_string(),
        }
    }

    fn run(&self, input: EchoInput) -> Result<EchoOutput, StepFailure> {
        Ok(EchoOutput {
            echoed: (0..input.times).map(|_| input.text.clone()).collect(),
        })
    }
}

#[derive(Capability)]
#[capability(id = "fixture.echo", version = 1, input = EchoInput, output = EchoOutput)]
pub struct Echo;

impl Echo {
    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec!["fixture.text".to_string()],
            authority: vec![EffectAuthority {
                effect: EffectName::shipped(PUBLISH),
                minimum: HumanDecisionRequirement::Human,
            }],
            resources: vec![ResourceClaim {
                resource: "fixture.slot".to_string(),
                units: 1,
            }],
            acceptance: "the text is echoed the requested number of times".to_string(),
        }
    }

    fn compose(&self, input: EchoInput) -> Result<Plan<EchoOutput>, PlanError> {
        Ok(Plan::new(input, step("repeat", Repeat)?))
    }
}

pub fn registrations() -> Vec<Registration> {
    vec![Registration::new(|| Ok(Echo))]
}

fn unshipped(
    _executor: &Executor<'_>,
    _params: &StepParams,
) -> Result<Box<dyn DynEffect>, EffectError> {
    Err(EffectError::Unbuildable {
        kind: EffectName::shipped(PUBLISH),
        reason: "the extension fixture declares this effect and performs no operation".to_string(),
    })
}
