use fiddle_core::decision::InterpretedHumanDecision;
use fiddle_core::{effect_id, payload_hash, Digest, EffectId, EffectName, PayloadHash};

use super::decision::Approval;
use super::effect_delivery::Fault;
use crate::effect::ResolvedDecision;

const CARRIED: &str = "legacy.approval";

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct LegacyIdentity {
    pub project: String,
    pub invocation_ref: String,
    pub effect: EffectName,
    pub target: String,
}

impl LegacyIdentity {
    pub fn effect_id(&self) -> EffectId {
        effect_id(
            &self.project,
            &self.invocation_ref,
            self.effect.as_str(),
            &self.target,
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub struct ShortRef(String);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ReferenceRefused {
    #[error("a destination reference is empty; give a short reference such as pull/7")]
    Empty,

    #[error(
        "a destination reference holds {0}; give a short reference such as pull/7, never a URL \
         or credentials"
    )]
    Holds(&'static str),
}

impl ShortRef {
    pub fn parse(text: &str) -> Result<ShortRef, ReferenceRefused> {
        if text.is_empty() {
            return Err(ReferenceRefused::Empty);
        }
        if text.contains("://") {
            return Err(ReferenceRefused::Holds("a URL scheme"));
        }
        if text.contains('@') {
            return Err(ReferenceRefused::Holds("an `@`"));
        }
        if text.chars().any(char::is_whitespace) {
            return Err(ReferenceRefused::Holds("whitespace"));
        }
        Ok(ShortRef(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Held {
    pub resource: String,
    pub payload: String,
    pub state: String,
    pub reference: ShortRef,
}

#[async_trait::async_trait]
pub trait DestinationFacts: Send + Sync {
    async fn held(&self, identity: &LegacyIdentity) -> Result<Vec<Held>, Fault>;
}

pub struct Legacy<'a> {
    pub identity: LegacyIdentity,
    pub postcondition: String,
    pub head: String,
    pub approval: Option<&'a ResolvedDecision>,
    pub facts: &'a dyn DestinationFacts,
}

pub struct Proposed<'p> {
    pub effect_id: &'p EffectId,
    pub resource: &'p str,
    pub payload: &'p str,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Adopted {
    pub legacy: LegacyIdentity,
    pub effect_id: EffectId,
    pub resource: String,
    pub payload: PayloadHash,
    pub postcondition: String,
    pub reference: ShortRef,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    Resource,
    Payload,
    Postcondition,
}

impl Part {
    pub fn as_str(self) -> &'static str {
        match self {
            Part::Resource => "resource",
            Part::Payload => "payload",
            Part::Postcondition => "postcondition",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HeldRef {
    pub reference: ShortRef,
    pub payload: PayloadHash,
}

impl HeldRef {
    fn of(held: &Held) -> HeldRef {
        HeldRef {
            reference: held.reference.clone(),
            payload: payload_hash(&held.payload),
        }
    }

    fn inspection(&self) -> String {
        format!("held:{}@{}", self.reference.as_str(), self.payload.0)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Refusal {
    #[error(
        "the legacy identity names effect {}, and the observed proposal is effect {}; this \
         route never adopts a legacy result and never writes this effect until it names the \
         effect's own legacy identity",
        .legacy.0,
        .observed.0
    )]
    Foreign {
        legacy: EffectId,
        observed: EffectId,
        held: Vec<HeldRef>,
    },

    #[error(
        "the destination holds {} possible legacy results of effect {}; adoption needs \
         exactly one, so nothing is adopted and nothing is written",
        .held.len(),
        .effect.0
    )]
    Ambiguous {
        effect: EffectId,
        held: Vec<HeldRef>,
    },

    #[error(
        "the destination holds one legacy result of effect {}, and it differs from the \
         observed proposal {}; it is not adopted and the effect is not written again",
        .effect.0,
        token("mismatched", .parts.iter().map(|part| part.as_str()))
    )]
    Mismatched {
        effect: EffectId,
        parts: Vec<Part>,
        held: HeldRef,
    },
}

impl Refusal {
    pub fn parts(&self) -> &[Part] {
        match self {
            Refusal::Mismatched { parts, .. } => parts,
            Refusal::Foreign { .. } | Refusal::Ambiguous { .. } => &[],
        }
    }

    pub fn inspection(&self) -> Vec<String> {
        let (effect, held) = match self {
            Refusal::Foreign { legacy, held, .. } => (legacy, held.as_slice()),
            Refusal::Ambiguous { effect, held } => (effect, held.as_slice()),
            Refusal::Mismatched { effect, held, .. } => (effect, std::slice::from_ref(held)),
        };
        let observed = match self {
            Refusal::Foreign { observed, .. } => Some(format!("effect:{}", observed.0)),
            Refusal::Ambiguous { .. } | Refusal::Mismatched { .. } => None,
        };
        std::iter::once(format!("legacy:{}", effect.0))
            .chain(observed)
            .chain(held.iter().map(HeldRef::inspection))
            .collect()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Adoption {
    Absent,
    Adopted(Adopted),
    Refused(Refusal),
}

pub fn assess(legacy: &Legacy<'_>, proposed: &Proposed<'_>, held: &[Held]) -> Adoption {
    let effect = legacy.identity.effect_id();
    if effect != *proposed.effect_id {
        return Adoption::Refused(Refusal::Foreign {
            legacy: effect,
            observed: proposed.effect_id.clone(),
            held: held.iter().map(HeldRef::of).collect(),
        });
    }
    let only = match held {
        [] => return Adoption::Absent,
        [only] => only,
        _ => {
            return Adoption::Refused(Refusal::Ambiguous {
                effect,
                held: held.iter().map(HeldRef::of).collect(),
            })
        }
    };
    let parts: Vec<Part> = [
        (only.resource != proposed.resource).then_some(Part::Resource),
        (only.payload != proposed.payload).then_some(Part::Payload),
        (only.state != legacy.postcondition).then_some(Part::Postcondition),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !parts.is_empty() {
        return Adoption::Refused(Refusal::Mismatched {
            effect,
            parts,
            held: HeldRef::of(only),
        });
    }
    Adoption::Adopted(Adopted {
        legacy: legacy.identity.clone(),
        effect_id: effect,
        resource: only.resource.clone(),
        payload: payload_hash(&only.payload),
        postcondition: only.state.clone(),
        reference: only.reference.clone(),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Changed {
    Effect,
    Payload,
    Head,
}

pub fn token<'n>(key: &str, names: impl IntoIterator<Item = &'n str>) -> String {
    format!(
        "({key}={})",
        names.into_iter().collect::<Vec<_>>().join(",")
    )
}

pub fn changed(parts: &[Changed]) -> String {
    token("changed", parts.iter().map(|part| part.as_str()))
}

impl Changed {
    pub fn as_str(self) -> &'static str {
        match self {
            Changed::Effect => "effect",
            Changed::Payload => "payload",
            Changed::Head => "head",
        }
    }
}

pub fn carried(
    legacy: &Legacy<'_>,
    proposed: &Proposed<'_>,
) -> Result<Option<Approval>, Vec<Changed>> {
    let Some(approval) = legacy.approval else {
        return Ok(None);
    };
    let binding = approval.binding();
    let changed: Vec<Changed> = [
        (binding.effect != *proposed.effect_id).then_some(Changed::Effect),
        (binding.payload != payload_hash(proposed.payload)).then_some(Changed::Payload),
        (binding.head_sha != legacy.head).then_some(Changed::Head),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !changed.is_empty() {
        return Err(changed);
    }
    let proposal = Digest::of_fields(
        CARRIED,
        &[
            binding.request.0.as_bytes(),
            binding.effect.0.as_bytes(),
            binding.payload.0.as_bytes(),
            binding.head_sha.as_bytes(),
        ],
    );
    Ok(
        ResolvedDecision::approved(binding.clone(), &InterpretedHumanDecision::Approve)
            .map(|decision| Approval::carried(decision, proposal)),
    )
}
