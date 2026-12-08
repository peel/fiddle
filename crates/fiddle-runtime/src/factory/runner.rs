use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use fiddle_core::{
    combine, effect_id, AttemptId, BudgetLimits, DefinitionDigest, Digest, EffectName, FactBinding,
    GenerationId, HumanDecisionRequirement, IdentityError, NodeId, NodeKey, PolicyDecision,
    ProducerDigest, ProducerProfile, RequestKey, Spent,
};
use serde_json::Value;

use super::agent_profile::{DevelopmentFeedback, ProfileRefusal, Selected, TerminalKind};
use super::artifact::{
    artifact_digest, ArtifactKind, ArtifactRef, ObjectId, ObjectReader, ObjectWriter,
    RepositoryUnavailable, ResolvedArtifact, WriteError,
};
use super::budget::{AccountingError, Reservation};
use super::claim::{ClaimOutcome, ClaimPhase, Claimed, Delivery, Inspection, UNRESOLVED_EFFECT};
use super::context::{AttemptContext, ContextMeasure, ContextSettings};
use super::decision::{Approval, Recorder};
use super::docker_worker::HarvestBounds;
use super::effect_delivery::{
    Barrier, ByClaim, ClaimedAdapter, DeliveryDescriptor, DeliveryEffects, DeliveryError,
    DeliveryExecutor, DeliveryProposal, DeliveryRequest, Grant, GrantView, LinkError,
    StepAuthority,
};
use super::evaluation::{
    self, accept, develop_from, AcceptanceError, AcceptanceWorker, Developer, Development, Draft,
    DraftSensors, Drafter, EvaluationBinding, GateFailure, NoCandidate, Oracle, Reading, Request,
    Resumed, SemanticReview, SemanticReviewer, SensorRefused, Turn, Validator, Verdict,
};
use super::fan_out::{
    Attempt, Bounds, FanOutError, Joined, Parent, SharedEnvelope, SlotOutcome, SlotResult, Slots,
};
use super::gate::{self, GateError, Gated, Gatekeeper, Passed};
use super::git_record::StoreError;
use super::lease::{acquire, renew, AdmissionLease, Admitted, Clock, LeaseError};
use super::legacy::{self, assess, carried, Adopted, Adoption, Legacy, Proposed, Refusal};
use super::plan::{Construct, FanOutRequest, NodeDescriptor, Plan, PlanError};
use super::record::{OutputBinding, Purpose, RecordHead, WorkRecord};
use super::record_authority::{Proceeded, RecordAuthority, RecordScope, RecordUpdateError};
use super::registry::{CapabilityDescriptor, ContractRequirements, EffectAuthority};
pub use super::renewal::Lapse;
use super::renewal::{due, lapse_of, renewed_into, Claiming, Halt, Keeper, Kept, Renewal};
use super::reservation::{
    envelope_id, implementation_room, open_account, reserve, settle, EnvelopeRequest, EnvelopeUse,
    ReservationError, Settled,
};
use super::retain::{
    retain, retain_settling, retain_under, supersede, supersede_under, RetainError, Retention,
    Settling,
};
use super::reuse::{assess_settled, ArtifactChecks, Assessment, Current, Reuse, ReuseError};
use super::scheduler::{exhaustion, Pool, Pools};
use super::sources::{FactContents, Observed};
use crate::agent::account::{AccountError, Metering, RequestAccount};
use crate::effect::{
    DynEffect, EffectContext, EffectError, EffectTrace, ErasedReceipt, Executor, ReadRetry,
    StepParams,
};
use crate::workspace::Workspace;

const INPUT_DIGEST: &str = "factory.input";
const ABSENT: &str = "absent";
const EVALUATION_INPUT: &str = "factory.evaluation.input";
const TAIL_DEFINITION: &str = "factory.tail";
const TAIL_INPUT: &str = "factory.tail.input";
const OUTPUT_FILE: &str = "output.json";
const ACCEPTANCE: &str = "acceptance";
const CONTROLLER: &str = "controller";
const NOTHING: &str = "none";
const ADMISSION_ATTEMPTS: usize = 3;
pub(crate) const RUN_ENVELOPE: &str = "run";
pub(crate) const VERIFY_ENVELOPE: &str = "verify";
const RELEASED_TERM_MS: u64 = 0;
pub const NEEDS_INPUT: &str = "needs_input";
pub const AWAITING_DECISION: &str = "awaiting_decision";
const ATTEMPT: &str = "attempt";
const FAILURE: &str = "failure";
const REJECTED_LANE: &str = "factory.fan_out.rejected";
const UNUSED_LANE: &str = "factory.fan_out.unused";
const UNNEEDED_LANE: &str = "factory.fan_out.unneeded";
const EDIT_WORKSPACE: &str = "edit";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryClass {
    Convergent,
    NativeKey,
    Conditional,
    Claimed,
}

impl DeliveryClass {
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryClass::Convergent => "convergent",
            DeliveryClass::NativeKey => "native_key",
            DeliveryClass::Conditional => "conditional",
            DeliveryClass::Claimed => "claimed",
        }
    }
}

pub struct Delivered<'a> {
    pub output: &'a Value,
    pub candidate: &'a ArtifactRef,
    pub context: &'a EffectContext,
    pub project: &'a str,
    pub invocation_ref: &'a str,
    pub checkout: Option<&'a CandidateTree>,
    pub receipts: &'a [Receipt],
    pub findings: &'a [String],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub segment: String,
    pub value: Value,
}

impl Delivered<'_> {
    pub fn receipt(&self, segment: &str) -> Option<&Value> {
        self.receipts
            .iter()
            .find(|receipt| receipt.segment == segment)
            .map(|receipt| &receipt.value)
    }
}

pub type BuildEffect =
    dyn Fn(&Delivered<'_>) -> Result<Box<dyn DynEffect>, EffectError> + Send + Sync;

pub type BuildClaimed =
    dyn Fn(&Delivered<'_>) -> Result<Box<dyn ClaimedDestination>, EffectError> + Send + Sync;

#[async_trait::async_trait]
pub trait ClaimedDestination: Send + Sync {
    fn barrier(&self) -> Barrier;

    fn resource(&self) -> String;

    fn payload(&self) -> String;

    async fn dispatch(&self, grant: &Grant<ByClaim>) -> Delivery;

    async fn inspect(&self, grant: &GrantView<'_>) -> Inspection;

    fn legacy(&self) -> Option<Legacy<'_>> {
        None
    }
}

pub type Guard = dyn Fn(&Value) -> bool + Send + Sync;

#[derive(Clone, Copy)]
pub enum TailEffect<'a> {
    Applied(&'a BuildEffect),
    Claimed(&'a BuildClaimed),
    Guarded {
        when: &'a Guard,
        build: &'a BuildClaimed,
    },
}

impl TailEffect<'_> {
    fn applies_to(&self, output: &Value) -> bool {
        match self {
            TailEffect::Guarded { when, .. } => when(output),
            TailEffect::Applied(_) | TailEffect::Claimed(_) => true,
        }
    }
}

pub struct TailStep<'a> {
    pub segment: &'a str,
    pub kind: EffectName,
    pub delivery: DeliveryClass,
    pub effect: TailEffect<'a>,
}

pub struct Admission<'a> {
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub owner: &'a str,
    pub term_ms: u64,
}

pub struct Tail<'a> {
    pub context: &'a EffectContext,
    pub trace: &'a dyn EffectTrace,
    pub steps: &'a [TailStep<'a>],
    pub rejected: &'a [TailStep<'a>],
    pub no_change: &'a [TailStep<'a>],
    pub needs_input: &'a [TailStep<'a>],
    pub admission: Admission<'a>,
    pub gate: Option<&'a dyn Gatekeeper>,
}

impl<'a> Tail<'a> {
    fn every(&self) -> impl Iterator<Item = &TailStep<'a>> {
        self.steps
            .iter()
            .chain(self.rejected)
            .chain(self.no_change)
            .chain(self.needs_input)
    }
}

pub struct Budget<'a> {
    pub owner: &'a str,
    pub term_ms: u64,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub limits: BudgetLimits,
    pub verification: Spent,
    pub allowance: Reservation,
    pub review: Reservation,
    pub metering: Metering,
    pub calls: Option<crate::ledger::Calls>,
}

pub struct Acceptance<'a> {
    pub subject: Option<fn(&Value) -> Option<String>>,
    pub oracle: &'a Oracle,
    pub validator: &'a Validator,
    pub worker: &'a dyn AcceptanceWorker,
    pub reviewer: &'a dyn SemanticReviewer,
    pub profile: &'a Selected,
    pub developer: Option<&'a dyn Drafter>,
}

pub struct Edit<'a> {
    pub input: &'a Value,
    pub attempt: u32,
    pub failure: Option<&'a GateFailure>,
    pub account: Option<&'a RequestAccount>,
    pub context: Option<&'a AttemptContext>,
    pub workspace: &'a Workspace,
}

#[async_trait::async_trait]
pub trait Editor: Sync {
    async fn edit(&self, edit: &Edit<'_>) -> Result<Value, String>;

    fn debits_account(&self) -> bool {
        false
    }

    fn extends(&self) -> Option<&ObjectId> {
        None
    }

    fn writes_its_rejection(&self) -> bool {
        false
    }
}

pub struct Editing<'a> {
    pub editor: &'a dyn Editor,
    pub scratch: &'a Path,
    pub bounds: HarvestBounds,
}

#[derive(Clone, Copy)]
enum Producing<'a> {
    Draft(&'a dyn Drafter),
    Edit(&'a Editing<'a>),
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum EditRefusal {
    #[error(
        "an editor develops a plan of exactly one agent step, and this plan holds {nodes} steps \
         or a step that no agent produces"
    )]
    Shape { nodes: usize },

    #[error(
        "the run links a drafter and an editor for one agent step, so it cannot say which one \
         produces the candidate; link one of them"
    )]
    Ambiguous,

    #[error(
        "the agent profile offers development sensors, and an edited workspace offers its \
         editor none; select a profile without sensors"
    )]
    Sensors,
}

#[derive(Debug, thiserror::Error)]
pub enum EditError {
    #[error(transparent)]
    Refused(#[from] EditRefusal),

    #[error(transparent)]
    Run(#[from] RunError),
}

pub struct Work<'a> {
    pub descriptor: &'a CapabilityDescriptor,
    pub plan: Plan<Value>,
    pub input: &'a Value,
    pub request: RequestKey,
    pub facts: &'a [FactBinding],
    pub acceptance: Option<Acceptance<'a>>,
    pub tail: Option<Tail<'a>>,
    pub budget: Option<Budget<'a>>,
    pub context: Option<ContextSettings>,
    pub resources: Pools,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Blocking {
    Facts,
    Lost,
    Unreadable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stage {
    pub node: NodeId,
    pub reused: bool,
    pub claim: Option<ClaimStage>,
    pub held: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaimStage {
    pub phase: ClaimPhase,
    pub receipt: Option<String>,
    pub dispatched: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FanOutView {
    pub at: NodeId,
    pub bound: u32,
    pub required: u32,
    pub pools: Pools,
    pub slots: Vec<SlotView>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlotView {
    pub slot: NodeId,
    pub outcome: &'static str,
    pub admitted: bool,
    pub demand: Pools,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Suspension {
    pub node: NodeId,
    pub reason: &'static str,
    pub detail: String,
    pub inspection: Vec<String>,
    pub refusal: Option<Refusal>,
}

#[derive(Debug)]
pub struct Ran {
    pub revision: String,
    pub generation: GenerationId,
    pub executed: Vec<NodeId>,
    pub reused: Vec<NodeId>,
    pub outputs: Vec<OutputBinding>,
    pub evaluation: Option<Stage>,
    pub effects: Vec<Stage>,
    pub suspended: Option<Suspension>,
    pub terminal: Option<TerminalKind>,
    pub rejection: Option<String>,
    pub output: Option<Value>,
    pub lapses: Vec<Lapse>,
    pub context: Option<ContextMeasure>,
    pub fan_outs: Vec<FanOutView>,
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error(
        "the step at `{0}` is produced by an agent, and this run names no independent \
         acceptance for its output"
    )]
    Unsupported(String),

    #[error(
        "the agent step at `{0}` follows a branch, repeat or fan-out, and this runner cannot \
         keep its accepted output reusable there"
    )]
    AgentAfterConstruct(String),

    #[error(
        "the tail step `{segment}` declares {} delivery; this runner applies convergent \
         effects and delivers claimed effects through a claim, and the step supplies no \
         delivery of that class",
        .delivery.as_str()
    )]
    Delivery {
        segment: String,
        delivery: DeliveryClass,
    },

    #[error("`{0}` cannot name a tail step: write one node segment that no other stage uses")]
    Segment(String),

    #[error(
        "the record holds {leases} admission leases, {reservations} reservations and {claims} \
         effect claims, and this run honours none of them: it takes a lease only for a \
         claimed tail step, and it honours no reservation"
    )]
    Admission {
        leases: usize,
        reservations: usize,
        claims: usize,
    },

