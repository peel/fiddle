use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use fiddle_core::{
    DefinitionDigest, Digest, EffectName, GenerationId, HumanDecisionRequirement, IdentityError,
    NodeId, NodeKey, ProducerDigest, Spent,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::artifact::{ArtifactKind, ObjectReader, ObjectWriter, ResolvedArtifact};
use super::git_record::StoreError;
use super::lease::{renew, AdmissionLease, Admitted, Clock, LeaseError};
use super::plan::{FanOut, Payload, Plan, PlanError};
use super::record::{CompareResult, OutputBinding, RecordHead, SlotEntry, SlotRecord, WorkRecord};
use super::record_authority::{Proceeded, RecordAuthority, RecordScope, RecordUpdateError};
use super::registry::{CapabilityDescriptor, EffectAuthority};
use super::renewal::{due, heartbeat, renewed_into};
use super::runner::{controller, written};
use super::scheduler::{
    Claim, Funding, Gate, Node, NodeState, Outcome, Pools, ResourceGrant, Scheduler,
    SchedulerError, Share, Started,
};
use super::sources::FactContents;
use crate::agent::account::{Refused, RequestAccount};

const LANE_DEFINITION: &str = "fan_out.lane";
const SLOT_INPUT: &str = "fan_out.input";
const WRITE_ATTEMPTS: usize = 3;
const CANCELLED: &str = "the slot was cancelled before its outcome was accepted";
const PANICKED: &str = "the child stopped with a panic before it produced an outcome";
const THE_LEASE: &str = "the admission lease";

#[derive(Debug, thiserror::Error)]
pub enum FanOutError {
    #[error("a join policy requires at least one success")]
    NoSuccessRequired,

    #[error("the fan-out at `{segment}` declares a bound of {bound} children, and a child past it was added")]
    BoundExceeded { segment: String, bound: u32 },

    #[error(
        "node `{node}` performs `{effect}` without a human decision only if `{}` allows it, and \
         its parent grants {}",
        authority_name(*wanted),
        granted.map_or("no authority for that effect", granted_name)
    )]
    AuthorityBeyondParent {
        node: String,
        effect: EffectName,
        wanted: HumanDecisionRequirement,
        granted: Option<HumanDecisionRequirement>,
    },

    #[error(
        "node `{0}` is produced by an agent, and a fan-out child runs no agent step, because its \
         lane runs outside the attempt account"
    )]
    ProducedLane(String),

    #[error("a child of the fan-out asks for more than its parent grants: {0}")]
    BeyondGrant(SchedulerError),

    #[error(
        "node `{node}` claims the resource `{resource}`, and a fan-out lane holds only the pools \
         `model_requests`, `commands` and `provider_requests`"
    )]
    UnpooledResource { node: String, resource: String },

    #[error(
        "the fan-out budget of {budget:?} exceeds the allowance of {allowance:?} that the \
         attempt envelope {envelope} holds for its children"
    )]
    BudgetBeyondEnvelope {
        envelope: Digest,
        budget: Spent,
        allowance: Spent,
    },

    #[error(
        "the record holds no open reservation of the attempt envelope {envelope} for this \
         generation at epoch {epoch}"
    )]
    EnvelopeNotOpen { envelope: Digest, epoch: u64 },

    #[error(
        "the attempt account debits the envelope {account}, and the children share the envelope \
         {envelope}; a share is held only on the envelope it names"
    )]
    ForeignAccount { account: Digest, envelope: Digest },

    #[error("the share of slot `{slot}` cannot be held on the attempt envelope: {refused}")]
    Share { slot: String, refused: Refused },

    #[error("the fan-out cannot schedule its children: {0}")]
    Scheduler(SchedulerError),

    #[error(transparent)]
    Lease(#[from] LeaseError),

    #[error(transparent)]
    Plan(#[from] PlanError),

    #[error(transparent)]
    Identity(#[from] IdentityError),

    #[error("the record holds no head, so no lease admits the fan-out")]
    NoRecord,

    #[error("the record cannot be {action}: {cause}")]
    Record {
        action: &'static str,
        cause: &'static str,
    },

    #[error(
        "the record moved {attempts} times while {slot} was written; it moved from {} to {}",
        .held.as_deref().unwrap_or("(absent)"),
        .current.as_deref().unwrap_or("(absent)")
    )]
    Moved {
        slot: String,
        attempts: usize,
        held: Option<String>,
        current: Option<String>,
    },

    #[error(
        "slot `{slot}` is already settled as {settled}, so a later outcome does not replace it"
    )]
    Settled { slot: String, settled: &'static str },

    #[error(
        "the output of slot `{slot}` is already recorded with other content; an output \
         identity is never reused"
    )]
    ConflictingOutput { slot: String },

    #[error("the accepted output of slot `{slot}` cannot be read back: {state}")]
    Hydrate { slot: String, state: &'static str },

    #[error(
        "the record does not retain {missing} artifacts of the accepted output of slot `{slot}`"
    )]
    NotRetained { slot: String, missing: usize },

    #[error("the output of slot `{slot}` cannot be written to the repository")]
    Unwritable { slot: String },

    #[error("the repository cannot be named for artifact reads and writes")]
    Repository,

    #[error("the child of slot `{slot}` ended without an outcome that this fan-out can record")]
    Lost { slot: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SharedEnvelope {
    id: Digest,
    allowance: Spent,
}

impl SharedEnvelope {
    pub fn open(
        record: &WorkRecord,
        lease: &AdmissionLease,
        id: Digest,
    ) -> Result<SharedEnvelope, FanOutError> {
        record
            .reservations
            .iter()
            .find(|entry| {
                entry.id == id
                    && entry.generation == lease.generation()
                    && entry.epoch == lease.epoch()
                    && entry.settlement.is_none()
            })
            .map(|entry| SharedEnvelope {
                id,
                allowance: entry.allowance.spent(),
            })
            .ok_or(FanOutError::EnvelopeNotOpen {
                envelope: id,
                epoch: lease.epoch(),
            })
    }

    pub fn id(&self) -> Digest {
        self.id
    }

    pub fn allowance(&self) -> Spent {
        self.allowance
    }
}

pub struct Parent<'a> {
    pub capability: &'a CapabilityDescriptor,
    pub claims: Vec<Claim>,
    pub pools: Pools,
    pub budget: Spent,
    pub envelope: SharedEnvelope,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Bounds {
    pub claims: Vec<Claim>,
    pub pools: Pools,
    pub budget: Spent,
}

pub struct Attempt<'a> {
    pub authority: &'a RecordAuthority,
    pub scope: &'a RecordScope<'a>,
    pub repository: &'a Path,
    pub clock: &'a dyn Clock,
    pub lease: &'a AdmissionLease,
    pub account: Option<&'a RequestAccount>,
    pub term_ms: u64,
    pub contents: &'a FactContents,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SlotOutcome<P> {
    Accepted(P),
    Rejected { reason: String },
    Cancelled { reason: String },
    Unstarted(NodeState),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SlotResult<P> {
    pub slot: NodeId,
    pub outcome: SlotOutcome<P>,
}

#[derive(Debug)]
pub struct Fanned<P> {
    pub slots: Vec<SlotResult<P>>,
    pub admitted: Vec<NodeId>,
    pub revision: String,
    pub lease: AdmissionLease,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Partial {
    Sufficient,
    AwaitAll,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Selection {
    Every,
    Required,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JoinPolicy {
    required: u32,
    partial: Partial,
    selection: Selection,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Joined<P> {
    Passed {
        selected: Vec<(NodeId, P)>,
    },
    Suspended {
        required: u32,
        accepted: u32,
        open: Vec<NodeId>,
    },
    Unreachable {
        required: u32,
        accepted: u32,
        rejected: Vec<NodeId>,
    },
}

impl JoinPolicy {
    pub fn new(
        required_successes: u32,
        partial: Partial,
        selection: Selection,
    ) -> Result<JoinPolicy, FanOutError> {
        match required_successes {
            0 => Err(FanOutError::NoSuccessRequired),
            required => Ok(JoinPolicy {
                required,
                partial,
                selection,
            }),
        }
    }

    pub(crate) fn every(lanes: u32) -> JoinPolicy {
        JoinPolicy {
            required: lanes.max(1),
            partial: Partial::AwaitAll,
            selection: Selection::Every,
        }
    }

    pub fn required_successes(&self) -> u32 {
        self.required
    }

    pub fn partial(&self) -> Partial {
        self.partial
    }

    pub fn selection(&self) -> Selection {
        self.selection
    }

    pub fn join<P: Clone>(&self, slots: &[SlotResult<P>]) -> Joined<P> {
        self.settle(slots.to_vec())
    }

    pub fn settle<P>(&self, slots: Vec<SlotResult<P>>) -> Joined<P> {
        let mut accepted = Vec::new();
        let mut rejected = Vec::new();
        let mut open = Vec::new();
        for result in slots {
            match result.outcome {
                SlotOutcome::Accepted(output) => accepted.push((result.slot, output)),
                SlotOutcome::Rejected { .. } => rejected.push(result.slot),
                SlotOutcome::Cancelled { .. } | SlotOutcome::Unstarted(_) => open.push(result.slot),
            }
        }
        let required = self.required as usize;
        let count = u32::try_from(accepted.len()).unwrap_or(u32::MAX);
        if accepted.len().saturating_add(open.len()) < required {
            return Joined::Unreachable {
                required: self.required,
                accepted: count,
                rejected,
            };
        }
        if accepted.len() < required || (self.partial == Partial::AwaitAll && !open.is_empty()) {
            return Joined::Suspended {
                required: self.required,
                accepted: count,
                open,
            };
        }
        let selected = match self.selection {
            Selection::Every => accepted,
            Selection::Required => accepted.into_iter().take(required).collect(),
        };
        Joined::Passed { selected }
    }
}

struct Child<P> {
    slot: NodeId,
    definition: DefinitionDigest,
    input: Digest,
    plan: Arc<Plan<P>>,
    bounds: Bounds,
    cancel: CancellationToken,
}

impl<P> Child<P> {
    fn key(&self, generation: GenerationId) -> NodeKey {
        NodeKey {
            generation,
            node: self.slot.clone(),
            definition: self.definition,
            input: self.input,
        }
    }
}

struct Finished<P> {
    slot: NodeId,
    ran: Option<Result<P, String>>,
    cancelled: bool,
}

struct Running<P> {
    head: RecordHead,
    lease: AdmissionLease,
    generation: GenerationId,
    scheduler: Scheduler,
    writer: ObjectWriter,
    sender: mpsc::UnboundedSender<Finished<P>>,
    receiver: mpsc::UnboundedReceiver<Finished<P>>,
    running: BTreeMap<NodeId, Started>,
    outcomes: BTreeMap<NodeId, SlotOutcome<P>>,
    admitted: Vec<NodeId>,
    contents: Arc<FactContents>,
}

pub(crate) struct Slots<P> {
    segment: String,
    bound: u32,
    authority: Vec<EffectAuthority>,
    producer: ProducerDigest,
    claims: Vec<Claim>,
    pools: Pools,
    budget: Spent,
    envelope: SharedEnvelope,
    remaining: ResourceGrant,
    children: Vec<Child<P>>,
}

pub struct Children<E, P> {
    fan_out: FanOut<E, P>,
    slots: Slots<P>,
}

impl<E: Payload, P: Payload> Children<E, P> {
    pub fn new(parent: Parent<'_>, fan_out: FanOut<E, P>) -> Result<Children<E, P>, FanOutError> {
        let slots = Slots::new(parent, fan_out.segment(), fan_out.bound())?;
        Ok(Children { fan_out, slots })
    }

    pub fn add(
        &mut self,
        item: E,
        bounds: Bounds,
        cancel: CancellationToken,
    ) -> Result<NodeId, FanOutError> {
        let index = self.slots.next()?;
        let encoded = serde_json::to_vec(&item)
            .map_err(|error| PlanError::BoundaryInput(error.to_string()))?;
        let plan = self.fan_out.lane(index, item)?;
        self.slots.add(plan, &encoded, bounds, cancel)
    }

    pub async fn run(self, attempt: &Attempt<'_>) -> Result<Fanned<P>, FanOutError> {
        self.slots.run(attempt).await
    }
}

impl<P: Payload> Slots<P> {
    pub(crate) fn new(
        parent: Parent<'_>,
        segment: &str,
        bound: u32,
    ) -> Result<Slots<P>, FanOutError> {
        let envelope = parent.envelope;
        if !within(&parent.budget, &envelope.allowance) {
            return Err(FanOutError::BudgetBeyondEnvelope {
                envelope: envelope.id,
                budget: parent.budget,
                allowance: envelope.allowance,
            });
        }
        Ok(Slots {
            segment: segment.to_string(),
            bound,
            authority: parent.capability.requirements.authority.clone(),
            producer: controller(parent.capability)?,
            remaining: ResourceGrant::root(&parent.claims, parent.pools, parent.budget),
            claims: parent.claims,
            pools: parent.pools,
            budget: parent.budget,
            envelope,
            children: Vec::new(),
        })
    }

    fn next(&self) -> Result<u32, FanOutError> {
        match u32::try_from(self.children.len()) {
            Ok(index) if index < self.bound => Ok(index),
            _ => Err(FanOutError::BoundExceeded {
                segment: self.segment.clone(),
                bound: self.bound,
            }),
        }
    }

    pub(crate) fn add(
        &mut self,
        plan: Plan<P>,
        encoded: &[u8],
        bounds: Bounds,
        cancel: CancellationToken,
    ) -> Result<NodeId, FanOutError> {
        let index = self.next()?;
        for node in plan.nodes() {
            if node.producer.is_some() {
                return Err(FanOutError::ProducedLane(node.path.as_str().to_string()));
            }
            for wanted in &node.requirements.authority {
                self.authorized(node.path.as_str(), wanted)?;
            }
        }
        if let Some(pool) = bounds.pools.beyond(&self.pools) {
            return Err(FanOutError::BeyondGrant(SchedulerError::PoolBeyondGrant {
                holder: "the child grant".to_string(),
                pool,
                wanted: bounds.pools.of(pool),
                granted: self.pools.of(pool),
            }));
        }
        self.remaining
            .child(&bounds.claims, Pools::default(), bounds.budget)
            .map_err(FanOutError::BeyondGrant)?;
        let definitions: Vec<&[u8]> = plan
            .nodes()
            .iter()
            .map(|node| node.definition.0 .0.as_slice())
            .collect();
        let slot = NodeId::parse(&format!("{}/{index}", self.segment))?;
        self.children.push(Child {
            slot: slot.clone(),
            definition: DefinitionDigest(Digest::of_fields(LANE_DEFINITION, &definitions)),
            input: Digest::of_fields(SLOT_INPUT, &[encoded]),
            plan: Arc::new(plan),
            bounds,
            cancel,
        });
        Ok(slot)
    }

    pub(crate) async fn run(self, attempt: &Attempt<'_>) -> Result<Fanned<P>, FanOutError> {
        if let Some(account) = attempt.account {
            if account.envelope() != self.envelope.id {
                return Err(FanOutError::ForeignAccount {
                    account: account.envelope(),
                    envelope: self.envelope.id,
                });
            }
        }
        let head = read(attempt).await?;
        attempt.lease.current(head.record(), attempt.clock)?;
        let generation = attempt.lease.generation();
        let reader = ObjectReader::new(attempt.repository).map_err(|_| FanOutError::Repository)?;
        let writer = ObjectWriter::new(attempt.repository).map_err(|_| FanOutError::Repository)?;
        let mut outcomes: BTreeMap<NodeId, SlotOutcome<P>> = BTreeMap::new();
        let mut nodes = Vec::new();
        for child in &self.children {
            match settled(head.record(), &child.key(generation)) {
                Some(SlotRecord::Accepted { output }) => {
                    let output = hydrated(&reader, head.record(), output, &child.slot)?;
                    outcomes.insert(child.slot.clone(), SlotOutcome::Accepted(output));
                }
                Some(SlotRecord::Rejected { reason }) => {
                    let reason = reason.clone();
                    outcomes.insert(child.slot.clone(), SlotOutcome::Rejected { reason });
                }
                Some(SlotRecord::Cancelled { .. }) | None => nodes.push(Node {
                    id: child.slot.clone(),
                    depends_on: vec![],
                    claims: child.bounds.claims.clone(),
                    demand: child.bounds.pools,
                    cost: Some(Funding::Share(Share {
                        envelope: self.envelope.id,
                        allowance: child.bounds.budget,
                    })),
                }),
            }
        }
        let grant = ResourceGrant::root(&self.claims, self.pools, self.budget);
        let scheduler =
            Scheduler::new(grant, attempt.lease.clone(), nodes).map_err(FanOutError::Scheduler)?;
        let (sender, receiver) = mpsc::unbounded_channel::<Finished<P>>();
        let mut run = Running {
            head,
            lease: attempt.lease.clone(),
            generation,
            scheduler,
            writer,
            sender,
            receiver,
            running: BTreeMap::new(),
            outcomes,
            admitted: Vec::new(),
            contents: Arc::new(attempt.contents.clone()),
        };
        if let Err(error) = self.drive(attempt, &mut run).await {
            self.drain(attempt, &mut run).await;
            return Err(error);
        }
        let states = run.scheduler.states();
        let slots = self
            .children
            .iter()
            .map(|child| SlotResult {
                slot: child.slot.clone(),
                outcome: run.outcomes.remove(&child.slot).unwrap_or_else(|| {
                    SlotOutcome::Unstarted(
                        states
                            .get(&child.slot)
                            .cloned()
                            .unwrap_or(NodeState::Waiting),
                    )
                }),
            })
            .collect();
        Ok(Fanned {
            slots,
            admitted: run.admitted,
            revision: run.head.revision().to_string(),
            lease: run.lease,
        })
    }

    async fn drive(&self, attempt: &Attempt<'_>, run: &mut Running<P>) -> Result<(), FanOutError> {
        loop {
            kept(attempt, run).await?;
            let gate = Gate {
                record: run.head.record(),
                clock: attempt.clock,
            };
            let admitted = run.scheduler.admit(&gate).map_err(FanOutError::Scheduler)?;
            for started in admitted {
                self.start(attempt, run, started)?;
            }
            let Some(waiting) = run.running.keys().next().cloned() else {
                return Ok(());
            };
            let finished = next(attempt, run, &waiting).await?;
            self.settle(attempt, run, finished).await?;
        }
    }

    fn start(
        &self,
        attempt: &Attempt<'_>,
        run: &mut Running<P>,
        started: Started,
    ) -> Result<(), FanOutError> {
        let child = self.child(started.node())?;
        let share = attempt
            .account
            .map(|account| account.withhold(child.bounds.budget))
            .transpose()
            .map_err(|refused| FanOutError::Share {
                slot: child.slot.as_str().to_string(),
                refused,
            })?;
        let plan = Arc::clone(&child.plan);
        let token = child.cancel.clone();
        let slot = child.slot.clone();
        let report = run.sender.clone();
        let contents = Arc::clone(&run.contents);
        std::thread::spawn(move || {
            let ran = match token.is_cancelled() {
                true => None,
                false => Some(
                    catch_unwind(AssertUnwindSafe(|| plan.run_reading(&contents)))
                        .map_err(|_| PANICKED.to_string())
                        .and_then(|ran| {
                            ran.map(|ran| ran.output).map_err(|error| error.to_string())
                        }),
                ),
            };
            drop(share);
            let cancelled = token.is_cancelled();
            let _ = report.send(Finished {
                slot,
                ran,
                cancelled,
            });
        });
        run.admitted.push(started.node().clone());
        run.running.insert(started.node().clone(), started);
        Ok(())
    }

    async fn drain(&self, attempt: &Attempt<'_>, run: &mut Running<P>) {
        let mut recording = true;
        while let Some(waiting) = run.running.keys().next().cloned() {
            let finished = match recording {
                true => match next(attempt, run, &waiting).await {
                    Ok(finished) => finished,
                    Err(_) => {
                        recording = false;
                        continue;
                    }
                },
                false => match run.receiver.recv().await {
                    Some(finished) => finished,
                    None => return,
                },
            };
            if recording {
                recording = self.settle(attempt, run, finished).await.is_ok();
            } else {
                run.running.remove(&finished.slot);
            }
        }
    }

    async fn settle(
        &self,
        attempt: &Attempt<'_>,
        run: &mut Running<P>,
        finished: Finished<P>,
    ) -> Result<(), FanOutError> {
        let Finished {
            slot,
            ran,
            cancelled,
        } = finished;
        let started = run.running.remove(&slot).ok_or_else(|| FanOutError::Lost {
            slot: slot.as_str().to_string(),
        })?;
        let key = self.child(&slot)?.key(run.generation);
        let (record, outcome, ended, binding) = match ran {
            _ if cancelled => cancelled_slot(),
            None => cancelled_slot(),
            Some(Err(reason)) => (
                SlotRecord::Rejected {
                    reason: reason.clone(),
                },
                SlotOutcome::Rejected { reason },
                Some(Outcome::Failed),
                None,
            ),
            Some(Ok(output)) => {
                let binding = self.bound(&run.writer, &key, &output)?;
                (
                    SlotRecord::Accepted {
                        output: binding.id(),
                    },
                    SlotOutcome::Accepted(output),
                    Some(Outcome::Succeeded),
                    Some(binding),
                )
            }
        };
        kept(attempt, run).await?;
        let entry = SlotEntry {
            key,
            epoch: run.lease.epoch(),
            outcome: record,
        };
        run.head = recorded(attempt, run, &entry, binding.as_ref()).await?;
        match ended {
            Some(outcome) => started.finish(outcome),
            None => drop(started),
        }
        run.outcomes.insert(slot, outcome);
        Ok(())
    }

    fn child(&self, slot: &NodeId) -> Result<&Child<P>, FanOutError> {
        self.children
            .iter()
            .find(|child| child.slot == *slot)
            .ok_or_else(|| FanOutError::Lost {
                slot: slot.as_str().to_string(),
            })
    }

    fn authorized(&self, node: &str, wanted: &EffectAuthority) -> Result<(), FanOutError> {
        let granted = self
            .authority
            .iter()
            .find(|held| held.effect == wanted.effect)
            .map(|held| held.minimum);
        let broader = match (granted, wanted.minimum) {
            (None, _) => true,
            (Some(HumanDecisionRequirement::Human), HumanDecisionRequirement::Automatic) => true,
            (Some(HumanDecisionRequirement::Human), HumanDecisionRequirement::Human)
            | (Some(HumanDecisionRequirement::Automatic), _) => false,
        };
        match broader {
            true => Err(FanOutError::AuthorityBeyondParent {
                node: node.to_string(),
                effect: wanted.effect.clone(),
                wanted: wanted.minimum,
                granted,
            }),
            false => Ok(()),
        }
    }

    fn bound(
        &self,
        writer: &ObjectWriter,
        key: &NodeKey,
        output: &P,
    ) -> Result<OutputBinding, FanOutError> {
        let unwritable = || FanOutError::Unwritable {
            slot: key.node.as_str().to_string(),
        };
        let value =
            serde_json::to_value(output).map_err(|error| PlanError::Output(error.to_string()))?;
        let (json, candidate) =
            written(writer, key.generation, &key.node, &value).map_err(|_| unwritable())?;
        let evidence = serde_json::to_vec(&serde_json::json!({
            "slot": key.node,
            "outcome": "accepted",
            "output": json.digest,
        }))
        .map_err(|error| PlanError::Output(error.to_string()))?;
        let evidence = writer
            .blob(ArtifactKind::Evidence, &evidence)
            .map_err(|_| unwritable())?;
        Ok(OutputBinding {
            key: key.clone(),
            producer: self.producer,
            facts: vec![],
            artifacts: vec![candidate, json, evidence],
            evidence: vec![],
        })
    }
}

async fn next<P>(
    attempt: &Attempt<'_>,
    run: &mut Running<P>,
    waiting: &NodeId,
) -> Result<Finished<P>, FanOutError> {
    let poll = Duration::from_millis(heartbeat(attempt.term_ms));
    loop {
        match tokio::time::timeout(poll, run.receiver.recv()).await {
            Ok(Some(finished)) => return Ok(finished),
            Ok(None) => {
                return Err(FanOutError::Lost {
                    slot: waiting.as_str().to_string(),
                })
            }
            Err(_) => kept(attempt, run).await?,
        }
    }
}

async fn kept<P>(attempt: &Attempt<'_>, run: &mut Running<P>) -> Result<(), FanOutError> {
    if !due(&run.lease, attempt.clock, attempt.term_ms) {
        return Ok(());
    }
    let held = Some(run.head.revision().to_string());
    for _ in 0..WRITE_ATTEMPTS {
        let renewed = renew(
            attempt.authority,
            attempt.scope,
            attempt.clock,
            &run.head,
            &run.lease,
            attempt.term_ms,
        )
        .await
        .map_err(leased)?;
        match renewed {
            Proceeded::Ran(Admitted { lease, head }) => {
                renewed_into(attempt.account, &lease);
                run.lease = lease;
                run.head = head;
                return Ok(());
            }
            Proceeded::Conflict { .. } => run.head = read(attempt).await?,
        }
    }
    Err(FanOutError::Moved {
        slot: THE_LEASE.to_string(),
        attempts: WRITE_ATTEMPTS,
        held,
        current: Some(run.head.revision().to_string()),
    })
}

fn leased(error: LeaseError) -> FanOutError {
    match error {
        LeaseError::Update(update) => FanOutError::Record {
            action: "renewed",
            cause: update_cause(&update),
        },
        other => FanOutError::Lease(other),
    }
}

fn cancelled_slot<P>() -> (
    SlotRecord,
    SlotOutcome<P>,
    Option<Outcome>,
    Option<OutputBinding>,
) {
    (
        SlotRecord::Cancelled {
            reason: CANCELLED.to_string(),
        },
        SlotOutcome::Cancelled {
            reason: CANCELLED.to_string(),
        },
        None,
        None,
    )
}

fn settled<'a>(record: &'a WorkRecord, key: &NodeKey) -> Option<&'a SlotRecord> {
    record
        .slots
        .iter()
        .find(|entry| entry.key == *key)
        .map(|entry| &entry.outcome)
}

fn hydrated<P: Payload>(
    reader: &ObjectReader,
    record: &WorkRecord,
    output: &Digest,
    slot: &NodeId,
) -> Result<P, FanOutError> {
    let unreadable = |state| FanOutError::Hydrate {
        slot: slot.as_str().to_string(),
        state,
    };
    let binding = record
        .outputs
        .iter()
        .find(|binding| binding.id() == *output)
        .ok_or_else(|| unreadable("absent"))?;
    let json = binding
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == ArtifactKind::Json)
        .ok_or_else(|| unreadable("no_json"))?;
    match reader.resolve(json) {
        Ok(ResolvedArtifact::Json(value)) => {
            serde_json::from_value(value).map_err(|_| unreadable("mistyped"))
        }
        Ok(_) => Err(unreadable("wrong_type")),
        Err(error) => Err(unreadable(error.state())),
    }
}

async fn read(attempt: &Attempt<'_>) -> Result<RecordHead, FanOutError> {
    attempt
        .authority
        .read(attempt.scope.cancel)
        .await
        .map_err(|error| FanOutError::Record {
            action: "read",
            cause: store_cause(&error),
        })?
        .ok_or(FanOutError::NoRecord)
}

async fn recorded<P>(
    attempt: &Attempt<'_>,
    run: &Running<P>,
    entry: &SlotEntry,
    binding: Option<&OutputBinding>,
) -> Result<RecordHead, FanOutError> {
    let slot = format!("the outcome of slot `{}`", entry.key.node.as_str());
    let mut head = run.head.clone();
    let held = Some(head.revision().to_string());
    for _ in 0..WRITE_ATTEMPTS {
        run.lease.current(head.record(), attempt.clock)?;
        let next = slotted(head.record(), entry, binding)?;
        let stored = attempt
            .authority
            .update(attempt.scope, Some(head.revision()), &next)
            .await
            .map_err(|error| FanOutError::Record {
                action: "written",
                cause: update_cause(&error),
            })?;
        match stored {
            CompareResult::Stored(stored) => {
                if let Some(binding) = binding {
                    let missing = attempt
                        .authority
                        .unretained(stored.revision(), &binding.artifacts, attempt.scope.cancel)
                        .await
                        .map_err(|error| FanOutError::Record {
                            action: "read",
                            cause: store_cause(&error),
                        })?
                        .len();
                    if missing > 0 {
                        return Err(FanOutError::NotRetained {
                            slot: entry.key.node.as_str().to_string(),
                            missing,
                        });
                    }
                }
                return Ok(stored);
            }
            CompareResult::Conflict { .. } => head = read(attempt).await?,
        }
    }
    Err(FanOutError::Moved {
        slot,
        attempts: WRITE_ATTEMPTS,
        held,
        current: Some(head.revision().to_string()),
    })
}

fn slotted(
    record: &WorkRecord,
    entry: &SlotEntry,
    binding: Option<&OutputBinding>,
) -> Result<WorkRecord, FanOutError> {
    let slot = || entry.key.node.as_str().to_string();
    let mut next = record.clone();
    let id = entry.id();
    match next.slots.iter().position(|held| held.id() == id) {
        Some(at) => match &next.slots[at].outcome {
            SlotRecord::Accepted { .. } => {
                return Err(FanOutError::Settled {
                    slot: slot(),
                    settled: "accepted",
                })
            }
            SlotRecord::Rejected { .. } => {
                return Err(FanOutError::Settled {
                    slot: slot(),
                    settled: "rejected",
                })
            }
            SlotRecord::Cancelled { .. } => next.slots[at] = entry.clone(),
        },
        None => next.slots.push(entry.clone()),
    }
    if let Some(binding) = binding {
        match next.outputs.iter().find(|held| held.id() == binding.id()) {
            Some(held) if held == binding => {}
            Some(_) => return Err(FanOutError::ConflictingOutput { slot: slot() }),
            None => next.outputs.push(binding.clone()),
        }
    }
    Ok(next)
}

fn store_cause(error: &StoreError) -> &'static str {
    match error {
        StoreError::Rejected { .. } => "the remote refused the record update",
        StoreError::Unavailable { .. } => "git failed in the record repository",
        StoreError::Record(_) => "the record is not a valid record document",
        StoreError::Artifact(_) => "an artifact the record names cannot be read",
        StoreError::EntryConflict { .. } => {
            "an entry differs between the stored record and this update"
        }
        StoreError::ForeignRecord { .. } => "the record belongs to other work",
        _ => "the record store refused the operation",
    }
}

fn update_cause(error: &RecordUpdateError) -> &'static str {
    match error {
        RecordUpdateError::Denied { .. } => "deployment policy denies the record update",
        RecordUpdateError::AwaitingDecision { .. } => {
            "the record update waits for a human decision"
        }
        RecordUpdateError::GrantDiverged { .. } | RecordUpdateError::Unauthorized { .. } => {
            "the record update was not authorized"
        }
        RecordUpdateError::Record(_) => "the record is not a valid record document",
        RecordUpdateError::Store(store) => store_cause(store),
    }
}

