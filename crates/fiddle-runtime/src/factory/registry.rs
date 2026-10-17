use std::any::Any;
use std::collections::BTreeMap;

use fiddle_core::{
    CapabilityId, DefinitionContract, DefinitionDigest, EffectName, HumanDecisionRequirement,
};
use serde_json::Value;

pub use fiddle_macros::Capability;

use super::plan::{schema_of, Payload, Plan, PlanError};
use super::validate::canonical_schema;
use crate::effect::EffectDescriptor;

const CAPABILITY: &str = "capability";
const NO_AUTHORITY: &str = "none";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectAuthority {
    pub effect: EffectName,
    pub minimum: HumanDecisionRequirement,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceClaim {
    pub resource: String,
    pub units: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContractRequirements {
    pub facts: Vec<String>,
    pub authority: Vec<EffectAuthority>,
    pub resources: Vec<ResourceClaim>,
    pub acceptance: String,
}

impl ContractRequirements {
    pub fn definition(
        &self,
        step_kind: &str,
        input_schema: &Value,
        output_schema: &Value,
    ) -> Result<DefinitionDigest, PlanError> {
        let contract = DefinitionContract {
            step_kind: step_kind.to_string(),
            input_schema: canonical_schema(input_schema)?.to_string(),
            output_schema: canonical_schema(output_schema)?.to_string(),
            required_facts: self.facts.clone(),
            minimum_authority: self.minimum_authority()?,
            acceptance: self.acceptance.clone(),
        };
        Ok(DefinitionDigest::derive(&contract)?)
    }

    fn minimum_authority(&self) -> Result<String, PlanError> {
        let mut minimums = BTreeMap::new();
        for entry in &self.authority {
            let minimum = match entry.minimum {
                HumanDecisionRequirement::Automatic => "automatic",
                HumanDecisionRequirement::Human => "human",
            };
            if minimums.insert(entry.effect.as_str(), minimum).is_some() {
                return Err(PlanError::DuplicateAuthority(entry.effect.to_string()));
            }
        }
        match minimums.is_empty() {
            true => Ok(NO_AUTHORITY.to_string()),
            false => Ok(minimums
                .iter()
                .map(|(effect, minimum)| format!("{effect}={minimum}"))
                .collect::<Vec<_>>()
                .join(",")),
        }
    }
}

pub type Compose = fn(&dyn Any, Value) -> Result<Plan<Value>, PlanError>;

#[derive(Clone, Debug)]
pub struct CapabilityDescriptor {
    pub id: CapabilityId,
    pub revision: u32,
    pub input_schema: Value,
    pub output_schema: Value,
    pub requirements: ContractRequirements,
    pub compose: Compose,
}

impl PartialEq for CapabilityDescriptor {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.revision == other.revision
            && self.input_schema == other.input_schema
            && self.output_schema == other.output_schema
            && self.requirements == other.requirements
    }
}

impl CapabilityDescriptor {
    pub fn of<C: CapabilityDefinition>(
        id: CapabilityId,
        revision: u32,
        requirements: ContractRequirements,
    ) -> CapabilityDescriptor {
        CapabilityDescriptor {
            id,
            revision,
            input_schema: schema_of::<C::Input>(),
            output_schema: schema_of::<C::Output>(),
            requirements,
            compose: compose_erased::<C>,
        }
    }

    pub fn contract(&self) -> Result<DefinitionDigest, PlanError> {
        self.requirements
            .definition(CAPABILITY, &self.input_schema, &self.output_schema)
    }
}

pub trait CapabilityDefinition: Send + Sync + 'static {
    type Input: Payload;
    type Output: Payload;

    fn compose(&self, input: Self::Input) -> Result<Plan<Self::Output>, PlanError>;

    fn descriptor() -> CapabilityDescriptor
    where
        Self: Sized;
}