    #[error(
        "the tail step `{segment}` performs `{effect}`, which the capability does not declare"
    )]
    Undeclared { segment: String, effect: EffectName },

    #[error(
        "the tail step `{segment}` performs `{effect}`, and no effect descriptor the \
         application links names it"
    )]
    Unregistered { segment: String, effect: EffectName },

    #[error(
        "the record holds a {phase:?} claim on `{effect}`, and the tail step `{segment}` \
         would apply that effect outside the claim; an unresolved write is never repeated"
    )]
    Unsettled {
        segment: String,
        effect: EffectName,
        phase: ClaimPhase,
    },

    #[error("the tail step `{segment}` never adopts a legacy result and never writes: {refusal}")]
    Legacy {
        segment: String,
        refusal: Box<Refusal>,
    },

    #[error("the tail step `{segment}` was not delivered: {source}")]
    Claim {
        segment: String,
        #[source]
        source: Box<DeliveryError>,
    },

    #[error(
        "the tail step `{segment}` would deliver the candidate of `{node}`, and the record no \
         longer holds that candidate and its evaluation; run again to observe the record"
    )]
    Displaced { segment: String, node: String },

    #[error("the tail step `{segment}` was proven not sent, so a later run may send it: {proof}")]
    NotSent { segment: String, proof: String },

    #[error("the tail step `{segment}` was refused and not sent: {proof}")]
    Refused { segment: String, proof: String },

    #[error(
        "the record holds the open attempt envelope {id} of epoch {epoch}; its use is unknown \
         until that epoch settles it, or a successor settles it as unknown"
    )]
    OpenEnvelope { id: Digest, epoch: u64 },

    #[error("{error}; the attempt envelope {envelope} was not settled: {settlement}")]
    SettlementFailed {
        envelope: Digest,
        error: Box<RunError>,
        settlement: Box<RunError>,
    },

    #[error(
        "the generation budget is exhausted: {reason}; only an operator amendment of its \
         account raises its limits"
    )]
    Exhausted { reason: String },

    #[error(transparent)]
    Profile(#[from] ProfileRefusal),

    #[error(
        "the agent profile selects {0} feedback, and this run offers no development sensor and \
         no repair path: it develops only a plan of one agent step through a linked developer, \
         so select a final_gate profile or link a developer"
    )]
    Cadence(DevelopmentFeedback),

    #[error("the development of the agent step was abandoned: {0}")]
    Development(String),

    #[error(
        "the agent step concluded {0}, and only a finished agent step reaches the effect tail"
    )]
    Unfinished(TerminalKind),

    #[error(transparent)]
    Reservation(#[from] ReservationError),

    #[error(transparent)]
    Account(#[from] AccountError),

    #[error(transparent)]
    Lease(#[from] LeaseError),

    #[error(transparent)]
    Link(#[from] LinkError),

    #[error("the tail step `{segment}` declares `{declared}` and built an effect that performs `{built}`")]
    Diverged {
        segment: String,
        declared: EffectName,
        built: EffectName,
    },

    #[error("the run can neither reuse nor mutate: {}", .reasons.join("; "))]
    Blocked {
        cause: Blocking,
        reasons: Vec<String>,
    },

    #[error(transparent)]
    Reuse(#[from] ReuseError),

    #[error(transparent)]
    Store(#[from] StoreError),

    #[error(transparent)]
    Update(#[from] RecordUpdateError),

    #[error(transparent)]
    Retain(#[from] RetainError),

    #[error(
        "the record moved to {} while this run held {}",
        .current.as_deref().unwrap_or("(absent)"),
        .held.as_deref().unwrap_or("(absent)")
    )]
    Moved {
        held: Option<String>,
        current: Option<String>,
    },

    #[error("a step of the plan failed: {0}")]
    Step(PlanError),

    #[error("the plan executed no step")]
    Empty,

    #[error("the executed step `{0}` is not a node of the plan")]
    Untraced(String),

    #[error("the plan did not finish within {0} passes")]
    Unbounded(usize),

    #[error("the accepted output of `{node}` cannot be read back: {reason}")]
    Hydrate { node: String, reason: String },

    #[error("the {0} does not serialize: {1}")]
    Unserializable(&'static str, String),

    #[error(transparent)]
    Acceptance(#[from] AcceptanceError),

    #[error("independent acceptance did not accept the candidate: {0}")]
    Rejected(String, Vec<Stage>, Value),

    #[error("the tail step `{segment}` waits on an approval that could not be read: {source}")]
    Gate {
        segment: String,
        #[source]
        source: Box<GateError>,
    },

    #[error("the tail step `{segment}` was refused by an entitled person: {reason}")]
    Declined { segment: String, reason: String },

    #[error("the tail step `{segment}` did not complete: {source}")]
    Effect {
        segment: String,
        #[source]
        source: EffectError,
    },

    #[error(transparent)]
    Repository(#[from] RepositoryUnavailable),

    #[error(transparent)]
    Write(#[from] WriteError),

    #[error(transparent)]
    Identity(#[from] IdentityError),

    #[error("the admission lease cannot be renewed while the run works: {0}")]
    Renewal(String),

    #[error(transparent)]
    FanOut(#[from] FanOutError),

    #[error(
        "the join at `{at}` waits: it requires {required} accepted lanes, {accepted} are \
         accepted, and {} are still open",
        .open.join(", ")
    )]
    FanOutSuspended {
        at: String,
        required: u32,
        accepted: u32,
        open: Vec<String>,
    },

    #[error(
        "the join at `{at}` cannot be met: it requires {required} accepted lanes, {accepted} are \
         accepted, and {} were rejected",
        .rejected.join(", ")
    )]
    FanOutUnreachable {
        at: String,
        required: u32,
        accepted: u32,
        rejected: Vec<String>,
    },
}

struct Reached {
    terminal: NodeId,
    output: Value,
    candidate: ArtifactRef,
    binding: OutputBinding,
}

struct Session<'a, 'b> {
    authority: &'a RecordAuthority,
    scope: &'a RecordScope<'b>,
    repository: std::path::PathBuf,
    reader: ObjectReader,
    writer: ObjectWriter,
    held: Option<String>,
    head: Option<RecordHead>,
    producer: ProducerDigest,
    facts: &'a [FactBinding],
    generation: GenerationId,
    admission: Option<&'a Admission<'a>>,
    lease: Option<AdmissionLease>,
    account: Option<RequestAccount>,
    envelope: Option<(Digest, u64)>,
    whole: bool,
    lapses: Vec<Lapse>,
    measured: Option<ContextMeasure>,
    fan_outs: Vec<FanOutView>,
    spent: Option<String>,
}

impl Session<'_, '_> {
    fn outputs(&self) -> &[OutputBinding] {
        self.head
            .as_ref()
            .map_or(&[][..], |head| head.record().outputs.as_slice())
    }

    fn intact(&self, key: &NodeKey) -> Option<&OutputBinding> {
        self.outputs()
            .iter()
            .find(|output| output.key == *key)
            .filter(|output| self.reader.accept(output).is_ok())
    }

    async fn keep(&mut self, bindings: &[OutputBinding]) -> Result<(), RunError> {
        self.publish(bindings, false).await
    }

    async fn publish(&mut self, bindings: &[OutputBinding], settles: bool) -> Result<(), RunError> {
        let superseded: Vec<OutputBinding> = self
            .outputs()
            .iter()
            .filter(|held| {
                bindings.iter().any(|binding| {
                    binding.key.generation == held.key.generation
                        && binding.key.node == held.key.node
                        && binding != *held
                })
            })
            .cloned()
            .collect();
        let leased = self.head.as_ref().is_some_and(|head| {
            head.record()
                .leases
                .iter()
                .any(|lease| lease.generation == self.generation)
        });
        let settles = settles && self.envelope.is_some();
        let retention = match (
            superseded.is_empty(),
            leased.then_some(self.admission).flatten(),
        ) {
            (_, Some(admission)) if settles => {
                let lease = self.admit(admission).await?;
                let head = self.head.clone().ok_or(RunError::Empty)?;
                let settling = self.closing(&lease).ok_or(RunError::Empty)?;
                retain_settling(
                    self.authority,
                    self.scope,
                    admission.clock.as_ref(),
                    &lease,
                    &head,
                    &superseded,
                    bindings,
                    settling,
                )
                .await?
            }
            (false, Some(admission)) => {
                let lease = self.admit(admission).await?;
                let head = self.head.clone().ok_or(RunError::Empty)?;
                supersede_under(
                    self.authority,
                    self.scope,
                    admission.clock.as_ref(),
                    &lease,
                    &head,
                    &superseded,
                    bindings,
                )
                .await?
            }
            (false, None) => match &self.head {
                Some(head) => {
                    supersede(self.authority, self.scope, head, &superseded, bindings).await?
                }
                None => retain(self.authority, self.scope, None, bindings).await?,
            },
            (true, Some(admission)) => {
                let lease = self.admit(admission).await?;
                let head = self.head.clone().ok_or(RunError::Empty)?;
                retain_under(
                    self.authority,
                    self.scope,
                    admission.clock.as_ref(),
                    &lease,
                    &head,
                    bindings,
                )
                .await?
            }
            (true, None) => {
                retain(self.authority, self.scope, self.head.as_ref(), bindings).await?
            }
        };
        match retention {
            Retention::Retained(_) => {
                if settles {
                    self.envelope = None;
                }
                self.head = self.authority.read(self.scope.cancel).await?;
                Ok(())
            }
            Retention::Conflict { current } => Err(RunError::Moved {
                held: self.held.clone(),
                current,
            }),
        }
    }

    async fn admit(&mut self, admission: &Admission<'_>) -> Result<AdmissionLease, RunError> {
        for _ in 0..ADMISSION_ATTEMPTS {
            if let Some(lease) = self.held(admission)? {
                return self.renew_if_due(admission, lease).await;
            }
            if let Some(lapse) = self
                .lease
                .as_ref()
                .zip(self.head.as_ref())
                .and_then(|(lease, head)| Lapse::in_record(lease, head, admission.clock.as_ref()))
            {
                self.lapsed(lapse);
            }
            match acquire(
                self.authority,
                self.scope,
                admission.clock.as_ref(),
                self.head.as_ref(),
                self.generation,
                admission.owner,
                admission.term_ms,
            )
            .await?
            {
                Proceeded::Ran(Admitted { lease, head }) => {
                    self.head = Some(head);
                    self.lease = Some(lease.clone());
                    return Ok(lease);
                }
                Proceeded::Conflict { .. } => {
                    self.head = self.authority.read(self.scope.cancel).await?;
                }
            }
        }
        Err(RunError::Moved {
            held: self.held.clone(),
            current: self.head.as_ref().map(|head| head.revision().to_string()),
        })
    }

    fn held(&self, admission: &Admission<'_>) -> Result<Option<AdmissionLease>, LeaseError> {
        let (Some(lease), Some(head)) = (&self.lease, &self.head) else {
            return Ok(None);
        };
        match lease.current(head.record(), admission.clock.as_ref()) {
            Ok(()) => Ok(Some(lease.clone())),
            Err(LeaseError::Expired { .. }) => Ok(None),
            Err(superseded) => Err(superseded),
        }
    }

    async fn renew_if_due(
        &mut self,
        admission: &Admission<'_>,
        lease: AdmissionLease,
    ) -> Result<AdmissionLease, RunError> {
        if !due(&lease, admission.clock.as_ref(), admission.term_ms) {
            return Ok(lease);
        }
        let head = self.head.clone().ok_or(RunError::Empty)?;
        match renew(
            self.authority,
            self.scope,
            admission.clock.as_ref(),
            &head,
            &lease,
            admission.term_ms,
        )
        .await?
        {
            Proceeded::Ran(Admitted { lease, head }) => {
                self.head = Some(head);
                self.lease = Some(lease.clone());
                renewed_into(self.account.as_ref(), &lease);
                Ok(lease)
            }
            Proceeded::Conflict { current } => {
                self.head = self.authority.read(self.scope.cancel).await?;
                match self.held(admission) {
                    Err(superseded) => Err(superseded.into()),
                    Ok(_) => Err(self.moved(current)),
                }
            }
        }
    }

    fn keeper(&self) -> Result<Option<Keeper>, RunError> {
        let Some(admission) = self.admission else {
            return Ok(None);
        };
        let Some(lease) = self.held(admission)? else {
            return Ok(None);
        };
        let head = self.head.clone().ok_or(RunError::Empty)?;
        let renewal = Renewal::of(
            self.authority,
            self.scope,
            admission.clock.clone(),
            admission.term_ms,
            self.account.clone(),
        );
        Keeper::start(renewal, head, lease)
            .map(Some)
            .map_err(|halt| self.halted(halt))
    }

    async fn kept(&mut self, keeper: Keeper) -> Result<(), RunError> {
        let (Kept { head, lease }, halted) = keeper.stop().await;
        self.head = Some(head);
        self.lease = Some(lease);
        match halted {
            None => Ok(()),
            Some(halt) => match lapse_of(&halt) {
                Some(lapse) => {
                    self.lapsed(lapse);
                    Ok(())
                }
                None => Err(self.halted(halt)),
            },
        }
    }

    fn lapsed(&mut self, lapse: Lapse) {
        if !self.lapses.iter().any(|held| held.epoch == lapse.epoch) {
            self.lapses.push(lapse);
        }
    }

    fn halted(&self, halt: Halt) -> RunError {
        match halt {
            Halt::Lease(lease) => RunError::Lease(lease),
            Halt::Store(store) => RunError::Store(store),
            Halt::Moved { current } => self.moved(current),
            Halt::Lapsed(lapse) => RunError::Lease(LeaseError::Expired {
                generation: self.generation.0,
                epoch: lapse.epoch,
                expires_at_ms: lapse.expires_at_ms,
                now_ms: lapse.observed_at_ms,
            }),
            Halt::Unstarted(reason) => RunError::Renewal(reason),
        }
    }

    async fn working<F: std::future::Future>(&mut self, work: F) -> Result<F::Output, RunError> {
        let Some(keeper) = self.keeper()? else {
            return Ok(work.await);
        };
        let mut work = std::pin::pin!(work);
        tokio::select! {
            done = &mut work => {
                self.kept(keeper).await?;
                Ok(done)
            }
            _ = keeper.halted() => {
                self.kept(keeper).await?;
                Ok(work.await)
            }
        }
    }

    async fn working_blocking<T>(&mut self, work: impl FnOnce() -> T) -> Result<T, RunError> {
        let keeper = self.keeper()?;
        let done = work();
        if let Some(keeper) = keeper {
            self.kept(keeper).await?;
        }
        Ok(done)
    }

    async fn release(&mut self) -> Result<(), RunError> {
        let (Some(admission), Some(lease)) = (self.admission, self.lease.take()) else {
            return Ok(());
        };
        for _ in 0..ADMISSION_ATTEMPTS {
            let Some(head) = self.head.clone() else {
                return Ok(());
            };
            if lease
                .current(head.record(), admission.clock.as_ref())
                .is_err()
            {
                return Ok(());
            }
            match renew(
                self.authority,
                self.scope,
                admission.clock.as_ref(),
                &head,
                &lease,
                RELEASED_TERM_MS,
            )
            .await?
            {
                Proceeded::Ran(Admitted { head, .. }) => {
                    self.head = Some(head);
                    return Ok(());
                }
                Proceeded::Conflict { .. } => {
                    self.head = self.authority.read(self.scope.cancel).await?;
                }
            }
        }
        Err(RunError::Moved {
            held: self.held.clone(),
            current: self.head.as_ref().map(|head| head.revision().to_string()),
        })
    }

    async fn budgeted(&mut self, budget: &Budget<'_>) -> Result<(), RunError> {
        let admission = self.admission.ok_or(RunError::Empty)?;
        let head = match open_account(
            self.authority,
            self.scope,
            budget.clock.as_ref(),
            self.head.as_ref(),
            self.generation,
            budget.limits,
            budget.verification,
            budget.metering.pricing(),
        )
        .await?
        {
            Proceeded::Ran(head) => head,
            Proceeded::Conflict { current } => return Err(self.moved(current)),
        };
        self.head = Some(head);
        let lease = self.admit(admission).await?;
        let lapsed: Vec<Digest> = self
            .head
            .as_ref()
            .map(|head| {
                head.record()
                    .reservations
                    .iter()
                    .filter(|entry| {
                        entry.generation == self.generation
                            && entry.settlement.is_none()
                            && entry.epoch != lease.epoch()
                    })
                    .map(|entry| entry.id)
                    .collect()
            })
            .unwrap_or_default();
        for id in lapsed {
            let head = self.head.clone().ok_or(RunError::Empty)?;
            match settle(
                self.authority,
                self.scope,
                admission.clock.as_ref(),
                &lease,
                &head,
                id,
                EnvelopeUse::Unknown,
            )
            .await?
            {
                Proceeded::Ran(Settled::Stored(head)) => self.head = Some(*head),
                Proceeded::Ran(Settled::Replayed) => {}
                Proceeded::Conflict { current } => return Err(self.moved(current)),
            }
        }
        let head = self.head.clone().ok_or(RunError::Empty)?;
        let room = implementation_room(head.record(), self.generation)
            .map_err(|error| RunError::Reservation(AccountingError::from(error).into()))?
            .ok_or(RunError::Reservation(ReservationError::NoAccount {
                generation: self.generation.0,
            }))?;
        if let Some(reason) = exhaustion(&room, &budget.limits) {
            return Err(RunError::Exhausted { reason });
        }
        let money = budget.limits.max_cost_micros.is_some();
        let allowance = budget.allowance.spent();
        self.whole = allowance.calls >= room.calls
            && allowance.processed_tokens >= room.processed_tokens
            && (!money || allowance.cost_micros >= room.cost_micros);
        self.open_envelope(
            budget,
            RUN_ENVELOPE,
            Purpose::Implementation,
            &budget.allowance,
        )
        .await
    }

    async fn open_envelope(
        &mut self,
        budget: &Budget<'_>,
        label: &str,
        purpose: Purpose,
        allowance: &Reservation,
    ) -> Result<(), RunError> {
        let admission = self.admission.ok_or(RunError::Empty)?;
        let lease = self.admit(admission).await?;
        let head = self.head.clone().ok_or(RunError::Empty)?;
        let request = EnvelopeRequest {
            label: label.to_string(),
            purpose,
            allowance: allowance.clone(),
        };
        let head = match reserve(
            self.authority,
            self.scope,
            admission.clock.as_ref(),
            &lease,
            &head,
            request,
        )
        .await?
        {
            Proceeded::Ran(head) => head,
            Proceeded::Conflict { current } => return Err(self.moved(current)),
        };
        let envelope = envelope_id(self.generation, lease.epoch(), label);
        self.account = None;
        self.envelope = Some((envelope, lease.epoch()));
        let opened = RequestAccount::open(
            &head,
            &lease,
            envelope,
            budget.metering.clone(),
            budget.clock.clone(),
            self.scope.cancel,
        )
        .and_then(|account| match &budget.calls {
            Some(calls) if !account.recording_calls(calls) => {
                Err(AccountError::CallsLogged { id: envelope })
            }
            Some(calls) => {
                calls.opened(envelope);
                Ok(account)
            }
            None => Ok(account),
        });
        self.head = Some(head);
        self.account = Some(opened?);
        Ok(())
    }

    fn closing(&self, lease: &AdmissionLease) -> Option<Settling> {
        let (envelope, epoch) = self.envelope?;
        let measured = self.account.as_ref().map_or(
            EnvelopeUse::Measured(Spent::default()),
            RequestAccount::close,
        );
        Some(Settling {
            envelope,
            used: match epoch == lease.epoch() {
                true => measured,
                false => EnvelopeUse::Unknown,
            },
        })
    }

    async fn settle_envelope(&mut self) -> Result<(), RunError> {
        let (Some(_), Some(admission)) = (self.envelope, self.admission) else {
            return Ok(());
        };
        self.head = self.authority.read(self.scope.cancel).await?;
        let lease = self.admit(admission).await?;
        let head = self.head.clone().ok_or(RunError::Empty)?;
        let settling = self.closing(&lease).ok_or(RunError::Empty)?;
        match settle(
            self.authority,
            self.scope,
            admission.clock.as_ref(),
            &lease,
            &head,
            settling.envelope,
            settling.used,
        )
        .await?
        {
            Proceeded::Ran(_) => {
                self.envelope = None;
                self.head = self.authority.read(self.scope.cancel).await?;
                Ok(())
            }
            Proceeded::Conflict { current } => Err(self.moved(current)),
        }
    }

    fn exhausted(&self, error: RunError) -> RunError {
        let refused = self
            .account
            .as_ref()
            .filter(|_| self.whole)
            .and_then(RequestAccount::exhausted);
        match (error, refused) {
            (
                RunError::Step(_) | RunError::Acceptance(_) | RunError::Development(_),
                Some(refused),
            ) => RunError::Exhausted {
                reason: refused.to_string(),
            },
            (error, _) => error,
        }
    }

    fn moved(&self, current: Option<String>) -> RunError {
        RunError::Moved {
            held: self.held.clone(),
            current,
        }
    }

    async fn fanned_out(
        &mut self,
        capability: &CapabilityDescriptor,
        repository: &Path,
        nodes: &[NodeDescriptor],
        request: FanOutRequest,
        pools: Pools,
        contents: &FactContents,
    ) -> Result<(Vec<Value>, BTreeMap<NodeId, Digest>), RunError> {
        let admission = self.admission.ok_or(RunError::Empty)?;
        let lease = self.admit(admission).await?;
        let head = self.head.clone().ok_or(RunError::Empty)?;
        let (envelope, _) = self.envelope.ok_or(RunError::Empty)?;
        let FanOutRequest {
            at,
            bound,
            policy,
            lanes,
        } = request;
        let items = lanes.len();
        let mut slots = Slots::new(
            Parent {
                capability,
                claims: vec![],
                pools,
                budget: Spent::default(),
                envelope: SharedEnvelope::open(head.record(), &lease, envelope)?,
            },
            at.as_str(),
            bound,
        )?;
        let mut demands = BTreeMap::new();
        for lane in lanes {
            let demand = demand(lane.plan.nodes())?;
            let mut input = lane.item;
            input.extend(read_facts(lane.plan.nodes(), self.facts));
            let slot = slots.add(
                lane.plan,
                &input,
                Bounds {
                    claims: vec![],
                    pools: demand,
                    budget: Spent::default(),
                },
                self.scope.cancel.child_token(),
            )?;
            demands.insert(slot, demand);
        }
        let fanned = slots
            .run(&Attempt {
                authority: self.authority,
                scope: self.scope,
                repository,
                clock: admission.clock.as_ref(),
                lease: &lease,
                account: self.account.as_ref(),
                term_ms: admission.term_ms,
                contents,
            })
            .await?;
        self.lease = Some(fanned.lease.clone());
        self.head = self.authority.read(self.scope.cancel).await?;
        let paths = |slots: Vec<NodeId>| {
            slots
                .into_iter()
                .map(|slot| slot.as_str().to_string())
                .collect()
        };
        self.fan_outs.push(FanOutView {
            at: at.clone(),
            bound,
            required: policy.required_successes(),
            pools,
            slots: fanned
                .slots
                .iter()
                .map(|result| SlotView {
                    slot: result.slot.clone(),
                    outcome: match &result.outcome {
                        SlotOutcome::Accepted(_) => "accepted",
                        SlotOutcome::Rejected { .. } => "rejected",
                        SlotOutcome::Cancelled { .. } => "cancelled",
                        SlotOutcome::Unstarted(_) => "unstarted",
                    },
                    admitted: fanned.admitted.contains(&result.slot),
                    demand: demands.get(&result.slot).copied().unwrap_or_default(),
                })
                .collect(),
        });
        let passed = matches!(policy.join(&fanned.slots), Joined::Passed { .. });
        let settled = settled_lanes(nodes, &at, bound, items, passed, &fanned.slots)?;
        match policy.settle(fanned.slots) {
            Joined::Passed { selected } => Ok((
                selected.into_iter().map(|(_, output)| output).collect(),
                settled,
            )),
            Joined::Suspended {
                required,
                accepted,
                open,
            } => Err(RunError::FanOutSuspended {
                at: at.as_str().to_string(),
                required,
                accepted,
                open: paths(open),
            }),
            Joined::Unreachable {
                required,
                accepted,
                rejected,
            } => Err(RunError::FanOutUnreachable {
                at: at.as_str().to_string(),
                required,
                accepted,
                rejected: paths(rejected),
            }),
        }
    }

    fn evidence(&self, value: &Value) -> Result<ArtifactRef, RunError> {
        let bytes = serde_json::to_vec(value)
            .map_err(|error| RunError::Unserializable("evidence", error.to_string()))?;
        Ok(self.writer.blob(ArtifactKind::Evidence, &bytes)?)
    }
}

pub async fn run(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    repository: &Path,
    work: Work<'_>,
) -> Result<Ran, RunError> {
    run_with(
        authority,
        scope,
        repository,
        work,
        None,
        &FactContents::default(),
    )
    .await
}

pub async fn run_reading(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    repository: &Path,
    work: Work<'_>,
    observed: &[Observed],
) -> Result<Ran, RunError> {
    let contents =
        FactContents::bound(work.facts, observed).map_err(|reasons| RunError::Blocked {
            cause: Blocking::Facts,
            reasons,
        })?;
    run_with(authority, scope, repository, work, None, &contents).await
}

pub async fn run_edited(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    repository: &Path,
    work: Work<'_>,
    editing: Editing<'_>,
) -> Result<Ran, EditError> {
    editable(&work, work.plan.nodes())?;
    let contents = FactContents::default();
    Ok(run_with(
        authority,
        scope,
        repository,
        work,
        Some(&editing),
        &contents,
    )
    .await?)
}

fn editable(work: &Work<'_>, nodes: &[NodeDescriptor]) -> Result<(), EditRefusal> {
    if nodes.len() != 1 || nodes.iter().any(|node| node.producer.is_none()) {
        return Err(EditRefusal::Shape { nodes: nodes.len() });
    }
    let Some(acceptance) = &work.acceptance else {
        return Ok(());
    };
    if acceptance.developer.is_some() {
        return Err(EditRefusal::Ambiguous);
    }
    match acceptance.profile.sensors().is_empty() {
        true => Ok(()),
        false => Err(EditRefusal::Sensors),
    }
}

async fn run_with(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    repository: &Path,
    work: Work<'_>,
    editing: Option<&Editing<'_>>,
    contents: &FactContents,
) -> Result<Ran, RunError> {
    let nodes = work.plan.nodes().to_vec();
    supported(&work, &nodes, editing.is_some())?;
    unobserved(&work, &nodes)?;
    let head = authority.read(scope.cancel).await?;
    let held = head.as_ref().map(|head| head.revision().to_string());
    let current = head
        .as_ref()
        .map(|head| head.record().clone())
        .unwrap_or_else(|| WorkRecord::empty(authority.work().clone()));
    let generation = GenerationId::of(&work.request);
    admitted(&work, &current, generation)?;
    authority
        .authorize(scope, held.as_deref(), &current)
        .await?;
    let budgeted = work.budget.as_ref().map(|budget| Admission {
        clock: budget.clock.clone(),
        owner: budget.owner,
        term_ms: budget.term_ms,
    });
    let mut session = Session {
        authority,
        scope,
        repository: repository.to_path_buf(),
        reader: ObjectReader::new(repository)?,
        writer: ObjectWriter::new(repository)?,
        held,
        head,
        producer: controller(work.descriptor)?,
        facts: work.facts,
        generation,
        admission: budgeted
            .as_ref()
            .or(work.tail.as_ref().map(|tail| &tail.admission)),
        lease: None,
        account: None,
        envelope: None,
        whole: false,
        lapses: Vec::new(),
        measured: None,
        fan_outs: Vec::new(),
        spent: None,
    };
    let ran = match &work.budget {
        Some(budget) => match session.budgeted(budget).await {
            Ok(()) => proceed(&mut session, repository, &work, &nodes, editing, contents).await,
            Err(RunError::Exhausted { reason })
                if editing.is_none()
                    && !drafts(&work)
                    && retained_whole(&session, &work, &nodes).unwrap_or(false) =>
            {
                session.spent = Some(reason);
                proceed(&mut session, repository, &work, &nodes, editing, contents).await
            }
            Err(refused) => Err(refused),
        },
        None => proceed(&mut session, repository, &work, &nodes, editing, contents).await,
    };
    let ran = ran.map_err(|error| session.exhausted(error));
    let ran = match (ran, session.envelope) {
        (Err(error), Some((envelope, _))) => match session.settle_envelope().await {
            Ok(()) => Err(error),
            Err(settlement) => Err(RunError::SettlementFailed {
                envelope,
                error: Box::new(error),
                settlement: Box::new(settlement),
            }),
        },
        (ran, _) => ran,
    };
    match ran {
        Err(error)
            if error.exhausts_the_budget()
                || matches!(
                    error,
                    RunError::Development(_) | RunError::Rejected(..) | RunError::Declined { .. }
                ) =>
        {
            match session.release().await {
                Ok(()) => Err(error),
                Err(release) => Err(release),
            }
        }
        ran => ran.map(|ran| Ran {
            rejection: ran
                .rejection
                .filter(|_| editing.is_some_and(|editing| editing.editor.writes_its_rejection())),
            ..ran
        }),
    }
}

fn drafts(work: &Work<'_>) -> bool {
    work.acceptance.as_ref().is_some_and(|acceptance| {
        acceptance.developer.is_some()
            && acceptance.profile.feedback() != DevelopmentFeedback::FinalGate
    })
}

fn retained_whole(
    session: &Session<'_, '_>,
    work: &Work<'_>,
    nodes: &[NodeDescriptor],
) -> Result<bool, RunError> {
    let outputs = session.outputs();
    if nodes.is_empty() || outputs.is_empty() {
        return Ok(false);
    }
    let boundary = work.input.to_string();
    let keys = keyed(
        nodes,
        session.generation,
        &boundary,
        outputs,
        &[],
        &BTreeMap::new(),
    )?;
    let observed = Current {
        generation: session.generation,
        inputs: keys
            .iter()
            .map(|(node, key)| (node.clone(), key.input))
            .collect(),
        facts: work.facts.to_vec(),
        producers: BTreeMap::new(),
    };
    let checks = ArtifactChecks::inspect(&session.reader, outputs);
    let assessment = assess_settled(&work.plan, &observed, outputs, &checks, &BTreeSet::new())?;
    Ok(assessment.permits_mutation()
        && nodes.iter().all(|node| {
            matches!(assessment.nodes().get(&node.path), Some(Reuse::Valid))
                && keys
                    .get(&node.path)
                    .is_some_and(|key| session.intact(key).is_some())
        }))
}

impl RunError {
    pub fn exhausts_the_budget(&self) -> bool {
        matches!(
            self,
            RunError::Exhausted { .. }
                | RunError::Reservation(
                    ReservationError::VerificationWithheld { .. }
                        | ReservationError::VerificationAllowance { .. }
                        | ReservationError::Accounting(AccountingError::Budget(
                            fiddle_core::BudgetError::Exhausted { .. }
                                | fiddle_core::BudgetError::Expired { .. },
                        )),
                )
        )
    }
}

async fn proceed(
    session: &mut Session<'_, '_>,
    repository: &Path,
    work: &Work<'_>,
    nodes: &[NodeDescriptor],
    editing: Option<&Editing<'_>>,
    contents: &FactContents,
) -> Result<Ran, RunError> {
    if let (Some(acceptance), Some(editing)) = (work.acceptance.as_ref(), editing) {
        let producing = Producing::Edit(editing);
        return developed(session, repository, work, nodes, acceptance, producing).await;
    }
    if let Some((acceptance, developer)) = work.acceptance.as_ref().and_then(|acceptance| {
        (acceptance.profile.feedback() != DevelopmentFeedback::FinalGate)
            .then_some(acceptance.developer)
            .flatten()
            .map(|developer| (acceptance, developer))
    }) {
        let producing = Producing::Draft(developer);
        return developed(session, repository, work, nodes, acceptance, producing).await;
    }
    let generation = session.generation;
    let boundary = work.input.to_string();
    let mut executed: Vec<NodeId> = Vec::new();
    let mut finished = None;
    let mut fanned: BTreeMap<NodeId, Vec<Value>> = BTreeMap::new();
    let mut slotted: BTreeMap<NodeId, Digest> = BTreeMap::new();
    let passes = nodes.len().saturating_mul(2).saturating_add(1);
    for _ in 0..passes {
        let outputs = session.outputs().to_vec();
        let keys = keyed(nodes, generation, &boundary, &outputs, &[], &slotted)?;
        let observed = Current {
            generation,
            inputs: keys
                .iter()
                .map(|(node, key)| (node.clone(), key.input))
                .collect(),
            facts: work.facts.to_vec(),
            producers: BTreeMap::new(),
        };
        let checks = ArtifactChecks::inspect(&session.reader, &outputs);
        let settled: BTreeSet<NodeId> = slotted.keys().cloned().collect();
        let assessment = assess_settled(&work.plan, &observed, &outputs, &checks, &settled)?;
        if !assessment.permits_mutation() {
            return Err(blocked(&assessment));
        }
        let retained = hydrated(session, &keys, assessment.nodes(), &settled)?;
        let changes = |fresh: &[(NodeId, Value)]| {
            changes_the_record(
                nodes, generation, &boundary, &outputs, fresh, &slotted, work.facts,
            )
        };
        let account = session.account.clone();
        let delegating = session.envelope.is_some();
        let advanced = session
            .working_blocking(|| {
                work.plan.advance_reading(
                    &retained,
                    &changes,
                    account.as_ref(),
                    delegating.then_some(&fanned),
                    contents,
                )
            })
            .await?
            .map_err(RunError::Step)?;
        executed.extend(advanced.executed.iter().cloned());
        let keys = keyed(
            nodes,
            generation,
            &boundary,
            &outputs,
            &advanced.fresh,
            &slotted,
        )?;
        let mut bindings = Vec::with_capacity(advanced.fresh.len());
        for (node, value) in &advanced.fresh {
            let descriptor = nodes
                .iter()
                .find(|descriptor| descriptor.path == *node)
                .ok_or_else(|| RunError::Untraced(node.as_str().to_string()))?;
            bindings.push(bound(
                session,
                work.descriptor,
                descriptor,
                &keys[node],
                value,
            )?);
        }
        if !bindings.is_empty() {
            session
                .publish(&bindings, advanced.output.is_some())
                .await?;
        }
        if let Some(request) = advanced.fan_out {
            let at = request.at.clone();
            let (selected, lanes) = session
                .fanned_out(
                    work.descriptor,
                    repository,
                    nodes,
                    request,
                    work.resources,
                    contents,
                )
                .await?;
            fanned.insert(at, selected);
            slotted.extend(lanes);
            continue;
        }
        if let Some(output) = advanced.output {
            finished = Some((output, advanced.visited));
            break;
        }
    }
    let Some((output, visited)) = finished else {
        return Err(RunError::Unbounded(passes));
    };
    let terminal = visited.last().cloned().ok_or(RunError::Empty)?;
    let keys = keyed(
        nodes,
        generation,
        &boundary,
        session.outputs(),
        &[],
        &slotted,
    )?;
    let outputs: Vec<OutputBinding> = visited
        .iter()
        .filter_map(|node| session.intact(&keys[node]).cloned())
        .collect();
    let reused = visited
        .iter()
        .filter(|node| !executed.contains(node))
        .cloned()
        .collect();
    let (binding, candidate) = session
        .intact(&keys[&terminal])
        .and_then(|binding| {
            binding
                .artifacts
                .iter()
                .find(|artifact| artifact.kind == ArtifactKind::Candidate)
                .map(|candidate| (binding.clone(), candidate.clone()))
        })
        .ok_or_else(|| RunError::Hydrate {
            node: terminal.as_str().to_string(),
            reason: "the record holds no candidate for it".to_string(),
        })?;

    let concluded = TerminalKind::of(&output);
    let reached = Reached {
        terminal,
        output,
        candidate,
        binding,
    };
    if let Some(kind) = concluded.filter(|kind| *kind != TerminalKind::Finished) {
        return unfinished(
            session,
            work,
            nodes,
            Unfinished {
                executed,
                reused,
                outputs,
                reached,
                kind,
            },
        )
        .await;
    }
    let (evaluation, accepted) = match &work.acceptance {
        None => (None, None),
        Some(acceptance) => {
            let (stage, binding) =
                evaluated(session, repository, &reached, work, nodes, acceptance).await?;
            (Some(stage), Some(binding))
        }
    };
    finish(
        session,
        work,
        nodes,
        Finishing {
            executed,
            reused,
            outputs,
            reached,
            evaluation,
            accepted,
            terminal: concluded,
        },
    )
    .await
}

struct Finishing {
    executed: Vec<NodeId>,
    reused: Vec<NodeId>,
    outputs: Vec<OutputBinding>,
    reached: Reached,
    evaluation: Option<Stage>,
    accepted: Option<Digest>,
    terminal: Option<TerminalKind>,
}

async fn finish(
    session: &mut Session<'_, '_>,
    work: &Work<'_>,
    nodes: &[NodeDescriptor],
    finishing: Finishing,
) -> Result<Ran, RunError> {
    let Finishing {
        executed,
        reused,
        outputs,
        reached,
        evaluation,
        accepted,
        terminal,
    } = finishing;
    if let Some(kind) = terminal.filter(|kind| *kind != TerminalKind::Finished) {
        return Err(RunError::Unfinished(kind));
    }
    let generation = session.generation;
    let mut effects = Vec::new();
    let mut suspended = None;
    if let Some(tail) = &work.tail {
        let declared = declared(work, nodes);
        let checkout =
            CandidateTree::new(&session.repository, &tail.context.work, &reached.candidate);
        let mut receipts = Vec::with_capacity(tail.steps.len());
        for step in tail
            .steps
            .iter()
            .filter(|step| step.effect.applies_to(&reached.output))
        {
            let delivery = Delivering {
                tail,
                step,
                reached: &reached,
                evaluation: accepted.as_ref(),
                declared: &declared,
                checkout: Some(&checkout),
                receipts: &receipts,
                findings: &[],
            };
            let (stage, suspension, receipt) = delivered(session, &delivery).await?;
            effects.push(stage);
            if suspension.is_some() {
                suspended = suspension;
                break;
            }
            receipts.push(Receipt {
                segment: step.segment.to_string(),
                value: receipt,
            });
        }
    }
    session.settle_envelope().await?;
    session.release().await?;
    let revision = session
        .head
        .as_ref()
        .map(|head| head.revision().to_string())
        .ok_or(RunError::Empty)?;
    Ok(Ran {
        revision,
        generation,
        executed,
        reused,
        outputs,
        evaluation,
        effects,
        suspended,
        terminal,
        rejection: None,
        output: Some(reached.output.clone()),
        lapses: std::mem::take(&mut session.lapses),
        context: session.measured.take(),
        fan_outs: std::mem::take(&mut session.fan_outs),
    })
}

type Drafted = (Value, ArtifactRef, ArtifactRef);

enum Stop {
    Concluded(TerminalKind, Drafted),
    Failed(String),
}

struct Drafting<'a> {
    producing: Producing<'a>,
    input: &'a Value,
    repository: &'a Path,
    base: &'a ObjectId,
    cancel: tokio_util::sync::CancellationToken,
    writer: ObjectWriter,
    generation: GenerationId,
    node: &'a NodeId,
    review: Option<Spent>,
    drafts: std::sync::Mutex<Vec<Drafted>>,
    stop: std::sync::Mutex<Option<Stop>>,
    context: Option<ContextSettings>,
    measured: std::sync::Mutex<Option<ContextMeasure>>,
}

impl Drafting<'_> {
    fn stopped(&self, stop: Stop) -> NoCandidate {
        *self
            .stop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stop);
        NoCandidate
    }

    fn drafted(&self, candidate: &ArtifactRef) -> Option<Drafted> {
        self.drafts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|(_, _, drafted)| drafted == candidate)
            .cloned()
    }

    async fn edited(
        &self,
        editing: &Editing<'_>,
        turn: &Turn<'_>,
        context: Option<&AttemptContext>,
    ) -> Result<(Value, ArtifactRef), String> {
        let scratch = tempfile::Builder::new()
            .prefix("edit-")
            .tempdir_in(editing.scratch)
            .map_err(|error| format!("the edit workspace cannot be prepared: {}", error.kind()))?;
        let base = editing.editor.extends().unwrap_or(self.base);
        let mut workspace = Workspace::create_at(
            self.repository,
            scratch.path(),
            &AttemptId(EDIT_WORKSPACE.to_string()),
            base.as_str(),
            self.cancel.clone(),
        )
        .map_err(|_| format!("the edit workspace cannot be cut from the declared base {base}"))?;
        let edited = editing
            .editor
            .edit(&Edit {
                input: self.input,
                attempt: turn.attempt,
                failure: turn.failure,
                account: turn.account,
                context,
                workspace: &workspace,
            })
            .await;
        let value = within_allowance(edited, context)?;
        let candidate = self
            .writer
            .harvest(
                base,
                &workspace,
                editing.bounds,
                &candidate_message(self.generation, self.node),
            )
            .map_err(|error| format!("the edited workspace was not harvested: {error}"))?;
        workspace
            .remove()
            .map_err(|error| crate::workspace::left_on_disk(&error, workspace.attempt()))?;
        Ok((value, candidate))
    }

    fn measure(&self, context: Option<&AttemptContext>) {
        if let Some(context) = context {
            let mut measured = self
                .measured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *measured = Some(measured.unwrap_or_default().plus(context.measured()));
        }
    }
}

struct Sensing<'a> {
    turn: &'a evaluation::Sensors<'a>,
    writer: &'a ObjectWriter,
    generation: GenerationId,
    node: &'a NodeId,
}

#[async_trait::async_trait]
impl DraftSensors for Sensing<'_> {
    fn offered(&self) -> Vec<&str> {
        self.turn.offered()
    }

    async fn sense(&self, name: &str, draft: &Value) -> Result<Reading, SensorRefused> {
        let (_, candidate) =
            written(self.writer, self.generation, self.node, draft).map_err(|_| {
                SensorRefused::Acceptance(AcceptanceError::Workspace(
                    "the draft could not be written as a candidate".to_string(),
                ))
            })?;
        self.turn.sense(name, &candidate).await
    }
}

#[async_trait::async_trait]
impl Developer for Drafting<'_> {
    fn debits_account(&self) -> bool {
        match self.producing {
            Producing::Draft(developer) => developer.debits_account(),
            Producing::Edit(editing) => editing.editor.debits_account(),
        }
    }

    async fn attempt(&self, turn: &Turn<'_>) -> Result<ArtifactRef, NoCandidate> {
        let withheld = match (turn.account, self.review) {
            (Some(account), Some(review)) => Some(
                account
                    .withhold(review)
                    .map_err(|refused| self.stopped(Stop::Failed(refused.to_string())))?,
            ),
            _ => None,
        };
        let context = self.context.map(AttemptContext::open);
        let produced = match self.producing {
            Producing::Draft(developer) => {
                let sensing = Sensing {
                    turn: turn.sensors,
                    writer: &self.writer,
                    generation: self.generation,
                    node: self.node,
                };
                let drafted = developer
                    .draft(&Draft {
                        input: self.input,
                        attempt: turn.attempt,
                        failure: turn.failure,
                        account: turn.account,
                        sensors: &sensing,
                        context: context.as_ref(),
                    })
                    .await;
                self.measure(context.as_ref());
                within_allowance(drafted, context.as_ref()).and_then(|value| {
                    written(&self.writer, self.generation, self.node, &value)
                        .map(|(json, candidate)| (value, json, candidate))
                        .map_err(|error| error.to_string())
                })
            }
            Producing::Edit(editing) => {
                let edited = self.edited(editing, turn, context.as_ref()).await;
                self.measure(context.as_ref());
                edited.and_then(|(value, candidate)| {
                    json_of(&self.writer, &value)
                        .map(|json| (value, json, candidate))
                        .map_err(|error| error.to_string())
                })
            }
        };
        let (value, json, candidate) =
            produced.map_err(|reason| self.stopped(Stop::Failed(reason)))?;
        drop(withheld);
        let drafted = (value, json, candidate.clone());
        if let Some(kind) =
            TerminalKind::of(&drafted.0).filter(|kind| *kind != TerminalKind::Finished)
        {
            return Err(self.stopped(Stop::Concluded(kind, drafted)));
        }
        self.drafts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(drafted);
        Ok(candidate)
    }
}