fn authority_name(requirement: HumanDecisionRequirement) -> &'static str {
    match requirement {
        HumanDecisionRequirement::Automatic => "automatic",
        HumanDecisionRequirement::Human => "human",
    }
}

fn granted_name(requirement: HumanDecisionRequirement) -> &'static str {
    match requirement {
        HumanDecisionRequirement::Automatic => "automatic authority for it",
        HumanDecisionRequirement::Human => "it only with a human decision",
    }
}

fn within(wanted: &Spent, room: &Spent) -> bool {
    wanted.calls <= room.calls
        && wanted.processed_tokens <= room.processed_tokens
        && wanted.cost_micros <= room.cost_micros
}

#[cfg(test)]
mod tests {
    use fiddle_core::{GenerationId, RequestKey, WorkKey};

    use super::*;

    fn entry(outcome: SlotRecord) -> SlotEntry {
        let work = WorkKey::derive("fiddle", &"jira:ISP-F2".parse().unwrap()).unwrap();
        SlotEntry {
            key: NodeKey {
                generation: GenerationId::of(
                    &RequestKey::derive(&work, "slots", &[], &[]).unwrap(),
                ),
                node: NodeId::parse("variants/0").unwrap(),
                definition: DefinitionDigest(Digest::of_fields("definition", &[])),
                input: Digest::of_fields("input", &[]),
            },
            epoch: 1,
            outcome,
        }
    }

