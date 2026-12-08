use std::future::Future;

use fiddle_core::{
    combine, effect_id, payload_hash, Digest, EffectId, EffectName, HumanDecisionRequirement,
    PayloadHash, PolicyDecision,
};

use super::claim::{self, ClaimError, Claimed, ClaimedEffect, Delivery, DispatchBar, Inspection};
use super::decision::{redirect_node, Approval};
use super::git_record::StoreError;
use super::lease::{AdmissionLease, ClaimRequest, Clock, LeaseError};
use super::legacy::Changed;
use super::record::RecordHead;
use super::record_authority::{Proceeded, RecordAuthority, RecordScope, RECORD_UPDATED};
use super::registry::ContractRequirements;
use crate::effect::{AuthorizedEffect, EffectError, IntegrationOperation, ResolvedDecision};
use crate::ledger::RECORDS_APPENDED;

pub use super::runner::DeliveryClass;

const PAYLOAD_DIGEST: &str = "delivery.payload";
const NATIVE_KEY: &str = "delivery.native_key";
const CLAIM_ID: &str = "delivery.claim";
const APPROVAL: &str = "delivery.approval";
const BOOKKEEPING: [&str; 2] = [RECORD_UPDATED, RECORDS_APPENDED];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryDescriptor {
    pub name: &'static str,
    pub minimum: HumanDecisionRequirement,
    pub delivery: DeliveryClass,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum LinkError {
    #[error("`{name}` is not an effect name, so no proposal could spell it")]
    Unspellable { name: String },

    #[error("`{name}` is linked as an observed effect more than once")]
    Duplicate { name: String },

    #[error(
        "`{name}` is native bookkeeping with its own conditional protocol, and it never \
         enters claim projection"
    )]
    Bookkeeping { name: String },
}

pub struct DeliveryEffects {
    linked: Vec<(EffectName, DeliveryDescriptor)>,
}

impl DeliveryEffects {
    pub fn link(descriptors: &[DeliveryDescriptor]) -> Result<DeliveryEffects, LinkError> {
        let mut linked: Vec<(EffectName, DeliveryDescriptor)> = Vec::new();
        for descriptor in descriptors {
            let name = EffectName::parse(descriptor.name).map_err(|_| LinkError::Unspellable {
                name: descriptor.name.to_string(),
            })?;
            if BOOKKEEPING.contains(&descriptor.name) {
                return Err(LinkError::Bookkeeping {
                    name: descriptor.name.to_string(),
                });
            }
            if linked.iter().any(|(held, _)| *held == name) {
                return Err(LinkError::Duplicate {
                    name: descriptor.name.to_string(),
                });
            }
            linked.push((name, *descriptor));
        }
        Ok(DeliveryEffects { linked })
    }

    pub fn describe(&self, name: &EffectName) -> Option<&DeliveryDescriptor> {
        self.linked
            .iter()
            .find(|(held, _)| held == name)
            .map(|(_, descriptor)| descriptor)
    }
}

pub struct StepAuthority {
    pub effects: Vec<EffectName>,
}

pub struct DeliveryProposal {
    pub effect: EffectName,
    pub resource: String,
    pub payload: String,
    pub epoch: u64,
    pub precondition: Option<String>,
}

pub struct DeliveryRequest<'r> {
    pub lease: &'r AdmissionLease,
    pub step: &'r StepAuthority,
    pub proposal: &'r DeliveryProposal,
    pub decision: Option<Approval>,
}

pub struct Grant<C> {
    effect: EffectName,
    effect_id: EffectId,
    resource: String,
    payload: String,
    epoch: u64,
    class: C,
}

pub struct ByValue(());

pub struct ByKey {
    key: String,
}

pub struct ByRevision {
    expected: String,
}

pub struct ByClaim {
    claim: Digest,
    bar: Option<DispatchBar>,
}

impl<C> Grant<C> {
    pub fn effect(&self) -> &EffectName {
        &self.effect
    }

    pub fn effect_id(&self) -> &EffectId {
        &self.effect_id
    }

    pub fn resource(&self) -> &str {
        &self.resource
    }