pub(crate) fn written(
    writer: &ObjectWriter,
    generation: GenerationId,
    node: &NodeId,
    value: &Value,
) -> Result<(ArtifactRef, ArtifactRef), RunError> {
    let json = json_of(writer, value)?;
    let candidate = writer.candidate(
        &[(OUTPUT_FILE, &json)],
        &candidate_message(generation, node),
    )?;
    Ok((json, candidate))
}

fn json_of(writer: &ObjectWriter, value: &Value) -> Result<ArtifactRef, RunError> {
    let output = serde_json::to_vec(value)
        .map_err(|error| RunError::Unserializable("output", error.to_string()))?;
    Ok(writer.blob(ArtifactKind::Json, &output)?)
}

fn candidate_message(generation: GenerationId, node: &NodeId) -> String {
    format!("fiddle candidate {} {}", generation.0, node.as_str())
}

async fn developed(
    session: &mut Session<'_, '_>,
    repository: &Path,
    work: &Work<'_>,
    nodes: &[NodeDescriptor],
    acceptance: &Acceptance<'_>,
    producing: Producing<'_>,
) -> Result<Ran, RunError> {
    let generation = session.generation;
    let boundary = work.input.to_string();
    let node = nodes.first().ok_or(RunError::Empty)?;
    let keys = keyed(
        nodes,
        generation,
        &boundary,
        session.outputs(),
        &[],
        &BTreeMap::new(),
    )?;
    let key = keys[&node.path].clone();
    let read: Vec<FactBinding> = work
        .facts
        .iter()
        .filter(|fact| node.requirements.facts.contains(&fact.source))
        .cloned()
        .collect();
    let current = |binding: &&OutputBinding| retains(&binding.facts, &read);
    let mut resumed = None;
    if let Some(binding) = session.intact(&key).filter(current).cloned() {
        let json = json_under(session.outputs(), &key)
            .cloned()
            .ok_or_else(|| RunError::Hydrate {
                node: node.path.as_str().to_string(),
                reason: "the record holds no json output under its key".to_string(),
            })?;
        let output = match session.reader.resolve(&json) {
            Ok(ResolvedArtifact::Json(value)) => value,
            _ => {
                return Err(RunError::Hydrate {
                    node: node.path.as_str().to_string(),
                    reason: "its json artifact cannot be read".to_string(),
                })
            }
        };
        let candidate = candidate_of(&binding, &node.path)?;
        if let Some(kind) = TerminalKind::of(&output).filter(|kind| *kind != TerminalKind::Finished)
        {
            return unfinished(
                session,
                work,
                nodes,
                Unfinished {
                    executed: vec![],
                    reused: vec![node.path.clone()],
                    outputs: vec![binding.clone()],
                    reached: Reached {
                        terminal: node.path.clone(),
                        output,
                        candidate,
                        binding,
                    },
                    kind,
                },
            )
            .await;
        }
        let reached = Reached {
            terminal: node.path.clone(),
            output,
            candidate,
            binding: binding.clone(),
        };
        resumed = repairable(session, repository, &reached, &work.request, acceptance)?;
    }
    if let (Some(binding), None) = (session.intact(&key).filter(current).cloned(), &resumed) {
        let candidate = candidate_of(&binding, &node.path)?;
        let output = hydrated_json(session, &key, &node.path)?;
        let reached = Reached {
            terminal: node.path.clone(),
            output,
            candidate,
            binding: binding.clone(),
        };
        let (stage, accepted) =
            evaluated(session, repository, &reached, work, nodes, acceptance).await?;
        let terminal = TerminalKind::of(&reached.output);
        return finish(
            session,
            work,
            nodes,
            Finishing {
                executed: vec![],
                reused: vec![node.path.clone()],
                outputs: vec![binding],
                reached,
                evaluation: Some(stage),
                accepted: Some(accepted),
                terminal,
            },
        )
        .await;
    }
    let review = match acceptance.validator.review {
        SemanticReview::Required { .. } => work.budget.as_ref().map(|budget| budget.review.spent()),
        SemanticReview::NotDeclared => None,
    };
    let drafting = Drafting {
        producing,
        input: work.input,
        repository,
        base: &acceptance.oracle.base,
        cancel: session.scope.cancel.clone(),
        writer: ObjectWriter::new(repository)?,
        generation,
        node: &node.path,
        review,
        drafts: std::sync::Mutex::new(Vec::new()),
        stop: std::sync::Mutex::new(None),
        context: work.context,
        measured: std::sync::Mutex::new(None),
    };
    let first = resumed.as_ref().map_or(0, |resumed| resumed.attempt);
    let account = session.account.clone();
    let subject = acceptance.subject.and_then(|subject| subject(work.input));
    let developed = session
        .working(develop_from(
            &Development {
                repository,
                requirements: &work.request,
                subject: subject.as_deref(),
                oracle: acceptance.oracle,
                validator: acceptance.validator,
                profile: acceptance.profile,
                account: account.as_ref(),
            },
            resumed,
            &drafting,
            acceptance.worker,
            acceptance.reviewer,
        ))
        .await?;
    let measured = drafting
        .measured
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    session.measured = accumulated(session.measured, measured);
    let stage_node = stage(&node.path, ACCEPTANCE)?;
    let (attempts, abandoned) = match developed {
        Ok(developed) => (developed.attempts, None),
        Err(abandoned) => (abandoned.attempts.clone(), Some(abandoned.to_string())),
    };
    let stop = drafting
        .stop
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    let settles_last = abandoned.is_none();
    let mut last = None;
    for (index, evaluated) in attempts.iter().enumerate() {
        let (value, json, candidate) =
            drafting
                .drafted(&evaluated.binding.candidate)
                .ok_or_else(|| RunError::Hydrate {
                    node: node.path.as_str().to_string(),
                    reason: "develop evaluated a candidate the developer did not draft".to_string(),
                })?;
        let binding = drafted(
            session,
            work.descriptor,
            node,
            &key,
            json,
            candidate.clone(),
        )?;
        session.keep(std::slice::from_ref(&binding)).await?;
        let mut evidence = serde_json::from_slice::<Value>(&evaluated.evidence()?)
            .map_err(|error| RunError::Unserializable("evidence", error.to_string()))?;
        evidence[ATTEMPT] = serde_json::json!(first + index as u32);
        evidence[FAILURE] =
            serde_json::to_value(GateFailure::of(evaluated, &acceptance.validator.review))
                .map_err(|error| RunError::Unserializable("failure", error.to_string()))?;
        let bytes = serde_json::to_vec(&evidence)
            .map_err(|error| RunError::Unserializable("evidence", error.to_string()))?;
        let evidence = session.writer.blob(ArtifactKind::Evidence, &bytes)?;
        let evaluation = OutputBinding {
            key: evaluation_key(generation, &stage_node, &evaluated.binding),
            producer: session.producer,
            facts: vec![],
            artifacts: vec![candidate.clone(), evidence],
            evidence: vec![],
        };
        let id = evaluation.id();
        session
            .publish(&[evaluation], settles_last && index + 1 == attempts.len())
            .await?;
        last = Some((
            value,
            candidate,
            binding,
            id,
            evaluated.verdict.clone(),
            findings_of(
                &evaluated.verdict,
                evaluated
                    .judgment
                    .as_ref()
                    .map(|judgment| judgment.rationale.as_str()),
            ),
        ));
    }
    match stop {
        Some(Stop::Concluded(kind, (output, json, candidate))) => {
            let binding = drafted(
                session,
                work.descriptor,
                node,
                &key,
                json,
                candidate.clone(),
            )?;
            session.keep(std::slice::from_ref(&binding)).await?;
            return unfinished(
                session,
                work,
                nodes,
                Unfinished {
                    executed: vec![node.path.clone()],
                    reused: vec![],
                    outputs: vec![binding.clone()],
                    reached: Reached {
                        terminal: node.path.clone(),
                        output,
                        candidate,
                        binding,
                    },
                    kind,
                },
            )
            .await;
        }
        Some(Stop::Failed(reason)) => {
            return Err(RunError::Development(counted(
                format!(
                    "{reason}; {} attempts were evaluated and retained before it",
                    attempts.len()
                ),
                session.measured,
            )));
        }
        _ => {}
    }
    if let Some(reason) = abandoned {
        return Err(RunError::Development(counted(reason, session.measured)));
    }
    let (output, candidate, binding, accepted, verdict, findings) = last.ok_or(RunError::Empty)?;
    if verdict != Verdict::Accepted {
        let reached = Reached {
            terminal: node.path.clone(),
            output,
            candidate,
            binding,
        };
        let told = told(session, work, nodes, &reached, Some(&accepted), &findings).await?;
        let verdict = serde_json::to_value(&verdict)
            .map_err(|error| RunError::Unserializable("verdict", error.to_string()))?;
        return Err(RunError::Rejected(
            verdict.to_string(),
            told.effects,
            reached.output,
        ));
    }
    let terminal = TerminalKind::of(&output);
    finish(
        session,
        work,
        nodes,
        Finishing {
            executed: vec![node.path.clone()],
            reused: vec![],
            outputs: vec![binding.clone()],
            reached: Reached {
                terminal: node.path.clone(),
                output,
                candidate,
                binding,
            },
            evaluation: Some(Stage {
                node: stage_node,
                reused: false,
                claim: None,
                held: None,
            }),
            accepted: Some(accepted),
            terminal,
        },
    )
    .await
}