fn compose_erased<C: CapabilityDefinition>(
    capability: &dyn Any,
    input: Value,
) -> Result<Plan<Value>, PlanError> {
    let capability = capability
        .downcast_ref::<C>()
        .ok_or_else(|| PlanError::WiringMismatch(std::any::type_name::<C>().to_string()))?;
    let input: C::Input = serde_json::from_value(input)
        .map_err(|error| PlanError::BoundaryInput(error.to_string()))?;
    Ok(capability.compose(input)?.erase())
}

type Construct = Box<dyn Fn() -> Result<Box<dyn Any + Send + Sync>, String> + Send + Sync>;

pub struct Registration {
    descriptor: CapabilityDescriptor,
    construct: Construct,
}

impl Registration {
    pub fn new<C: CapabilityDefinition>(
        construct: impl Fn() -> Result<C, String> + Send + Sync + 'static,
    ) -> Registration {
        Registration {
            descriptor: C::descriptor(),
            construct: Box::new(move || {
                construct().map(|capability| Box::new(capability) as Box<dyn Any + Send + Sync>)
            }),
        }
    }

    pub fn descriptor(&self) -> &CapabilityDescriptor {
        &self.descriptor
    }
}

pub struct Registered {
    descriptor: CapabilityDescriptor,
    contract: DefinitionDigest,
    construct: Construct,
}

impl Registered {
    pub fn descriptor(&self) -> &CapabilityDescriptor {
        &self.descriptor
    }

    pub fn contract(&self) -> &DefinitionDigest {
        &self.contract
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum AssemblyError {
    #[error("`{id}` is declared by more than one linked capability")]
    DuplicateId { id: String },

    #[error(
        "`{capability}` names the effect `{effect}`, and no linked effect descriptor holds it"
    )]
    UnknownEffect { capability: String, effect: String },

    #[error("`{capability}` declares a contract that does not derive: {source}")]
    Contract {
        capability: String,
        source: PlanError,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum DispatchError {
    #[error("no linked capability is named `{id}`")]
    Unknown { id: String },

    #[error("`{capability}` could not be constructed: {reason}")]
    Construction { capability: String, reason: String },

    #[error(transparent)]
    Compose(#[from] PlanError),
}

pub struct CapabilityRegistry {
    entries: BTreeMap<&'static str, Registered>,
}

impl CapabilityRegistry {
    pub fn assemble(
        registrations: Vec<Registration>,
        effects: &[&EffectDescriptor],
    ) -> Result<CapabilityRegistry, AssemblyError> {
        let mut entries = BTreeMap::new();
        for Registration {
            descriptor,
            construct,
        } in registrations
        {
            let id = descriptor.id.0;
            if entries.contains_key(id) {
                return Err(AssemblyError::DuplicateId { id: id.to_string() });
            }
            if let Some(unknown) = descriptor.requirements.authority.iter().find(|entry| {
                !effects
                    .iter()
                    .any(|effect| effect.name == entry.effect.as_str())
            }) {
                return Err(AssemblyError::UnknownEffect {
                    capability: id.to_string(),
                    effect: unknown.effect.to_string(),
                });
            }
            let contract = descriptor
                .contract()
                .map_err(|source| AssemblyError::Contract {
                    capability: id.to_string(),
                    source,
                })?;
            entries.insert(
                id,
                Registered {
                    descriptor,
                    contract,
                    construct,
                },
            );
        }
        Ok(CapabilityRegistry { entries })
    }

    pub fn describe(&self, id: &str) -> Option<&Registered> {
        self.entries.get(id)
    }

    pub fn capabilities(&self) -> impl Iterator<Item = &Registered> {
        self.entries.values()
    }

    pub fn compose(&self, id: &str, input: Value) -> Result<Plan<Value>, DispatchError> {
        let entry = self
            .describe(id)
            .ok_or_else(|| DispatchError::Unknown { id: id.to_string() })?;
        let capability = (entry.construct)().map_err(|reason| DispatchError::Construction {
            capability: id.to_string(),
            reason,
        })?;
        Ok((entry.descriptor.compose)(capability.as_ref(), input)?)
    }
}