    pub fn payload(&self) -> &str {
        &self.payload
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Grant<ByKey> {
    pub fn key(&self) -> &str {
        &self.class.key
    }
}

impl Grant<ByRevision> {
    pub fn expected(&self) -> &str {
        &self.class.expected
    }
}

impl Grant<ByClaim> {
    pub fn claim(&self) -> Digest {
        self.class.claim
    }

    pub fn bar(&self) -> Option<&DispatchBar> {
        self.class.bar.as_ref()
    }

    pub fn view(&self) -> GrantView<'_> {
        GrantView { grant: self }
    }

    pub fn authorize<T: IntegrationOperation>(
        &self,
        operation: T,
    ) -> Result<AuthorizedEffect<T>, EffectError> {
        let kind = operation.kind();
        let refused = |reason: &str| EffectError::Unbuildable {
            kind: kind.clone(),
            reason: reason.to_string(),
        };
        if let Some(bar) = self.bar() {
            return Err(refused(&format!(
                "the claim is barred by a {} bar, and a barred claim dispatches only through                  its bar",
                bar.kind()
            )));
        }
        if self.effect != kind {
            return Err(refused(
                "the claim grants another effect than this operation",
            ));
        }
        if self.resource != operation.target() {
            return Err(refused(
                "the claim grants another resource than this operation names",
            ));
        }
        let payload = operation.payload();
        if self.payload != payload {
            return Err(EffectError::PayloadDiverged {
                kind,
                approved: payload_hash(&self.payload),
                applying: payload_hash(&payload),
            });
        }
        Ok(AuthorizedEffect::granted(
            self.effect_id.clone(),
            payload_hash(&payload),
            operation,
        ))
    }
}

pub struct GrantView<'g> {
    grant: &'g Grant<ByClaim>,
}

impl GrantView<'_> {
    pub fn effect(&self) -> &EffectName {
        self.grant.effect()
    }

    pub fn effect_id(&self) -> &EffectId {
        self.grant.effect_id()
    }

    pub fn resource(&self) -> &str {
        self.grant.resource()
    }

    pub fn payload(&self) -> &str {
        self.grant.payload()
    }

    pub fn epoch(&self) -> u64 {
        self.grant.epoch()
    }

    pub fn claim(&self) -> Digest {
        self.grant.claim()
    }

    pub fn bar(&self) -> Option<&DispatchBar> {
        self.grant.bar()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    Unreachable,
    Interrupted,
    Rejected { status: u16 },
    Unreadable,
    Duplicate { count: usize },
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault::Unreachable => f.write_str("the destination could not be reached"),
            Fault::Interrupted => f.write_str("the exchange broke before an answer arrived"),
            Fault::Rejected { status } => write!(f, "the destination answered status {status}"),
            Fault::Unreadable => f.write_str("the destination answer could not be read"),
            Fault::Duplicate { count } => write!(
                f,
                "{count} results at the destination carry this effect's name, so none is taken \
                 as its own"
            ),
        }
    }
}

pub trait DestinationError {
    fn fault(&self) -> Fault;
}

pub trait ConvergentAdapter {
    type Error: DestinationError;

    fn observe(
        &self,
        grant: &Grant<ByValue>,
    ) -> impl Future<Output = Result<Option<String>, Self::Error>>;

    fn converge(&self, grant: &Grant<ByValue>) -> impl Future<Output = Result<(), Self::Error>>;
}

pub trait KeyedAdapter {
    type Error: DestinationError;

    fn send(&self, grant: &Grant<ByKey>) -> impl Future<Output = Result<String, Self::Error>>;
}

pub enum Conditioned {
    Written { revision: String },
    PreconditionFailed,
}

pub trait ConditionalAdapter {
    type Error: DestinationError;

    fn write(
        &self,
        grant: &Grant<ByRevision>,
    ) -> impl Future<Output = Result<Conditioned, Self::Error>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Barrier {
    Unbarred,
    Deadline { window_ms: u64 },
    Precondition,
    Fence,
}

pub trait ClaimedAdapter {
    fn barrier(&self) -> Barrier;

    fn dispatch(&self, grant: &Grant<ByClaim>) -> impl Future<Output = Delivery>;

    fn inspect(&self, grant: &Grant<ByClaim>) -> impl Future<Output = Inspection>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Converged {
    Held,
    Applied,
}

#[derive(Debug, thiserror::Error)]
pub enum DeliveryError {
    #[error("`{effect}` is not a linked observed effect")]
    Unlinked { effect: EffectName },