struct Told {
    effects: Vec<Stage>,
    suspended: Option<Suspension>,
}

async fn told(
    session: &mut Session<'_, '_>,
    work: &Work<'_>,
    nodes: &[NodeDescriptor],
    reached: &Reached,
    evaluation: Option<&Digest>,
    findings: &[String],
) -> Result<Told, RunError> {
    let mut told = Told {
        effects: Vec::new(),
        suspended: None,
    };
    let Some(tail) = &work.tail else {
        return Ok(told);
    };
    let declared = declared(work, nodes);
    let steps = match (evaluation, TerminalKind::of(&reached.output)) {
        (None, Some(TerminalKind::NoChange)) => tail.no_change,
        (None, Some(TerminalKind::NeedsInput)) => tail.needs_input,
        _ => tail.rejected,
    };
    for step in steps
        .iter()
        .filter(|step| step.effect.applies_to(&reached.output))
    {
        let delivery = Delivering {
            tail,
            step,
            reached,
            evaluation,
            declared: &declared,
            checkout: None,
            receipts: &[],
            findings,
        };
        let (stage, suspension, _) = delivered(session, &delivery).await?;
        told.effects.push(stage);
        if suspension.is_some() {
            told.suspended = suspension;
            break;
        }
    }
    Ok(told)
}