    #[test]
    fn a_settled_slot_is_never_replaced_and_a_cancelled_one_is() {
        let work = WorkKey::derive("fiddle", &"jira:ISP-F2".parse().unwrap()).unwrap();
        let accepted = entry(SlotRecord::Accepted {
            output: Digest::of_fields("output", &[]),
        });
        let rejected = entry(SlotRecord::Rejected {
            reason: "failed".to_string(),
        });
        let cancelled = entry(SlotRecord::Cancelled {
            reason: "cancelled".to_string(),
        });
        let held = |entry: &SlotEntry| WorkRecord {
            slots: vec![entry.clone()],
            ..WorkRecord::empty(work.clone())
        };
        let refusal = |result: Result<WorkRecord, FanOutError>| match result {
            Err(FanOutError::Settled { settled, .. }) => settled.to_string(),
            other => format!("{other:?}"),
        };
        assert_eq!(
            refusal(slotted(&held(&accepted), &rejected, None)),
            "accepted"
        );
        assert_eq!(
            refusal(slotted(&held(&accepted), &cancelled, None)),
            "accepted"
        );
        assert_eq!(
            refusal(slotted(&held(&rejected), &accepted, None)),
            "rejected"
        );
        let replaced = slotted(&held(&cancelled), &accepted, None).unwrap();
        assert_eq!(replaced.slots, vec![accepted.clone()]);
        let fresh = slotted(&WorkRecord::empty(work.clone()), &rejected, None).unwrap();
        assert_eq!(fresh.slots, vec![rejected]);
    }
}