    #[error(
        "`{effect}` declares {} delivery, and the adapter speaks {} delivery",
        .declared.as_str(),
        .adapter.as_str()
    )]
    ClassMismatch {
        effect: EffectName,
        declared: DeliveryClass,
        adapter: DeliveryClass,
    },

    #[error("`{effect}` is outside the {authority} authority")]
    Outside {
        effect: EffectName,
        authority: &'static str,
    },

    #[error("policy denies `{effect}`: {reason}")]
    Denied { effect: EffectName, reason: String },

    #[error("`{effect}` waits for a human decision: {reason}")]
    AwaitingDecision {
        effect: EffectName,
        reason: String,
        changed: Vec<Changed>,
    },

    #[error(
        "`{effect}` was approved for payload {} and the proposal carries {}; nothing was sent",
        .approved.0,
        .proposed.0
    )]
    PayloadDiverged {
        effect: EffectName,
        approved: PayloadHash,
        proposed: PayloadHash,
    },

    #[error(
        "the proposal for `{effect}` names epoch {proposed} and the lease holds epoch {held}; \
         nothing was sent"
    )]
    EpochDiverged {
        effect: EffectName,
        proposed: u64,
        held: u64,
    },

    #[error("`{effect}` is {} delivery and {}", .delivery.as_str(), precondition_rule(*.needed))]
    Precondition {
        effect: EffectName,
        delivery: DeliveryClass,
        needed: bool,
    },

    #[error(
        "the destination refused `{effect}` because its revision is no longer `{expected}`; \
         an earlier write of this effect and another writer's write both read this way"
    )]
    Stale {
        effect: EffectName,
        expected: String,
    },

    #[error("`{effect}` was written, and the destination does not hold its payload")]
    Unconverged { effect: EffectName },

    #[error("the destination did not settle `{effect}`: {fault}")]
    Destination { effect: EffectName, fault: Fault },

    #[error(transparent)]
    Lease(#[from] LeaseError),

    #[error(transparent)]
    Claim(#[from] ClaimError),

    #[error(transparent)]
    Store(#[from] StoreError),
}

fn precondition_rule(needed: bool) -> &'static str {
    match needed {
        true => "needs the destination revision it was proposed against",
        false => "takes no destination revision",
    }
}

struct Authorized {
    effect: EffectName,
    effect_id: EffectId,
    payload: Digest,
    approval: Option<Digest>,
    head: RecordHead,
}

impl Authorized {
    fn grant<C>(&self, proposal: &DeliveryProposal, class: C) -> Grant<C> {
        Grant {
            effect: self.effect.clone(),
            effect_id: self.effect_id.clone(),
            resource: proposal.resource.clone(),
            payload: proposal.payload.clone(),
            epoch: proposal.epoch,
            class,
        }
    }
}

struct Granted<'g, A> {
    adapter: &'g A,
    grant: &'g Grant<ByClaim>,
}

impl<A: ClaimedAdapter> ClaimedEffect for Granted<'_, A> {
    fn bar(&self) -> Option<DispatchBar> {
        self.grant.class.bar.clone()
    }

    fn dispatch(&self) -> impl Future<Output = Delivery> {
        self.adapter.dispatch(self.grant)
    }

    fn inspect(&self) -> impl Future<Output = Inspection> {
        self.adapter.inspect(self.grant)
    }
}

pub struct DeliveryExecutor<'a> {
    effects: &'a DeliveryEffects,
    requirements: &'a ContractRequirements,
    record: &'a RecordAuthority,
    scope: &'a RecordScope<'a>,
    clock: &'a dyn Clock,
}