struct Unfinished {
    executed: Vec<NodeId>,
    reused: Vec<NodeId>,
    outputs: Vec<OutputBinding>,
    reached: Reached,
    kind: TerminalKind,
}

fn findings_of(verdict: &Verdict, rationale: Option<&str>) -> Vec<String> {
    match verdict {
        Verdict::Accepted => vec![],
        Verdict::Rejected { failed } => failed.clone(),
        Verdict::Unsatisfied => rationale.into_iter().map(str::to_string).collect(),
    }
}

async fn unfinished(
    session: &mut Session<'_, '_>,
    work: &Work<'_>,
    nodes: &[NodeDescriptor],
    unfinished: Unfinished,
) -> Result<Ran, RunError> {
    let Unfinished {
        executed,
        reused,
        outputs,
        reached,
        kind,
    } = unfinished;
    let told = match kind {
        TerminalKind::Rejected | TerminalKind::NoChange | TerminalKind::NeedsInput => {
            told(session, work, nodes, &reached, None, &[]).await?
        }
        _ => Told {
            effects: vec![],
            suspended: None,
        },
    };
    let rejection = TerminalKind::reason(&reached.output);
    let question = TerminalKind::question(&reached.output);
    let terminal = reached.terminal;
    session.settle_envelope().await?;
    session.release().await?;
    let revision = session
        .head
        .as_ref()
        .map(|head| head.revision().to_string())
        .ok_or(RunError::Empty)?;
    Ok(Ran {
        revision,
        generation: session.generation,
        executed,
        reused,
        outputs,
        evaluation: None,
        effects: told.effects,
        suspended: match kind {
            TerminalKind::NeedsInput => told.suspended.or(Some(Suspension {
                node: terminal,
                reason: NEEDS_INPUT,
                detail: match question {
                    Some(question) => {
                        format!("the agent step asks for input before it can finish: {question}")
                    }
                    None => "the agent step asks for input before it can finish".to_string(),
                },
                inspection: vec![],
                refusal: None,
            })),
            _ => told.suspended,
        },
        terminal: Some(kind),
        rejection,
        output: Some(reached.output),
        lapses: std::mem::take(&mut session.lapses),
        context: session.measured.take(),
        fan_outs: std::mem::take(&mut session.fan_outs),
    })
}

fn hydrated_json(
    session: &Session<'_, '_>,
    key: &NodeKey,
    node: &NodeId,
) -> Result<Value, RunError> {
    let unread = |reason: &str| RunError::Hydrate {
        node: node.as_str().to_string(),
        reason: reason.to_string(),
    };
    let json = json_under(session.outputs(), key)
        .cloned()
        .ok_or_else(|| unread("the record holds no json output under its key"))?;
    match session.reader.resolve(&json) {
        Ok(ResolvedArtifact::Json(value)) => Ok(value),
        _ => Err(unread("its json artifact cannot be read")),
    }
}

fn repairable(
    session: &Session<'_, '_>,
    repository: &Path,
    reached: &Reached,
    request: &RequestKey,
    acceptance: &Acceptance<'_>,
) -> Result<Option<Resumed>, RunError> {
    if acceptance.profile.feedback() != DevelopmentFeedback::OnFailure {
        return Ok(None);
    }
    let expected = expected_evaluation(session, repository, reached, request, acceptance)?;
    let Some(binding) = session.intact(&expected) else {
        return Ok(None);
    };
    let evidence = binding
        .artifacts
        .iter()
        .filter(|artifact| artifact.kind == ArtifactKind::Evidence)
        .find_map(|artifact| match session.reader.resolve(artifact) {
            Ok(ResolvedArtifact::Evidence(bytes)) => serde_json::from_slice::<Value>(&bytes).ok(),
            _ => None,
        });
    let Some(evidence) = evidence else {
        return Ok(None);
    };
    let attempt = evidence[ATTEMPT]
        .as_u64()
        .and_then(|attempt| u32::try_from(attempt).ok());
    let failure = GateFailure::read(&evidence[FAILURE]);
    Ok(match (attempt, failure) {
        (Some(attempt), Some(failure))
            if failure.verdict != Verdict::Accepted && attempt < acceptance.profile.repairs() =>
        {
            Some(Resumed {
                attempt: attempt + 1,
                failure,
            })
        }
        _ => None,
    })
}

fn expected_evaluation(
    session: &Session<'_, '_>,
    repository: &Path,
    reached: &Reached,
    request: &RequestKey,
    acceptance: &Acceptance<'_>,
) -> Result<NodeKey, RunError> {
    Ok(evaluation_key(
        session.generation,
        &stage(&reached.terminal, ACCEPTANCE)?,
        &EvaluationBinding {
            candidate: reached.candidate.clone(),
            requirements: request.0,
            rules: evaluation::rules(repository, acceptance.oracle)?,
            validator: acceptance.validator.digest()?,
            environment: acceptance.worker.environment(&acceptance.validator.checks),
        },
    ))
}

fn candidate_of(binding: &OutputBinding, node: &NodeId) -> Result<ArtifactRef, RunError> {
    binding
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == ArtifactKind::Candidate)
        .cloned()
        .ok_or_else(|| RunError::Hydrate {
            node: node.as_str().to_string(),
            reason: "the record holds no candidate for it".to_string(),
        })
}

fn supported(work: &Work<'_>, nodes: &[NodeDescriptor], editing: bool) -> Result<(), RunError> {
    if let Some(acceptance) = &work.acceptance {
        acceptance.profile.admit(acceptance.validator.digest()?)?;
        let developed = (acceptance.developer.is_some() || editing)
            && nodes.len() == 1
            && nodes.iter().all(|node| node.producer.is_some());
        if acceptance.profile.feedback() != DevelopmentFeedback::FinalGate && !developed {
            return Err(RunError::Cadence(acceptance.profile.feedback()));
        }
    }
    if let Some(lane) = nodes.iter().find(|node| {
        node.producer.is_some()
            && node
                .within
                .iter()
                .any(|enclosure| matches!(enclosure.construct, Construct::FanOut { .. }))
    }) {
        return Err(FanOutError::ProducedLane(lane.path.as_str().to_string()).into());
    }
    let enclosed: BTreeSet<&NodeId> = nodes
        .iter()
        .filter(|node| !node.within.is_empty())
        .map(|node| &node.path)
        .collect();
    let by_path: BTreeMap<&NodeId, &NodeDescriptor> =
        nodes.iter().map(|node| (&node.path, node)).collect();
    for node in nodes.iter().filter(|node| node.producer.is_some()) {
        if work.acceptance.is_none() {
            return Err(RunError::Unsupported(node.path.as_str().to_string()));
        }
        let mut pending: Vec<&NodeId> = node.depends_on.iter().collect();
        let mut seen = BTreeSet::new();
        while let Some(dependency) = pending.pop() {
            if !seen.insert(dependency) {
                continue;
            }
            if enclosed.contains(dependency) {
                return Err(RunError::AgentAfterConstruct(
                    node.path.as_str().to_string(),
                ));
            }
            if let Some(upstream) = by_path.get(dependency) {
                pending.extend(upstream.depends_on.iter());
            }
        }
    }
    let mut segments = BTreeSet::from([ACCEPTANCE]);
    for step in work.tail.iter().flat_map(Tail::every) {
        let legal = !step.segment.contains('/') && NodeId::parse(step.segment).is_ok();
        if !legal || !segments.insert(step.segment) {
            return Err(RunError::Segment(step.segment.to_string()));
        }
        match (step.delivery, step.effect) {
            (DeliveryClass::Convergent, TailEffect::Applied(_))
            | (DeliveryClass::Claimed, TailEffect::Claimed(_) | TailEffect::Guarded { .. }) => {}
            _ => {
                return Err(RunError::Delivery {
                    segment: step.segment.to_string(),
                    delivery: step.delivery,
                })
            }
        }
        if !declared(work, nodes)
            .iter()
            .any(|entry| entry.effect == step.kind)
        {
            return Err(RunError::Undeclared {
                segment: step.segment.to_string(),
                effect: step.kind.clone(),
            });
        }
        if step.delivery == DeliveryClass::Claimed && crate::effect::describe(&step.kind).is_none()
        {
            return Err(RunError::Unregistered {
                segment: step.segment.to_string(),
                effect: step.kind.clone(),
            });
        }
    }
    Ok(())
}

fn declared(work: &Work<'_>, nodes: &[NodeDescriptor]) -> Vec<EffectAuthority> {
    work.descriptor
        .requirements
        .authority
        .iter()
        .chain(nodes.iter().flat_map(|node| &node.requirements.authority))
        .cloned()
        .collect()
}

fn admitted(
    work: &Work<'_>,
    record: &WorkRecord,
    generation: GenerationId,
) -> Result<(), RunError> {
    let steps = work.tail.iter().flat_map(Tail::every);
    let admission = work
        .tail
        .as_ref()
        .filter(|tail| {
            tail.every()
                .any(|step| step.delivery == DeliveryClass::Claimed)
        })
        .map(|tail| &tail.admission);
    let leased = record
        .leases
        .iter()
        .find(|lease| lease.generation == generation);
    let refused = || RunError::Admission {
        leases: record.leases.len(),
        reservations: record.reservations.len(),
        claims: record.claims.len(),
    };
    if let Some(open) = record
        .reservations
        .iter()
        .find(|entry| entry.settlement.is_none() && work.budget.is_none())
    {
        return Err(RunError::OpenEnvelope {
            id: open.id,
            epoch: open.epoch,
        });
    }
    if work.budget.is_none() && !record.reservations.is_empty() {
        return Err(refused());
    }
    let now_ms = match &work.budget {
        Some(budget) => Some(budget.clock.now_ms()),
        None => admission.map(|admission| admission.clock.now_ms()),
    };
    match (now_ms, leased) {
        (None, Some(_)) => return Err(refused()),
        (Some(now_ms), Some(lease)) if now_ms < lease.expires_at_ms => {
            return Err(RunError::Lease(LeaseError::Held {
                generation: generation.0,
                owner: lease.owner.clone(),
                epoch: lease.epoch,
                expires_at_ms: lease.expires_at_ms,
                now_ms,
            }))
        }
        _ => {}
    }
    for step in steps.filter(|step| step.delivery != DeliveryClass::Claimed) {
        if let Some(claim) = record.claims.iter().find(|claim| {
            claim.operation == step.kind.as_str()
                && matches!(claim.phase, ClaimPhase::Applying | ClaimPhase::Unknown)
        }) {
            return Err(RunError::Unsettled {
                segment: step.segment.to_string(),
                effect: step.kind.clone(),
                phase: claim.phase,
            });
        }
    }
    Ok(())
}

pub(crate) fn controller(
    descriptor: &CapabilityDescriptor,
) -> Result<ProducerDigest, IdentityError> {
    ProducerDigest::derive(&ProducerProfile {
        model: CONTROLLER.to_string(),
        reasoning: NOTHING.to_string(),
        prompt: descriptor.id.0.to_string(),
        tools: vec![],
        guides: vec![],
        context_policy: NOTHING.to_string(),
        feedback: NOTHING.to_string(),
    })
}

fn within_allowance(
    drafted: Result<Value, String>,
    context: Option<&AttemptContext>,
) -> Result<Value, String> {
    let value = drafted?;
    match context.filter(|context| context.measured().exhausted > 0) {
        None => Ok(value),
        Some(context) => Err(format!(
            "the developer returned a draft after the no-progress allowance of {} was \
             exhausted, so the draft is not evaluated",
            context.settings().allowance.max_repeated_queries
        )),
    }
}

fn accumulated(
    held: Option<ContextMeasure>,
    measured: Option<ContextMeasure>,
) -> Option<ContextMeasure> {
    match (held, measured) {
        (Some(held), Some(measured)) => Some(held.plus(measured)),
        (held, measured) => held.or(measured),
    }
}

fn counted(reason: String, measured: Option<ContextMeasure>) -> String {
    match measured {
        None => reason,
        Some(measured) => format!(
            "{reason}; the attempt context counted {} attempts, {} lookups, {} unchanged \
             lookups, {} withheld bytes and {} exhausted attempts",
            measured.attempts,
            measured.lookups,
            measured.unchanged,
            measured.withheld_bytes,
            measured.exhausted
        ),
    }
}

fn demand(lane: &[NodeDescriptor]) -> Result<Pools, FanOutError> {
    let mut demand = Pools::default();
    for node in lane {
        for claim in &node.requirements.resources {
            let units = match Pool::named(&claim.resource) {
                Some(Pool::Model) => &mut demand.model,
                Some(Pool::Command) => &mut demand.command,
                Some(Pool::Provider) => &mut demand.provider,
                None => {
                    return Err(FanOutError::UnpooledResource {
                        node: node.path.as_str().to_string(),
                        resource: claim.resource.clone(),
                    })
                }
            };
            *units = units.saturating_add(claim.units);
        }
    }
    Ok(demand)
}

fn read_facts(lane: &[NodeDescriptor], facts: &[FactBinding]) -> Vec<u8> {
    let read: BTreeSet<&str> = lane
        .iter()
        .flat_map(|node| node.requirements.facts.iter().map(String::as_str))
        .collect();
    facts
        .iter()
        .filter(|fact| read.contains(fact.source.as_str()))
        .flat_map(|fact| {
            let mut bytes = fact.source.as_bytes().to_vec();
            bytes.extend_from_slice(&fact.digest.0);
            bytes
        })
        .collect()
}

fn settled_lanes(
    nodes: &[NodeDescriptor],
    at: &NodeId,
    bound: u32,
    items: usize,
    passed: bool,
    slots: &[SlotResult<Value>],
) -> Result<BTreeMap<NodeId, Digest>, RunError> {
    let mut settled = BTreeMap::new();
    for index in 0..bound {
        let lane = format!("{}/{index}/", at.as_str());
        let digest = match slots.get(index as usize) {
            Some(SlotResult {
                outcome: SlotOutcome::Accepted(output),
                ..
            }) => {
                let bytes = serde_json::to_vec(output)
                    .map_err(|error| RunError::Unserializable("output", error.to_string()))?;
                artifact_digest(ArtifactKind::Json, &bytes)
            }
            Some(SlotResult {
                outcome: SlotOutcome::Rejected { reason },
                ..
            }) => Digest::of_fields(REJECTED_LANE, &[reason.as_bytes()]),
            Some(_) if passed => Digest::of_fields(UNNEEDED_LANE, &[]),
            Some(_) => continue,
            None if (index as usize) >= items => Digest::of_fields(UNUSED_LANE, &[]),
            None => continue,
        };
        for node in nodes
            .iter()
            .filter(|node| node.path.as_str().starts_with(&lane))
        {
            settled.insert(node.path.clone(), digest);
        }
    }
    Ok(settled)
}

fn keyed(
    nodes: &[NodeDescriptor],
    generation: GenerationId,
    boundary: &str,
    outputs: &[OutputBinding],
    fresh: &[(NodeId, Value)],
    slotted: &BTreeMap<NodeId, Digest>,
) -> Result<BTreeMap<NodeId, NodeKey>, RunError> {
    let mut keys: BTreeMap<NodeId, NodeKey> = BTreeMap::new();
    let mut pending: Vec<&NodeDescriptor> = nodes.iter().collect();
    while !pending.is_empty() {
        let (ready, waiting): (Vec<_>, Vec<_>) = pending.into_iter().partition(|node| {
            node.depends_on
                .iter()
                .all(|dependency| keys.contains_key(dependency))
        });
        if ready.is_empty() {
            return Err(RunError::Untraced(waiting[0].path.as_str().to_string()));
        }
        for node in ready {
            let mut upstream: Vec<Vec<u8>> = Vec::new();
            for dependency in &node.depends_on {
                let produced = match fresh.iter().find(|(path, _)| path == dependency) {
                    Some((_, value)) => {
                        let bytes = serde_json::to_vec(value).map_err(|error| {
                            RunError::Unserializable("output", error.to_string())
                        })?;
                        Some(artifact_digest(ArtifactKind::Json, &bytes))
                    }
                    None => slotted
                        .get(dependency)
                        .copied()
                        .or_else(|| json_under(outputs, &keys[dependency]).map(|json| json.digest)),
                };
                upstream.push(dependency.as_str().as_bytes().to_vec());
                upstream.push(match produced {
                    Some(digest) => digest.0.to_vec(),
                    None => ABSENT.as_bytes().to_vec(),
                });
            }
            let mut fields: Vec<&[u8]> = vec![boundary.as_bytes()];
            fields.extend(upstream.iter().map(Vec::as_slice));
            keys.insert(
                node.path.clone(),
                NodeKey {
                    generation,
                    node: node.path.clone(),
                    definition: node.definition,
                    input: Digest::of_fields(INPUT_DIGEST, &fields),
                },
            );
        }
        pending = waiting;
    }
    Ok(keys)
}

fn changes_the_record(
    nodes: &[NodeDescriptor],
    generation: GenerationId,
    boundary: &str,
    outputs: &[OutputBinding],
    fresh: &[(NodeId, Value)],
    slotted: &BTreeMap<NodeId, Digest>,
    facts: &[FactBinding],
) -> bool {
    let Some((node, value)) = fresh.last() else {
        return false;
    };
    let Ok(keys) = keyed(nodes, generation, boundary, outputs, fresh, slotted) else {
        return true;
    };
    let Ok(bytes) = serde_json::to_vec(value) else {
        return true;
    };
    let Some(descriptor) = nodes.iter().find(|descriptor| descriptor.path == *node) else {
        return true;
    };
    let Some(held) = outputs.iter().find(|output| output.key == keys[node]) else {
        return true;
    };
    if held.facts.iter().ne(facts
        .iter()
        .filter(|fact| descriptor.requirements.facts.contains(&fact.source)))
    {
        return true;
    }
    json_under(outputs, &keys[node]).map(|json| json.digest)
        != Some(artifact_digest(ArtifactKind::Json, &bytes))
}

fn json_under<'a>(outputs: &'a [OutputBinding], key: &NodeKey) -> Option<&'a ArtifactRef> {
    outputs
        .iter()
        .find(|output| output.key == *key)?
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == ArtifactKind::Json)
}

fn blocked(assessment: &Assessment) -> RunError {
    let unreadable: BTreeSet<&String> = assessment
        .nodes()
        .values()
        .flat_map(|reuse| match reuse {
            Reuse::Unavailable { sources } => sources.iter().collect(),
            Reuse::Valid | Reuse::Invalid { .. } => Vec::new(),
        })
        .collect();
    let lost: Vec<String> = assessment
        .blocking()
        .iter()
        .filter(|reason| !unreadable.contains(reason))
        .cloned()
        .collect();
    match lost.is_empty() {
        true => RunError::Blocked {
            cause: Blocking::Unreadable,
            reasons: assessment.blocking().to_vec(),
        },
        false => RunError::Blocked {
            cause: Blocking::Lost,
            reasons: lost,
        },
    }
}

fn unobserved(work: &Work<'_>, nodes: &[NodeDescriptor]) -> Result<(), RunError> {
    let observed: BTreeSet<&str> = work.facts.iter().map(|fact| fact.source.as_str()).collect();
    let missing: BTreeSet<String> = nodes
        .iter()
        .flat_map(|node| {
            node.requirements
                .facts
                .iter()
                .filter(|fact| !observed.contains(fact.as_str()))
                .map(move |fact| format!("fact `{fact}` required by node `{}`", node.path.as_str()))
        })
        .collect();
    match missing.is_empty() {
        true => Ok(()),
        false => Err(RunError::Blocked {
            cause: Blocking::Facts,
            reasons: missing.into_iter().collect(),
        }),
    }
}

fn hydrated(
    session: &Session<'_, '_>,
    keys: &BTreeMap<NodeId, NodeKey>,
    assessed: &BTreeMap<NodeId, Reuse>,
    settled: &BTreeSet<NodeId>,
) -> Result<BTreeMap<NodeId, Value>, RunError> {
    let mut retained = BTreeMap::new();
    for (node, reuse) in assessed {
        if *reuse != Reuse::Valid || settled.contains(node) {
            continue;
        }
        let unreadable = |reason: String| RunError::Hydrate {
            node: node.as_str().to_string(),
            reason,
        };
        let json = json_under(session.outputs(), &keys[node]).ok_or_else(|| {
            unreadable("the record holds no json output under its key".to_string())
        })?;
        match session.reader.resolve(json) {
            Ok(ResolvedArtifact::Json(value)) => {
                retained.insert(node.clone(), value);
            }
            Ok(_) => return Err(unreadable("its json artifact is not json".to_string())),
            Err(error) => return Err(unreadable(error.state().to_string())),
        }
    }
    Ok(retained)
}

fn bound(
    session: &Session<'_, '_>,
    capability: &CapabilityDescriptor,
    node: &NodeDescriptor,
    key: &NodeKey,
    value: &Value,
) -> Result<OutputBinding, RunError> {
    let (json, candidate) = written(&session.writer, session.generation, &node.path, value)?;
    drafted(session, capability, node, key, json, candidate)
}

fn drafted(
    session: &Session<'_, '_>,
    capability: &CapabilityDescriptor,
    node: &NodeDescriptor,
    key: &NodeKey,
    json: ArtifactRef,
    candidate: ArtifactRef,
) -> Result<OutputBinding, RunError> {
    let facts: Vec<FactBinding> = session
        .facts
        .iter()
        .filter(|fact| node.requirements.facts.contains(&fact.source))
        .cloned()
        .collect();
    let evidence = session.evidence(&serde_json::json!({
        "capability": capability.id.0,
        "node": node.path,
        "acceptance": node.requirements.acceptance,
        "output": json.digest,
        "facts": facts,
    }))?;
    Ok(OutputBinding {
        key: key.clone(),
        producer: node.producer.unwrap_or(session.producer),
        facts,
        artifacts: vec![candidate, json, evidence],
        evidence: vec![],
    })
}