impl<'a> DeliveryExecutor<'a> {
    pub fn new(
        effects: &'a DeliveryEffects,
        requirements: &'a ContractRequirements,
        record: &'a RecordAuthority,
        scope: &'a RecordScope<'a>,
        clock: &'a dyn Clock,
    ) -> DeliveryExecutor<'a> {
        DeliveryExecutor {
            effects,
            requirements,
            record,
            scope,
            clock,
        }
    }

    pub async fn converge<A: ConvergentAdapter>(
        &self,
        request: DeliveryRequest<'_>,
        adapter: &A,
    ) -> Result<Converged, DeliveryError> {
        let authorized = self
            .authorize(&request, DeliveryClass::Convergent, false)
            .await?;
        let grant = authorized.grant(request.proposal, ByValue(()));
        if holds(adapter, &grant).await? {
            return Ok(Converged::Held);
        }
        adapter
            .converge(&grant)
            .await
            .map_err(|source| unsettled(&grant, source))?;
        match holds(adapter, &grant).await? {
            true => Ok(Converged::Applied),
            false => Err(DeliveryError::Unconverged {
                effect: grant.effect,
            }),
        }
    }

    pub async fn send<A: KeyedAdapter>(
        &self,
        request: DeliveryRequest<'_>,
        adapter: &A,
    ) -> Result<String, DeliveryError> {
        let authorized = self
            .authorize(&request, DeliveryClass::NativeKey, false)
            .await?;
        let key = Digest::of_fields(
            NATIVE_KEY,
            &[authorized.effect_id.0.as_bytes(), &authorized.payload.0],
        )
        .to_string();
        let grant = authorized.grant(request.proposal, ByKey { key });
        adapter
            .send(&grant)
            .await
            .map_err(|source| unsettled(&grant, source))
    }

    pub async fn write<A: ConditionalAdapter>(
        &self,
        request: DeliveryRequest<'_>,
        adapter: &A,
    ) -> Result<String, DeliveryError> {
        let Some(expected) = request.proposal.precondition.clone() else {
            return Err(DeliveryError::Precondition {
                effect: request.proposal.effect.clone(),
                delivery: DeliveryClass::Conditional,
                needed: true,
            });
        };
        let authorized = self
            .authorize(&request, DeliveryClass::Conditional, true)
            .await?;
        let grant = authorized.grant(request.proposal, ByRevision { expected });
        match adapter
            .write(&grant)
            .await
            .map_err(|source| unsettled(&grant, source))?
        {
            Conditioned::Written { revision } => Ok(revision),
            Conditioned::PreconditionFailed => Err(DeliveryError::Stale {
                effect: grant.effect,
                expected: grant.class.expected,
            }),
        }
    }

    pub async fn claim<A: ClaimedAdapter>(
        &self,
        request: DeliveryRequest<'_>,
        adapter: &A,
    ) -> Result<Proceeded<Claimed>, DeliveryError> {
        self.claim_renewing(request, adapter, &mut claim::Unrenewed)
            .await
    }

    pub async fn claim_renewing<A: ClaimedAdapter>(
        &self,
        request: DeliveryRequest<'_>,
        adapter: &A,
        renewer: &mut impl claim::Renewer,
    ) -> Result<Proceeded<Claimed>, DeliveryError> {
        let barrier = adapter.barrier();
        let conditioned = barrier == Barrier::Precondition;
        let precondition = request.proposal.precondition.clone();
        if conditioned && precondition.is_none() {
            return Err(DeliveryError::Precondition {
                effect: request.proposal.effect.clone(),
                delivery: DeliveryClass::Claimed,
                needed: true,
            });
        }
        let authorized = self
            .authorize(&request, DeliveryClass::Claimed, conditioned)
            .await?;
        let claim = Digest::of_fields(CLAIM_ID, &[authorized.effect_id.0.as_bytes()]);
        let bar = match barrier {
            Barrier::Unbarred => None,
            Barrier::Deadline { window_ms } => Some(DispatchBar::Deadline {
                at_ms: self.clock.now_ms().saturating_add(window_ms),
            }),
            Barrier::Precondition => {
                precondition.map(|revision| DispatchBar::Precondition { revision })
            }
            Barrier::Fence => Some(DispatchBar::Fence {
                token: request.lease.epoch(),
            }),
        };
        let grant = authorized.grant(request.proposal, ByClaim { claim, bar });
        let claimed = ClaimRequest {
            id: claim,
            operation: authorized.effect.to_string(),
            resource: request.proposal.resource.clone(),
            payload: authorized.payload,
            approval: authorized.approval,
        };
        let effect = Granted {
            adapter,
            grant: &grant,
        };
        Ok(claim::run_renewing(
            self.record,
            self.scope,
            self.clock,
            &authorized.head,
            request.lease,
            &claimed,
            &effect,
            renewer,
        )
        .await?)
    }

    async fn authorize(
        &self,
        request: &DeliveryRequest<'_>,
        adapter: DeliveryClass,
        conditioned: bool,
    ) -> Result<Authorized, DeliveryError> {
        let proposal = request.proposal;
        let effect = proposal.effect.clone();
        let Some(descriptor) = self.effects.describe(&effect) else {
            return Err(DeliveryError::Unlinked { effect });
        };
        if descriptor.delivery != adapter {
            return Err(DeliveryError::ClassMismatch {
                effect,
                declared: descriptor.delivery,
                adapter,
            });
        }
        if !request.step.effects.contains(&effect) {
            return Err(DeliveryError::Outside {
                effect,
                authority: "step",
            });
        }
        let Some(declared) = self
            .requirements
            .authority
            .iter()
            .find(|entry| entry.effect == effect)
        else {
            return Err(DeliveryError::Outside {
                effect,
                authority: "capability",
            });
        };
        if proposal.precondition.is_some() && !conditioned {
            return Err(DeliveryError::Precondition {
                effect,
                delivery: adapter,
                needed: false,
            });
        }
        if proposal.epoch != request.lease.epoch() {
            return Err(DeliveryError::EpochDiverged {
                effect,
                proposed: proposal.epoch,
                held: request.lease.epoch(),
            });
        }
        let effect_id = effect_id(
            self.scope.project,
            self.scope.invocation_ref,
            effect.as_str(),
            &proposal.resource,
        );
        let proposed = payload_hash(&proposal.payload);
        let minimum = stricter(descriptor.minimum, declared.minimum);
        match combine(minimum, self.scope.deployment.rule_for(&effect)) {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny { reason } => {
                return Err(DeliveryError::Denied { effect, reason });
            }
            PolicyDecision::RequireHumanDecision { reason } => {
                if request.decision.is_none() {
                    return Err(DeliveryError::AwaitingDecision {
                        effect,
                        reason,
                        changed: vec![],
                    });
                }
            }
        }
        let approval = match request
            .decision
            .as_ref()
            .map(|approval| ResolvedDecision::binding(approval.decision()))
        {
            None => None,
            Some(binding) if binding.effect != effect_id => {
                return Err(DeliveryError::AwaitingDecision {
                    effect,
                    reason: format!(
                        "the decision in hand answers effect {} and this is {}",
                        binding.effect.0, effect_id.0
                    ),
                    changed: vec![],
                });
            }
            Some(binding) if binding.payload != proposed => {
                return Err(DeliveryError::PayloadDiverged {
                    effect,
                    approved: binding.payload.clone(),
                    proposed,
                });
            }
            Some(binding) => Some(Digest::of_fields(
                APPROVAL,
                &[
                    binding.request.0.as_bytes(),
                    binding.effect.0.as_bytes(),
                    binding.payload.0.as_bytes(),
                    binding.head_sha.as_bytes(),
                ],
            )),
        };
        let Some(head) = self.record.read(self.scope.cancel).await? else {
            return Err(DeliveryError::Lease(LeaseError::Superseded {
                generation: request.lease.generation().0,
                held: request.lease.epoch(),
                current: None,
            }));
        };
        request.lease.current(head.record(), self.clock)?;
        if let Some(approval) = &request.decision {
            let redirected = redirect_node(approval.proposal());
            if head
                .record()
                .outputs
                .iter()
                .any(|output| output.key.node.as_str() == redirected)
            {
                return Err(DeliveryError::AwaitingDecision {
                    effect,
                    reason: format!(
                        "the proposal {} that this approval answers has been redirected",
                        approval.proposal()
                    ),
                    changed: vec![],
                });
            }
        }
        Ok(Authorized {
            effect,
            effect_id,
            payload: Digest::of_fields(PAYLOAD_DIGEST, &[proposal.payload.as_bytes()]),
            approval,
            head,
        })
    }
}