fn stage(terminal: &NodeId, segment: &str) -> Result<NodeId, IdentityError> {
    NodeId::parse(&format!("{}/{segment}", terminal.as_str()))
}

fn evaluation_key(generation: GenerationId, node: &NodeId, binding: &EvaluationBinding) -> NodeKey {
    let EvaluationBinding {
        candidate,
        requirements,
        rules,
        validator,
        environment,
    } = binding;
    NodeKey {
        generation,
        node: node.clone(),
        definition: *validator,
        input: Digest::of_fields(
            EVALUATION_INPUT,
            &[
                candidate.kind.as_str().as_bytes(),
                candidate.object.as_str().as_bytes(),
                &candidate.digest.0,
                &requirements.0,
                &rules.0,
                &environment.0,
            ],
        ),
    }
}

async fn evaluated(
    session: &mut Session<'_, '_>,
    repository: &Path,
    reached: &Reached,
    work: &Work<'_>,
    nodes: &[NodeDescriptor],
    acceptance: &Acceptance<'_>,
) -> Result<(Stage, Digest), RunError> {
    let candidate = &reached.candidate;
    let node = stage(&reached.terminal, ACCEPTANCE)?;
    let expected = expected_evaluation(session, repository, reached, &work.request, acceptance)?;
    if let Some(binding) = session.intact(&expected) {
        let id = binding.id();
        match retained_evaluation(&session.reader, binding) {
            Some(evaluated) if evaluated.verdict == Verdict::Accepted => {
                return Ok((
                    Stage {
                        node,
                        reused: true,
                        claim: None,
                        held: None,
                    },
                    id,
                ))
            }
            Some(evaluated) => {
                let findings = findings_of(
                    &evaluated.verdict,
                    evaluated
                        .judged
                        .as_ref()
                        .map(|judgment| judgment.rationale.as_str()),
                );
                let told = told(session, work, nodes, reached, Some(&id), &findings).await?;
                let verdict = serde_json::to_value(&evaluated.verdict)
                    .map_err(|error| RunError::Unserializable("verdict", error.to_string()))?;
                return Err(RunError::Rejected(
                    verdict.to_string(),
                    told.effects,
                    reached.output.clone(),
                ));
            }
            None => {}
        }
    }
    if let Some(reason) = session.spent.clone() {
        return Err(RunError::Exhausted { reason });
    }
    if let (Some(budget), SemanticReview::Required { .. }) =
        (work.budget.as_ref(), &acceptance.validator.review)
    {
        session.settle_envelope().await?;
        session
            .open_envelope(
                budget,
                VERIFY_ENVELOPE,
                Purpose::Verification,
                &budget.review,
            )
            .await?;
    }
    let account = session.account.clone();
    let subject = acceptance.subject.and_then(|subject| subject(work.input));
    let evaluated = session
        .working(accept(
            &Request {
                repository,
                candidate,
                requirements: &work.request,
                subject: subject.as_deref(),
                oracle: acceptance.oracle,
                validator: acceptance.validator,
                account: account.as_ref(),
            },
            acceptance.worker,
            acceptance.reviewer,
        ))
        .await??;
    let bytes = evaluated.evidence()?;
    let evidence = session.writer.blob(ArtifactKind::Evidence, &bytes)?;
    let binding = OutputBinding {
        key: evaluation_key(session.generation, &node, &evaluated.binding),
        producer: session.producer,
        facts: vec![],
        artifacts: vec![candidate.clone(), evidence],
        evidence: vec![],
    };
    let id = binding.id();
    session.publish(&[binding], true).await?;
    if evaluated.verdict != Verdict::Accepted {
        let findings = findings_of(
            &evaluated.verdict,
            evaluated
                .judgment
                .as_ref()
                .map(|judgment| judgment.rationale.as_str()),
        );
        let told = told(session, work, nodes, reached, Some(&id), &findings).await?;
        let verdict = serde_json::to_value(&evaluated.verdict)
            .map_err(|error| RunError::Unserializable("verdict", error.to_string()))?;
        return Err(RunError::Rejected(
            verdict.to_string(),
            told.effects,
            reached.output.clone(),
        ));
    }
    Ok((
        Stage {
            node,
            reused: false,
            claim: None,
            held: None,
        },
        id,
    ))
}

#[derive(serde::Deserialize)]
struct RetainedEvaluation {
    verdict: Verdict,
    judged: Option<RetainedJudgment>,
}

#[derive(serde::Deserialize)]
struct RetainedJudgment {
    rationale: String,
}

fn retained_evaluation(
    reader: &ObjectReader,
    binding: &OutputBinding,
) -> Option<RetainedEvaluation> {
    binding
        .artifacts
        .iter()
        .filter(|artifact| artifact.kind == ArtifactKind::Evidence)
        .find_map(|artifact| match reader.resolve(artifact) {
            Ok(ResolvedArtifact::Evidence(bytes)) => serde_json::from_slice(&bytes).ok(),
            _ => None,
        })
}

enum Built {
    Applied(Box<dyn DynEffect>),
    Claimed(Box<dyn ClaimedDestination>),
}

struct Destined<'d>(&'d dyn ClaimedDestination);

impl ClaimedAdapter for Destined<'_> {
    fn barrier(&self) -> Barrier {
        self.0.barrier()
    }

    async fn dispatch(&self, grant: &Grant<ByClaim>) -> Delivery {
        self.0.dispatch(grant).await
    }

    async fn inspect(&self, grant: &Grant<ByClaim>) -> Inspection {
        self.0.inspect(&grant.view()).await
    }
}

fn retains(bound: &[FactBinding], current: &[FactBinding]) -> bool {
    bound.len() == current.len()
        && current
            .iter()
            .all(|fact| bound.iter().any(|held| held.retains(fact).unwrap_or(false)))
}

pub struct CandidateTree {
    repository: std::path::PathBuf,
    work: std::path::PathBuf,
    candidate: String,
    built: std::sync::OnceLock<Result<tempfile::TempDir, String>>,
}

impl CandidateTree {
    pub fn new(repository: &Path, work: &Path, candidate: &ArtifactRef) -> CandidateTree {
        CandidateTree {
            repository: repository.to_path_buf(),
            work: work.to_path_buf(),
            candidate: candidate.object.as_str().to_string(),
            built: std::sync::OnceLock::new(),
        }
    }

    pub fn path(&self) -> Result<&Path, String> {
        self.built
            .get_or_init(|| self.build())
            .as_ref()
            .map(tempfile::TempDir::path)
            .map_err(Clone::clone)
    }

    fn build(&self) -> Result<tempfile::TempDir, String> {
        let origin = checkout_git(&self.work, &["remote", "get-url", "origin"]).map_err(|_| {
            "the tail work directory names no origin remote, so no work tree at the candidate \
             can publish"
                .to_string()
        })?;
        let objects = checkout_git(
            &self.repository,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .map(|common| Path::new(&common).join("objects"))?;
        let dir = tempfile::Builder::new()
            .prefix("fiddle-publish-")
            .tempdir()
            .map_err(|error| format!("no work tree: {}", error.kind()))?;
        let root = dir.path();
        checkout_git(root, &["init", "-q"])?;
        std::fs::write(
            root.join(".git")
                .join("objects")
                .join("info")
                .join("alternates"),
            format!("{}\n", objects.display()),
        )
        .map_err(|error| format!("no object link: {}", error.kind()))?;
        checkout_git(root, &["remote", "add", "origin", &origin])?;
        checkout_git(root, &["checkout", "-q", "--detach", &self.candidate])?;
        Ok(dir)
    }
}

fn checkout_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .args(args)
        .output()
        .map_err(|error| format!("git {} could not run: {}", args[0], error.kind()))?;
    match output.status.success() {
        true => Ok(String::from_utf8_lossy(&output.stdout).trim().to_string()),
        false => Err(format!(
            "git {} failed with {}",
            args[0],
            output
                .status
                .code()
                .map_or("no status".to_string(), |code| code.to_string())
        )),
    }
}

struct Delivering<'d> {
    tail: &'d Tail<'d>,
    step: &'d TailStep<'d>,
    reached: &'d Reached,
    evaluation: Option<&'d Digest>,
    declared: &'d [EffectAuthority],
    checkout: Option<&'d CandidateTree>,
    receipts: &'d [Receipt],
    findings: &'d [String],
}

async fn delivered(
    session: &mut Session<'_, '_>,
    delivery: &Delivering<'_>,
) -> Result<(Stage, Option<Suspension>, Value), RunError> {
    let Delivering {
        tail,
        step,
        reached,
        evaluation,
        declared,
        checkout,
        receipts,
        findings,
    } = *delivery;
    let Reached {
        terminal,
        output,
        candidate,
        ..
    } = reached;
    let segment = step.segment.to_string();
    let node = stage(terminal, step.segment)?;
    let unbuilt = |source| RunError::Effect {
        segment: segment.clone(),
        source,
    };
    let delivering = Delivered {
        output,
        candidate,
        context: tail.context,
        project: session.scope.project,
        invocation_ref: session.scope.invocation_ref,
        checkout,
        receipts,
        findings,
    };
    let spelled = output.to_string();
    let mut fields: Vec<&[u8]> = vec![
        candidate.object.as_str().as_bytes(),
        &candidate.digest.0,
        spelled.as_bytes(),
    ];
    fields.extend(evaluation.map(|digest| &digest.0[..]));
    let key = NodeKey {
        generation: session.generation,
        node: node.clone(),
        definition: DefinitionDigest(Digest::of_fields(
            TAIL_DEFINITION,
            &[
                step.segment.as_bytes(),
                step.kind.as_str().as_bytes(),
                step.delivery.as_str().as_bytes(),
            ],
        )),
        input: Digest::of_fields(TAIL_INPUT, &fields),
    };
    if let Some(held) = session.intact(&key) {
        let receipt = held
            .artifacts
            .iter()
            .filter(|artifact| artifact.kind == ArtifactKind::Evidence)
            .find_map(|artifact| match session.reader.resolve(artifact) {
                Ok(ResolvedArtifact::Evidence(bytes)) => serde_json::from_slice(&bytes).ok(),
                _ => None,
            })
            .unwrap_or(Value::Null);
        return Ok((
            Stage {
                node,
                reused: true,
                claim: None,
                held: receipt["receipt"].as_str().map(str::to_string),
            },
            None,
            receipt,
        ));
    }
    let built = match step.effect {
        TailEffect::Applied(build) => {
            let effect = build(&delivering).map_err(unbuilt)?;
            let kind = effect.kind();
            if kind != step.kind {
                return Err(RunError::Diverged {
                    segment,
                    declared: step.kind.clone(),
                    built: kind,
                });
            }
            Built::Applied(effect)
        }
        TailEffect::Claimed(build) | TailEffect::Guarded { build, .. } => {
            Built::Claimed(build(&delivering).map_err(unbuilt)?)
        }
    };
    let (receipt, claim) = match built {
        Built::Applied(effect) => {
            let scope = session.scope;
            let executor = Executor::new(
                scope.capability,
                scope.project.to_string(),
                scope.invocation_ref.to_string(),
                scope.deployment,
                tail.context,
                tail.trace,
                ReadRetry::none(),
            );
            let params = StepParams::for_capability(scope.capability);
            let receipt: ErasedReceipt = session
                .working(effect.run(&executor, &params))
                .await?
                .map_err(|source| RunError::Effect {
                    segment: segment.clone(),
                    source,
                })?;
            let receipt = serde_json::to_value(&receipt)
                .map_err(|error| RunError::Unserializable("receipt", error.to_string()))?;
            (receipt, None)
        }
        Built::Claimed(destination) => {
            match claimed(
                session,
                tail,
                step,
                destination.as_ref(),
                declared,
                reached,
                evaluation,
            )
            .await?
            {
                Concluded::Delivered(claim) => (
                    serde_json::json!({
                        "phase": claim.phase,
                        "receipt": claim.receipt,
                    }),
                    Some(claim),
                ),
                Concluded::Adopted(claim, adopted) => (
                    serde_json::json!({
                        "phase": claim.phase,
                        "receipt": claim.receipt,
                        "adopted": adopted,
                    }),
                    Some(claim),
                ),
                Concluded::Suspended(claim, (reason, detail, inspection)) => {
                    return Ok((
                        Stage {
                            node: node.clone(),
                            reused: false,
                            claim: Some(claim),
                            held: None,
                        },
                        Some(Suspension {
                            node,
                            reason,
                            detail,
                            inspection,
                            refusal: None,
                        }),
                        Value::Null,
                    ))
                }
                Concluded::Awaiting(detail) => {
                    return Ok((
                        Stage {
                            node: node.clone(),
                            reused: false,
                            claim: None,
                            held: None,
                        },
                        Some(Suspension {
                            node,
                            reason: AWAITING_DECISION,
                            detail,
                            inspection: vec![],
                            refusal: None,
                        }),
                        Value::Null,
                    ))
                }
                Concluded::Refused(refusal, inspection) => {
                    return Ok((
                        Stage {
                            node: node.clone(),
                            reused: false,
                            claim: None,
                            held: None,
                        },
                        Some(Suspension {
                            node,
                            reason: UNRESOLVED_EFFECT,
                            detail: refusal.to_string(),
                            inspection,
                            refusal: Some(*refusal),
                        }),
                        Value::Null,
                    ))
                }
            }
        }
    };
    let evidence = session.evidence(&receipt)?;
    let binding = OutputBinding {
        key,
        producer: session.producer,
        facts: vec![],
        artifacts: vec![candidate.clone(), evidence],
        evidence: vec![],
    };
    session.keep(&[binding]).await?;
    Ok((
        Stage {
            node,
            reused: false,
            claim,
            held: None,
        },
        None,
        receipt,
    ))
}

type Suspended = (&'static str, String, Vec<String>);

enum Concluded {
    Awaiting(String),
    Delivered(ClaimStage),
    Adopted(ClaimStage, Box<Adopted>),
    Suspended(ClaimStage, Suspended),
    Refused(Box<Refusal>, Vec<String>),
}

enum Inherited {
    Adopted(Adopted),
    Refused(Refusal),
    Write(Option<Approval>),
}

async fn inherited(
    session: &mut Session<'_, '_>,
    segment: &str,
    kind: &EffectName,
    legacy: &Legacy<'_>,
    resource: &str,
    payload: &str,
) -> Result<Inherited, RunError> {
    let scope = session.scope;
    let effect = effect_id(scope.project, scope.invocation_ref, kind.as_str(), resource);
    let proposed = Proposed {
        effect_id: &effect,
        resource,
        payload,
    };
    let refused = |source| RunError::Claim {
        segment: segment.to_string(),
        source: Box::new(source),
    };
    let held = session
        .working(legacy.facts.held(&legacy.identity))
        .await?
        .map_err(|fault| {
            refused(DeliveryError::Destination {
                effect: kind.clone(),
                fault,
            })
        })?;
    match assess(legacy, &proposed, &held) {
        Adoption::Adopted(adopted) => Ok(Inherited::Adopted(adopted)),
        Adoption::Refused(refusal) => Ok(Inherited::Refused(refusal)),
        Adoption::Absent => carried(legacy, &proposed)
            .map(Inherited::Write)
            .map_err(|changed| {
                refused(DeliveryError::AwaitingDecision {
                    effect: kind.clone(),
                    reason: format!(
                        "the legacy approval answers a proposal that has since changed {}; a \
                         changed observed proposal needs a fresh exact approval",
                        legacy::changed(&changed)
                    ),
                    changed,
                })
            }),
    }
}

fn gated(
    scope: &RecordScope<'_>,
    described: HumanDecisionRequirement,
    declared: &[EffectAuthority],
    kind: &EffectName,
) -> bool {
    let minimum = declared
        .iter()
        .find(|entry| &entry.effect == kind)
        .map_or(described, |entry| match (described, entry.minimum) {
            (HumanDecisionRequirement::Automatic, HumanDecisionRequirement::Automatic) => {
                HumanDecisionRequirement::Automatic
            }
            _ => HumanDecisionRequirement::Human,
        });
    matches!(
        combine(minimum, scope.deployment.rule_for(kind)),
        PolicyDecision::RequireHumanDecision { .. }
    )
}

fn unclaimed(session: &Session<'_, '_>, kind: &EffectName, resource: &str) -> bool {
    session.head.as_ref().is_none_or(|head| {
        !head
            .record()
            .claims
            .iter()
            .any(|claim| claim.operation == kind.as_str() && claim.resource == resource)
    })
}

async fn claimed(
    session: &mut Session<'_, '_>,
    tail: &Tail<'_>,
    step: &TailStep<'_>,
    destination: &dyn ClaimedDestination,
    declared: &[EffectAuthority],
    reached: &Reached,
    evaluation: Option<&Digest>,
) -> Result<Concluded, RunError> {
    let segment = step.segment.to_string();
    let admission = &tail.admission;
    let lease = session.admit(admission).await?;
    let held = session.outputs().contains(&reached.binding)
        && evaluation.is_none_or(|id| session.outputs().iter().any(|output| output.id() == *id));
    if !held {
        return Err(RunError::Displaced {
            segment,
            node: reached.terminal.as_str().to_string(),
        });
    }
    let Some(descriptor) = crate::effect::describe(&step.kind) else {
        return Err(RunError::Unregistered {
            segment,
            effect: step.kind.clone(),
        });
    };
    let effects = DeliveryEffects::link(&[DeliveryDescriptor {
        name: descriptor.name,
        minimum: descriptor.minimum,
        delivery: DeliveryClass::Claimed,
    }])?;
    let requirements = ContractRequirements {
        facts: vec![],
        authority: declared.to_vec(),
        resources: vec![],
        acceptance: String::new(),
    };
    let executor = DeliveryExecutor::new(
        &effects,
        &requirements,
        session.authority,
        session.scope,
        admission.clock.as_ref(),
    );
    let resource = destination.resource();
    let payload = destination.payload();
    let decision = match destination.legacy() {
        Some(legacy) if unclaimed(session, &step.kind, &resource) => {
            match inherited(session, &segment, &step.kind, &legacy, &resource, &payload).await? {
                Inherited::Adopted(adopted) => {
                    return Ok(Concluded::Adopted(
                        ClaimStage {
                            phase: ClaimPhase::Committed,
                            receipt: Some(adopted.reference.as_str().to_string()),
                            dispatched: false,
                        },
                        Box::new(adopted),
                    ))
                }
                Inherited::Refused(refusal @ Refusal::Foreign { .. }) => {
                    return Err(RunError::Legacy {
                        segment,
                        refusal: Box::new(refusal),
                    })
                }
                Inherited::Refused(refusal) => {
                    let revision = session
                        .head
                        .as_ref()
                        .map_or_else(|| ABSENT.to_string(), |head| head.revision().to_string());
                    let inspection =
                        std::iter::once(format!("{}@{revision}", session.authority.record_ref()))
                            .chain(refusal.inspection())
                            .collect();
                    return Ok(Concluded::Refused(Box::new(refusal), inspection));
                }
                Inherited::Write(decision) => decision,
            }
        }
        _ => None,
    };
    let decision = match (decision, tail.gate) {
        (Some(decision), _) => Some(decision),
        (None, Some(keeper)) if gated(session.scope, descriptor.minimum, declared, &step.kind) => {
            let recorder = Recorder {
                authority: session.authority,
                scope: session.scope,
                clock: admission.clock.as_ref(),
                lease: &lease,
                writer: &session.writer,
                reader: &session.reader,
            };
            let passed = gate::pass(
                keeper,
                &recorder,
                &Gated {
                    candidate: &reached.candidate,
                    kind: &step.kind,
                    resource: &resource,
                    payload: &payload,
                    facts: &[],
                },
            )
            .await
            .map_err(|source| RunError::Gate {
                segment: segment.clone(),
                source: Box::new(source),
            })?;
            match passed {
                Passed::Approved(approval) => Some(approval),
                Passed::Awaiting(detail) => return Ok(Concluded::Awaiting(detail)),
                Passed::Rejected(reason) => {
                    return Err(RunError::Declined {
                        segment,
                        reason: reason.as_str().to_string(),
                    })
                }
            }
        }
        (None, _) => None,
    };
    let proposal = DeliveryProposal {
        effect: step.kind.clone(),
        resource,
        payload,
        epoch: lease.epoch(),
        precondition: None,
    };
    let mut claiming = Claiming::new(
        session.authority,
        session.scope,
        admission.clock.clone(),
        admission.term_ms,
        session.account.clone(),
        lease.clone(),
    );
    let delivered = executor
        .claim_renewing(
            DeliveryRequest {
                lease: &lease,
                step: &StepAuthority {
                    effects: vec![step.kind.clone()],
                },
                proposal: &proposal,
                decision,
            },
            &Destined(destination),
            &mut claiming,
        )
        .await;
    session.lease = Some(claiming.lease);
    for lapse in claiming.lapses {
        session.lapsed(lapse);
    }
    let delivered = delivered.map_err(|source| RunError::Claim {
        segment: segment.clone(),
        source: Box::new(source),
    })?;
    let Claimed { outcome, head } = match delivered {
        Proceeded::Ran(claimed) => claimed,
        Proceeded::Conflict { current } => {
            return Err(RunError::Moved {
                held: session.held.clone(),
                current,
            })
        }
    };
    session.head = Some(head);
    let committed = |receipt, dispatched| ClaimStage {
        phase: ClaimPhase::Committed,
        receipt,
        dispatched,
    };
    match outcome {
        ClaimOutcome::Dispatched { receipt } => {
            Ok(Concluded::Delivered(committed(Some(receipt), true)))
        }
        ClaimOutcome::Observed { receipt } => Ok(Concluded::Delivered(committed(receipt, false))),
        ClaimOutcome::NotSent { proof } => Err(RunError::NotSent { segment, proof }),
        ClaimOutcome::Refused { proof } => Err(RunError::Refused { segment, proof }),
        ClaimOutcome::Suspended {
            reason,
            detail,
            inspection,
        } => Ok(Concluded::Suspended(
            ClaimStage {
                phase: ClaimPhase::Unknown,
                receipt: None,
                dispatched: false,
            },
            (reason, detail, inspection),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::plan::{fan_out, step, PureStep, StepFailure};
    use crate::factory::scheduler::NodeState;

    struct Echo;

    impl PureStep for Echo {
        type Input = String;
        type Output = String;

        fn requirements(&self) -> ContractRequirements {
            ContractRequirements {
                facts: vec![],
                authority: vec![],
                resources: vec![],
                acceptance: "the variant is echoed".to_string(),
            }
        }

        fn run(&self, input: String) -> Result<String, StepFailure> {
            Ok(input)
        }
    }

    struct Count;

    impl PureStep for Count {
        type Input = Vec<String>;
        type Output = u32;

        fn requirements(&self) -> ContractRequirements {
            ContractRequirements {
                facts: vec![],
                authority: vec![],
                resources: vec![],
                acceptance: "the echoes are counted".to_string(),
            }
        }

        fn run(&self, input: Vec<String>) -> Result<u32, StepFailure> {
            Ok(input.len() as u32)
        }
    }

    struct Claiming(Vec<(&'static str, u32)>);

    impl PureStep for Claiming {
        type Input = String;
        type Output = String;

        fn requirements(&self) -> ContractRequirements {
            ContractRequirements {
                facts: vec![],
                authority: vec![],
                resources: self
                    .0
                    .iter()
                    .map(
                        |(resource, units)| crate::factory::registry::ResourceClaim {
                            resource: resource.to_string(),
                            units: *units,
                        },
                    )
                    .collect(),
                acceptance: "the variant is echoed".to_string(),
            }
        }

        fn run(&self, input: String) -> Result<String, StepFailure> {
            Ok(input)
        }
    }

    struct Unsensed;

    #[async_trait::async_trait]
    impl DraftSensors for Unsensed {
        fn offered(&self) -> Vec<&str> {
            vec![]
        }

        async fn sense(&self, _name: &str, _draft: &Value) -> Result<Reading, SensorRefused> {
            Err(SensorRefused::NotOffered)
        }
    }

    struct Swallowing;

    #[async_trait::async_trait]
    impl Drafter for Swallowing {
        async fn draft(&self, draft: &Draft<'_>) -> Result<Value, String> {
            let context = draft.context.ok_or("no context")?;
            for _ in 0..8 {
                let looked_up = context.answered(
                    crate::factory::tool_cache::CacheKey {
                        tool: "read_file",
                        args: "src/lib.rs".to_string(),
                        grant: crate::factory::tool_cache::VisibilityGrant::of("workspace", b"one"),
                    },
                    crate::factory::tool_cache::Observed {
                        revision: crate::factory::context::source_digest("revision-one"),
                        epoch: context.cache().epoch(),
                    },
                    "pub fn last_index() {}".to_string(),
                    false,
                );
                if looked_up.is_err() {
                    break;
                }
            }
            Ok(serde_json::json!({"terminal": "finished", "payload": {"answer": "42"}}))
        }
    }

    #[test]
    fn a_developer_that_swallows_the_no_progress_refusal_does_not_finish_its_attempt() {
        let context = AttemptContext::open(ContextSettings {
            bound: crate::factory::context::ContextBound {
                max_prompt_tokens: 4096,
                max_result_bytes: 4096,
            },
            estimator: crate::factory::context::TokenEstimator::ConservativeBytes,
            allowance: crate::factory::tool_cache::NoProgressAllowance {
                max_repeated_queries: std::num::NonZeroU32::new(2).unwrap(),
            },
            reuse: crate::factory::tool_cache::Reuse::Reference,
        });
        let input = serde_json::json!({"text": "answer"});
        let drafted = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(Swallowing.draft(&Draft {
                input: &input,
                attempt: 0,
                failure: None,
                account: None,
                sensors: &Unsensed,
                context: Some(&context),
            }));
        assert!(drafted.is_ok(), "the developer swallowed the refusal");
        assert_eq!(context.measured().exhausted, 1);
        let stopped = within_allowance(drafted, Some(&context))
            .expect_err("a draft finished after the allowance was exhausted");
        assert_eq!(
            stopped,
            "the developer returned a draft after the no-progress allowance of 2 was \
             exhausted, so the draft is not evaluated"
        );
        let fresh = AttemptContext::open(context.settings());
        assert_eq!(
            within_allowance(Ok(Value::from(1)), Some(&fresh)),
            Ok(Value::from(1))
        );
        assert_eq!(
            within_allowance(Ok(Value::from(1)), None),
            Ok(Value::from(1))
        );
        assert_eq!(
            within_allowance(Err("refused".to_string()), Some(&context)),
            Err("refused".to_string())
        );
    }

    #[test]
    fn context_counts_accumulate_across_developed_nodes_and_are_named_when_development_stops() {
        let one = ContextMeasure {
            attempts: 1,
            packs: 1,
            estimated_prompt_tokens: 100,
            omitted_bytes: 0,
            lookups: 2,
            unchanged: 1,
            withheld_bytes: 50,
            exhausted: 0,
        };
        let two = ContextMeasure {
            lookups: 4,
            unchanged: 3,
            withheld_bytes: 150,
            exhausted: 1,
            ..one
        };
        assert_eq!(accumulated(None, None), None);
        assert_eq!(accumulated(Some(one), None), Some(one));
        assert_eq!(accumulated(None, Some(two)), Some(two));
        assert_eq!(
            accumulated(Some(one), Some(two)),
            Some(ContextMeasure {
                attempts: 2,
                packs: 2,
                estimated_prompt_tokens: 200,
                omitted_bytes: 0,
                lookups: 6,
                unchanged: 4,
                withheld_bytes: 200,
                exhausted: 1,
            })
        );
        assert_eq!(counted("stopped".to_string(), None), "stopped");
        assert_eq!(
            counted("stopped".to_string(), Some(two)),
            "stopped; the attempt context counted 1 attempts, 4 lookups, 3 unchanged lookups, \
             150 withheld bytes and 1 exhausted attempts"
        );
    }

    #[test]
    fn a_lane_demands_the_pools_it_names_and_refuses_a_resource_that_names_none() {
        let lane = |claims: Vec<(&'static str, u32)>| {
            step("echo", Claiming(claims)).unwrap().nodes().to_vec()
        };
        assert_eq!(
            demand(&lane(vec![
                ("provider_requests", 1),
                ("model_requests", 2),
                ("commands", 3),
                ("provider_requests", 1),
            ]))
            .unwrap(),
            Pools {
                model: 2,
                command: 3,
                provider: 2,
            }
        );
        assert_eq!(demand(&lane(vec![])).unwrap(), Pools::default());
        match demand(&lane(vec![("provider_requests", 1), ("fixture.slot", 1)])) {
            Err(FanOutError::UnpooledResource { node, resource }) => {
                assert_eq!((node.as_str(), resource.as_str()), ("echo", "fixture.slot"));
            }
            other => panic!("a resource that names no pool was not refused: {other:?}"),
        }
    }

    #[test]
    fn a_passed_join_settles_its_open_lanes_and_an_unpassed_join_does_not() {
        let flow = fan_out("variants", 3, step("echo", Echo).unwrap())
            .unwrap()
            .join("join", Count)
            .unwrap();
        let plan = Plan::new(vec!["a".to_string()], flow);
        let at = NodeId::parse("variants").unwrap();
        let slot = |index: u32| NodeId::parse(&format!("variants/{index}")).unwrap();
        let slots = vec![
            SlotResult {
                slot: slot(0),
                outcome: SlotOutcome::Accepted(Value::from("a")),
            },
            SlotResult {
                slot: slot(1),
                outcome: SlotOutcome::Cancelled {
                    reason: "cancelled".to_string(),
                },
            },
            SlotResult {
                slot: slot(2),
                outcome: SlotOutcome::Unstarted(NodeState::Waiting),
            },
        ];
        let settled = |passed| {
            settled_lanes(plan.nodes(), &at, 3, 3, passed, &slots)
                .unwrap()
                .into_keys()
                .map(|node| node.as_str().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            settled(true),
            ["variants/0/echo", "variants/1/echo", "variants/2/echo"]
        );
        assert_eq!(settled(false), ["variants/0/echo"]);
    }
}