async fn holds<A: ConvergentAdapter>(
    adapter: &A,
    grant: &Grant<ByValue>,
) -> Result<bool, DeliveryError> {
    let observed = adapter
        .observe(grant)
        .await
        .map_err(|source| unsettled(grant, source))?;
    Ok(observed.as_deref() == Some(grant.payload()))
}

fn unsettled<C>(grant: &Grant<C>, error: impl DestinationError) -> DeliveryError {
    DeliveryError::Destination {
        effect: grant.effect.clone(),
        fault: error.fault(),
    }
}

fn stricter(
    descriptor: HumanDecisionRequirement,
    capability: HumanDecisionRequirement,
) -> HumanDecisionRequirement {
    match (descriptor, capability) {
        (HumanDecisionRequirement::Automatic, HumanDecisionRequirement::Automatic) => {
            HumanDecisionRequirement::Automatic
        }
        _ => HumanDecisionRequirement::Human,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::{EffectContext, ObservedState};

    const KIND: &str = "fixture.granted";

    #[derive(Clone)]
    struct Write {
        target: &'static str,
        payload: &'static str,
        kind: &'static str,
    }

    struct Seen;

    impl ObservedState for Seen {
        type Value = ();

        fn describe(&self) -> String {
            "seen".to_string()
        }

        fn reference(&self) -> Option<String> {
            None
        }

        fn into_value(self) {}
    }

    #[derive(Debug, thiserror::Error)]
    #[error("never")]
    struct Never;

    impl crate::effect::AdapterError for Never {
        fn outcome(&self, _phase: crate::effect::EffectPhase) -> crate::effect::EffectOutcome {
            crate::effect::EffectOutcome::NotCommitted
        }
    }

    #[async_trait::async_trait]
    impl IntegrationOperation for Write {
        type State = Seen;
        type Error = Never;

        fn kind(&self) -> EffectName {
            EffectName::shipped(self.kind)
        }

        fn target(&self) -> String {
            self.target.to_string()
        }

        fn minimum(&self) -> HumanDecisionRequirement {
            HumanDecisionRequirement::Automatic
        }

        fn payload(&self) -> String {
            self.payload.to_string()
        }

        async fn inspect(&self, _ctx: &EffectContext) -> Result<Option<Seen>, Never> {
            Ok(None)
        }

        async fn apply(
            &self,
            _ctx: &EffectContext,
            _authorized: &AuthorizedEffect<Self>,
        ) -> Result<(), Never> {
            Ok(())
        }
    }

    fn grant(bar: Option<DispatchBar>) -> Grant<ByClaim> {
        Grant {
            effect: EffectName::shipped(KIND),
            effect_id: EffectId("0123456789abcdef".to_string()),
            resource: "refs/heads/fiddle/one".to_string(),
            payload: "{\"sha\":\"a\"}".to_string(),
            epoch: 1,
            class: ByClaim {
                claim: Digest([7; 32]),
                bar,
            },
        }
    }

    fn write() -> Write {
        Write {
            target: "refs/heads/fiddle/one",
            payload: "{\"sha\":\"a\"}",
            kind: KIND,
        }
    }

    fn refused(grant: &Grant<ByClaim>, operation: Write) -> Option<String> {
        grant
            .authorize(operation)
            .err()
            .map(|error| error.to_string())
    }

    #[test]
    fn a_claim_authorizes_only_the_exact_operation_it_grants() {
        let granted = grant(None);
        let exact = granted
            .authorize(write())
            .map(|authorized| authorized.effect_id().clone());
        assert_eq!(exact.ok(), Some(EffectId("0123456789abcdef".to_string())));
        let effect = refused(
            &granted,
            Write {
                kind: "fixture.other",
                ..write()
            },
        );
        let resource = refused(
            &granted,
            Write {
                target: "refs/heads/fiddle/two",
                ..write()
            },
        );
        let payload = refused(
            &granted,
            Write {
                payload: "{\"sha\":\"b\"}",
                ..write()
            },
        );
        assert!(effect.is_some_and(|reason| reason.contains("another effect")));
        assert!(resource.is_some_and(|reason| reason.contains("another resource")));
        assert!(payload.is_some_and(|reason| reason.contains("would apply")));
    }

    #[test]
    fn a_barred_claim_authorizes_no_operation() {
        let barred = grant(Some(DispatchBar::Fence { token: 3 }));
        assert!(refused(&barred, write()).is_some_and(|reason| reason.contains("fence bar")));
    }
}
