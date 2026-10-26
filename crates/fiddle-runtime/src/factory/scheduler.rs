use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use fiddle_core::{BudgetError, BudgetLimits, Digest, NodeId, Spent};

use super::lease::{AdmissionLease, Clock, LeaseError};
use super::record::WorkRecord;
use super::reservation::{envelope_id, implementation_room};
use super::runner::{RUN_ENVELOPE, VERIFY_ENVELOPE};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ResourceKind {
    Workspace,
    Branch,
    Tracker,
    Cache,
}

impl ResourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ResourceKind::Workspace => "workspace",
            ResourceKind::Branch => "branch",
            ResourceKind::Tracker => "tracker",
            ResourceKind::Cache => "cache",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Resource {
    kind: ResourceKind,
    name: String,
}

impl Resource {
    pub fn new(kind: ResourceKind, name: &str) -> Result<Resource, SchedulerError> {
        let legal = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        let segment = |s: &str| !s.is_empty() && s != "." && s != ".." && s.chars().all(legal);
        match name.split('/').all(segment) {
            true => Ok(Resource {
                kind,
                name: name.to_string(),
            }),
            false => Err(SchedulerError::NonCanonical { kind }),
        }
    }

    pub fn kind(&self) -> ResourceKind {
        self.kind
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} `{}`", self.kind.as_str(), self.name)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Access {
    Read,
    Write,
}

impl Access {
    pub fn as_str(self) -> &'static str {
        match self {
            Access::Read => "read",
            Access::Write => "write",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Claim {
    pub resource: Resource,
    pub access: Access,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pool {
    Model,
    Command,
    Provider,
}

impl Pool {
    pub fn named(resource: &str) -> Option<Pool> {
        match resource {
            "model_requests" => Some(Pool::Model),
            "commands" => Some(Pool::Command),
            "provider_requests" => Some(Pool::Provider),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Pool::Model => "model request",
            Pool::Command => "command",
            Pool::Provider => "provider",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Pools {
    pub model: u32,
    pub command: u32,
    pub provider: u32,
}

impl Pools {
    pub fn of(&self, pool: Pool) -> u32 {
        match pool {
            Pool::Model => self.model,
            Pool::Command => self.command,
            Pool::Provider => self.provider,
        }
    }

    pub fn beyond(&self, limit: &Pools) -> Option<Pool> {
        [Pool::Model, Pool::Command, Pool::Provider]
            .into_iter()
            .find(|pool| self.of(*pool) > limit.of(*pool))
    }

    fn plus(&self, other: &Pools) -> Pools {
        Pools {
            model: self.model.saturating_add(other.model),
            command: self.command.saturating_add(other.command),
            provider: self.provider.saturating_add(other.provider),
        }
    }

    fn minus(&self, other: &Pools) -> Pools {
        Pools {
            model: self.model.saturating_sub(other.model),
            command: self.command.saturating_sub(other.command),
            provider: self.provider.saturating_sub(other.provider),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    #[error(
        "a {} resource name is one or more `/`-separated segments of ASCII letters, digits, \
         `.`, `_` and `-`, and no segment is empty, `.` or `..`",
        .kind.as_str()
    )]
    NonCanonical { kind: ResourceKind },

    #[error(
        "{holder} claims {} access to {resource}, and its grant holds {}",
        .wanted.as_str(),
        granted.map_or("no access", Access::as_str)
    )]
    ClaimBeyondGrant {
        holder: String,
        resource: Resource,
        wanted: Access,
        granted: Option<Access>,
    },

    #[error(
        "{holder} needs {wanted} {} slots, and its grant holds {granted}",
        .pool.as_str()
    )]
    PoolBeyondGrant {
        holder: String,
        pool: Pool,
        wanted: u32,
        granted: u32,
    },

    #[error("{holder} needs a budget of {wanted:?}, and its grant holds {granted:?}")]
    BudgetBeyondGrant {
        holder: String,
        wanted: Spent,
        granted: Spent,
    },

    #[error("the envelope label `{0}` names an envelope of the runner; a node names another")]
    ReservedEnvelope(String),

    #[error(
        "node `{0}` needs a model request or a provider slot and names no envelope, so nothing \
         would count its paid requests against the grant or the account"
    )]
    Unbudgeted(String),

    #[error("more than one node reserves the envelope `{0}`")]
    DuplicateEnvelope(String),

    #[error(
        "node `{node}` shares the envelope {envelope}, and the record holds no open reservation \
         of it at the current epoch, so no node starts"
    )]
    ShareClosed { node: String, envelope: Digest },

    #[error("more than one node is named `{0}`")]
    DuplicateNode(String),

    #[error("node `{node}` depends on `{dependency}`, which is not a node of this schedule")]
    UnknownDependency { node: String, dependency: String },

    #[error("node `{0}` depends on itself through its dependencies")]
    Cycle(String),

    #[error("the admission lease is not current, so no node starts: {0}")]
    Stale(#[from] LeaseError),

    #[error("generation {generation} has no budget account, so no node starts")]
    NoAccount { generation: Digest },

    #[error("the generation budget is exhausted, so no node starts: {reason}")]
    Exhausted { reason: String },

    #[error(transparent)]
    Budget(#[from] BudgetError),
}

#[derive(Debug, Eq, PartialEq)]
pub struct ResourceGrant {
    claims: BTreeMap<Resource, Access>,
    pools: Pools,
    budget: Spent,
}

impl ResourceGrant {
    pub fn root(claims: &[Claim], pools: Pools, budget: Spent) -> ResourceGrant {
        ResourceGrant {
            claims: canonical(claims),
            pools,
            budget,
        }
    }

    pub fn child(
        &mut self,
        claims: &[Claim],
        pools: Pools,
        budget: Spent,
    ) -> Result<ResourceGrant, SchedulerError> {
        let child = ResourceGrant::root(claims, pools, budget);
        self.covers(
            "the child grant",
            &child.claims,
            &child.pools,
            &child.budget,
        )?;
        for (resource, access) in &child.claims {
            match access {
                Access::Write => self.claims.remove(resource),
                Access::Read => self.claims.insert(resource.clone(), Access::Read),
            };
        }
        self.pools = self.pools.minus(&child.pools);
        self.budget = less(&self.budget, &child.budget);
        Ok(child)
    }

    pub fn pools(&self) -> Pools {
        self.pools
    }

    pub fn budget(&self) -> Spent {
        self.budget
    }

    fn covers(
        &self,
        holder: &str,
        claims: &BTreeMap<Resource, Access>,
        pools: &Pools,
        budget: &Spent,
    ) -> Result<(), SchedulerError> {
        for (resource, wanted) in claims {
            let granted = self.claims.get(resource).copied();
            if granted.is_none_or(|granted| granted < *wanted) {
                return Err(SchedulerError::ClaimBeyondGrant {
                    holder: holder.to_string(),
                    resource: resource.clone(),
                    wanted: *wanted,
                    granted,
                });
            }
        }
        if let Some(pool) = pools.beyond(&self.pools) {
            return Err(SchedulerError::PoolBeyondGrant {
                holder: holder.to_string(),
                pool,
                wanted: pools.of(pool),
                granted: self.pools.of(pool),
            });
        }
        if !within(budget, &self.budget) {
            return Err(SchedulerError::BudgetBeyondGrant {
                holder: holder.to_string(),
                wanted: *budget,
                granted: self.budget,
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Node {
    pub id: NodeId,
    pub depends_on: Vec<NodeId>,
    pub claims: Vec<Claim>,
    pub demand: Pools,
    pub cost: Option<Funding>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Funding {
    Envelope(Envelope),
    Share(Share),
}

impl Funding {
    pub fn allowance(&self) -> Spent {
        match self {
            Funding::Envelope(envelope) => envelope.allowance,
            Funding::Share(share) => share.allowance,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Envelope {
    pub label: String,
    pub allowance: Spent,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Share {
    pub envelope: Digest,
    pub allowance: Spent,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NodeState {
    Waiting,
    WaitingForRoom { needs: Spent, left: Spent },
    Running { epoch: u64 },
    Succeeded,
    Failed,
    Cancelled,
    Blocked { by: NodeId },
    Exhausted { left: Spent, needs: Spent },
}

impl NodeState {
    pub fn is_waiting(&self) -> bool {
        matches!(self, NodeState::Waiting | NodeState::WaitingForRoom { .. })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Succeeded,
    Failed,
}

pub struct Gate<'a> {
    pub record: &'a WorkRecord,
    pub clock: &'a dyn Clock,
}

struct Entry {
    depends_on: Vec<NodeId>,
    claims: BTreeMap<Resource, Access>,
    demand: Pools,
    cost: Option<Funding>,
    state: NodeState,
}

impl Entry {
    fn allowance(&self) -> Spent {
        self.cost
            .as_ref()
            .map_or_else(Spent::default, Funding::allowance)
    }

    fn reserves(&self) -> Option<&Envelope> {
        match &self.cost {
            Some(Funding::Envelope(envelope)) => Some(envelope),
            _ => None,
        }
    }

    fn shares(&self) -> Option<Digest> {
        match &self.cost {
            Some(Funding::Share(share)) => Some(share.envelope),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum Holding {
    Readers(u32),
    Writer,
}

struct Batch {
    held: BTreeMap<Resource, Holding>,
    busy: Pools,
    committed: Spent,
    granted: Spent,
    shared: BTreeMap<Digest, Spent>,
    chosen: Vec<NodeId>,
}

struct State {
    entries: BTreeMap<NodeId, Entry>,
    held: BTreeMap<Resource, Holding>,
    busy: Pools,
    granted: Spent,
    shared: BTreeMap<Digest, Spent>,
}

pub struct Scheduler {
    lease: AdmissionLease,
    limits: Pools,
    budget: Spent,
    state: Arc<Mutex<State>>,
}

impl Scheduler {
    pub fn new(
        grant: ResourceGrant,
        lease: AdmissionLease,
        nodes: Vec<Node>,
    ) -> Result<Scheduler, SchedulerError> {
        let mut entries = BTreeMap::new();
        let mut labels = BTreeSet::new();
        for node in nodes {
            let claims = canonical(&node.claims);
            let allowance = node
                .cost
                .as_ref()
                .map_or_else(Spent::default, Funding::allowance);
            grant.covers(
                &format!("node `{}`", node.id.as_str()),
                &claims,
                &node.demand,
                &allowance,
            )?;
            if entries.contains_key(&node.id) {
                return Err(SchedulerError::DuplicateNode(node.id.as_str().to_string()));
            }
            let paid = node.demand.model > 0 || node.demand.provider > 0;
            if paid && node.cost.is_none() {
                return Err(SchedulerError::Unbudgeted(node.id.as_str().to_string()));
            }
            if let Some(Funding::Envelope(envelope)) = &node.cost {
                if [RUN_ENVELOPE, VERIFY_ENVELOPE].contains(&envelope.label.as_str()) {
                    return Err(SchedulerError::ReservedEnvelope(envelope.label.clone()));
                }
                if !labels.insert(envelope.label.clone()) {
                    return Err(SchedulerError::DuplicateEnvelope(envelope.label.clone()));
                }
            }
            entries.insert(
                node.id,
                Entry {
                    depends_on: node.depends_on,
                    claims,
                    demand: node.demand,
                    cost: node.cost,
                    state: NodeState::Waiting,
                },
            );
        }
        acyclic(&entries)?;
        Ok(Scheduler {
            lease,
            limits: grant.pools,
            budget: grant.budget,
            state: Arc::new(Mutex::new(State {
                entries,
                held: BTreeMap::new(),
                busy: Pools::default(),
                granted: Spent::default(),
                shared: BTreeMap::new(),
            })),
        })
    }

    pub fn admit(&self, gate: &Gate<'_>) -> Result<Vec<Started>, SchedulerError> {
        self.lease.current(gate.record, gate.clock)?;
        let mut state = lock(&self.state);
        let draws = state.entries.values().any(|entry| entry.shares().is_none());
        let room = room(gate, &self.lease, draws)?;
        let caps = open_envelopes(gate.record, &self.lease);
        if let Some((node, envelope)) = state
            .entries
            .iter()
            .filter(|(_, entry)| entry.state.is_waiting())
            .find_map(|(id, entry)| {
                entry
                    .shares()
                    .filter(|envelope| !caps.contains_key(envelope))
                    .map(|envelope| (id.as_str().to_string(), envelope))
            })
        {
            return Err(SchedulerError::ShareClosed { node, envelope });
        }
        let epoch = self.lease.epoch();
        state.block();
        let ready: Vec<NodeId> = state
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.state.is_waiting()
                    && entry.depends_on.iter().all(|dependency| {
                        state
                            .entries
                            .get(dependency)
                            .is_some_and(|entry| entry.state == NodeState::Succeeded)
                    })
            })
            .map(|(id, _)| id.clone())
            .collect();
        let considered = ready.clone();
        let mut batch = Batch {
            held: state.held.clone(),
            busy: state.busy,
            committed: state.unreserved(gate.record, &self.lease),
            granted: state.granted,
            shared: state.shared.clone(),
            chosen: Vec::new(),
        };
        let bounds = Bounds {
            limits: &self.limits,
            room: &room,
            budget: &self.budget,
            caps: &caps,
        };
        for node in ready {
            if let Some(entry) = state.entries.get(&node) {
                batch.offer(node, entry, &bounds);
            }
        }
        let committed = batch.committed;
        state.held = batch.held;
        state.busy = batch.busy;
        state.granted = batch.granted;
        state.shared = batch.shared;
        for node in &batch.chosen {
            if let Some(entry) = state.entries.get_mut(node) {
                entry.state = NodeState::Running { epoch };
            }
        }
        for node in &considered {
            if let Some(entry) = state.entries.get_mut(node) {
                if entry.state.is_waiting() {
                    entry.state = waiting(&committed, entry, &room);
                }
            }
        }
        state.exhaust(&self.budget, &caps);
        state.block();
        Ok(batch
            .chosen
            .into_iter()
            .map(|node| {
                let entry = state.entries.get(&node);
                let envelope = entry
                    .and_then(Entry::reserves)
                    .map(|envelope| envelope_id(self.lease.generation(), epoch, &envelope.label));
                let share = entry.and_then(Entry::shares);
                Started {
                    node,
                    epoch,
                    envelope,
                    share,
                    state: self.state.clone(),
                    open: true,
                }
            })
            .collect())
    }

    pub fn states(&self) -> BTreeMap<NodeId, NodeState> {
        lock(&self.state)
            .entries
            .iter()
            .map(|(id, entry)| (id.clone(), entry.state.clone()))
            .collect()
    }
}

pub struct Started {
    node: NodeId,
    epoch: u64,
    envelope: Option<Digest>,
    share: Option<Digest>,
    state: Arc<Mutex<State>>,
    open: bool,
}

impl Started {
    pub fn node(&self) -> &NodeId {
        &self.node
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn envelope(&self) -> Option<Digest> {
        self.envelope
    }

    pub fn share(&self) -> Option<Digest> {
        self.share
    }

    pub fn finish(mut self, outcome: Outcome) {
        self.open = false;
        let ended = match outcome {
            Outcome::Succeeded => NodeState::Succeeded,
            Outcome::Failed => NodeState::Failed,
        };
        lock(&self.state).release(&self.node, ended);
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if self.open {
            lock(&self.state).release(&self.node, NodeState::Cancelled);
        }
    }
}

impl State {
    fn block(&mut self) {
        loop {
            let blocked: Vec<(NodeId, NodeId)> = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.state.is_waiting())
                .filter_map(|(id, entry)| {
                    entry
                        .depends_on
                        .iter()
                        .find(|dependency| {
                            self.entries.get(*dependency).is_some_and(|entry| {
                                matches!(
                                    entry.state,
                                    NodeState::Failed
                                        | NodeState::Cancelled
                                        | NodeState::Blocked { .. }
                                        | NodeState::Exhausted { .. }
                                )
                            })
                        })
                        .map(|dependency| (id.clone(), dependency.clone()))
                })
                .collect();
            if blocked.is_empty() {
                return;
            }
            for (id, by) in blocked {
                if let Some(entry) = self.entries.get_mut(&id) {
                    entry.state = NodeState::Blocked { by };
                }
            }
        }
    }

    fn exhaust(&mut self, budget: &Spent, caps: &BTreeMap<Digest, Spent>) {
        let granted = self.granted;
        for entry in self.entries.values_mut() {
            let allowance = entry.allowance();
            let fits = |left: &Spent| within(&allowance, left);
            let grant_left = less(budget, &granted);
            let envelope_left = entry.shares().map(|envelope| {
                less(
                    &caps.get(&envelope).copied().unwrap_or_default(),
                    &self.shared.get(&envelope).copied().unwrap_or_default(),
                )
            });
            let left = match envelope_left {
                Some(envelope_left) if fits(&grant_left) => envelope_left,
                _ => grant_left,
            };
            if entry.state.is_waiting() && !fits(&left) {
                entry.state = NodeState::Exhausted {
                    left,
                    needs: allowance,
                };
            }
        }
    }

    fn unreserved(&self, record: &WorkRecord, lease: &AdmissionLease) -> Spent {
        self.entries
            .values()
            .filter(|entry| matches!(entry.state, NodeState::Running { .. }))
            .filter(|entry| {
                entry.reserves().is_some_and(|envelope| {
                    let id = envelope_id(lease.generation(), lease.epoch(), &envelope.label);
                    !record.reservations.iter().any(|reserved| reserved.id == id)
                })
            })
            .fold(Spent::default(), |total, entry| {
                plus(&total, &entry.allowance())
            })
    }

    fn release(&mut self, node: &NodeId, ended: NodeState) {
        let Some(entry) = self.entries.get_mut(node) else {
            return;
        };
        entry.state = ended;
        for resource in entry.claims.keys() {
            let freed = match self.held.get(resource) {
                Some(Holding::Readers(count)) if *count > 1 => Some(Holding::Readers(count - 1)),
                _ => None,
            };
            match freed {
                Some(holding) => self.held.insert(resource.clone(), holding),
                None => self.held.remove(resource),
            };
        }
        self.busy = self.busy.minus(&entry.demand);
        self.block();
    }
}

fn waiting(committed: &Spent, entry: &Entry, room: &Spent) -> NodeState {
    if entry.reserves().is_none() {
        return NodeState::Waiting;
    }
    let needs = entry.allowance();
    let fits = committed
        .checked_add(&needs)
        .is_ok_and(|total| within(&total, room));
    match fits {
        true => NodeState::Waiting,
        false => NodeState::WaitingForRoom {
            needs,
            left: less(room, committed),
        },
    }
}

struct Bounds<'a> {
    limits: &'a Pools,
    room: &'a Spent,
    budget: &'a Spent,
    caps: &'a BTreeMap<Digest, Spent>,
}

impl Batch {
    fn offer(&mut self, node: NodeId, entry: &Entry, bounds: &Bounds<'_>) {
        let Bounds {
            limits,
            room,
            budget,
            caps,
        } = bounds;
        let allowance = entry.allowance();
        let busy = self.busy.plus(&entry.demand);
        let committed = match entry.reserves() {
            Some(_) => self.committed.checked_add(&allowance).ok(),
            None => Some(self.committed),
        };
        let granted = self.granted.checked_add(&allowance).ok();
        let shared = match entry.shares() {
            Some(envelope) => {
                let total = self
                    .shared
                    .get(&envelope)
                    .copied()
                    .unwrap_or_default()
                    .checked_add(&allowance)
                    .ok()
                    .filter(|total| caps.get(&envelope).is_some_and(|cap| within(total, cap)));
                match total {
                    Some(total) => Some((envelope, total)),
                    None => return,
                }
            }
            None => None,
        };
        let free =
            entry.claims.iter().all(
                |(resource, access)| match (self.held.get(resource), access) {
                    (None, _) => true,
                    (Some(Holding::Readers(_)), Access::Read) => true,
                    (Some(_), _) => false,
                },
            );
        let (Some(committed), Some(granted)) = (committed, granted) else {
            return;
        };
        if busy.beyond(limits).is_some()
            || !within(&committed, room)
            || !within(&granted, budget)
            || !free
        {
            return;
        }
        for (resource, access) in &entry.claims {
            let holding = match (self.held.get(resource), access) {
                (Some(Holding::Readers(count)), Access::Read) => Holding::Readers(count + 1),
                (_, Access::Read) => Holding::Readers(1),
                (_, Access::Write) => Holding::Writer,
            };
            self.held.insert(resource.clone(), holding);
        }
        self.busy = busy;
        self.committed = committed;
        self.granted = granted;
        if let Some((envelope, total)) = shared {
            self.shared.insert(envelope, total);
        }
        self.chosen.push(node);
    }
}

fn open_envelopes(record: &WorkRecord, lease: &AdmissionLease) -> BTreeMap<Digest, Spent> {
    record
        .reservations
        .iter()
        .filter(|entry| {
            entry.generation == lease.generation()
                && entry.epoch == lease.epoch()
                && entry.settlement.is_none()
        })
        .map(|entry| (entry.id, entry.allowance.spent()))
        .collect()
}

fn room(gate: &Gate<'_>, lease: &AdmissionLease, draws: bool) -> Result<Spent, SchedulerError> {
    let generation = lease.generation();
    let absent = || SchedulerError::NoAccount {
        generation: generation.0,
    };
    let limits = gate
        .record
        .accounts
        .iter()
        .find(|account| account.generation == generation)
        .ok_or_else(absent)?
        .effective();
    let now_ms = gate.clock.now_ms();
    if now_ms >= limits.expires_at_unix_ms {
        return Err(SchedulerError::Exhausted {
            reason: format!(
                "the budget deadline at {} ms has passed, and the clock reads {now_ms} ms",
                limits.expires_at_unix_ms
            ),
        });
    }
    let room = implementation_room(gate.record, generation)?.ok_or_else(absent)?;
    match exhaustion(&room, limits) {
        Some(reason) if draws => Err(SchedulerError::Exhausted { reason }),
        _ => Ok(room),
    }
}

pub fn exhaustion(room: &Spent, limits: &BudgetLimits) -> Option<String> {
    let money = limits.max_cost_micros.is_some();
    match room.calls == 0 || room.processed_tokens == 0 || (money && room.cost_micros == 0) {
        false => None,
        true => Some(format!(
            "after its verification reserve the generation has {} calls, {} processed tokens \
             and {} cost micros left for implementation",
            room.calls,
            room.processed_tokens,
            match money {
                true => room.cost_micros.to_string(),
                false => "unlimited".to_string(),
            },
        )),
    }
}

fn canonical(claims: &[Claim]) -> BTreeMap<Resource, Access> {
    let mut merged = BTreeMap::new();
    for claim in claims {
        let access = merged.entry(claim.resource.clone()).or_insert(claim.access);
        *access = (*access).max(claim.access);
    }
    merged
}

fn plus(left: &Spent, right: &Spent) -> Spent {
    Spent {
        calls: left.calls.saturating_add(right.calls),
        processed_tokens: left.processed_tokens.saturating_add(right.processed_tokens),
        cost_micros: left.cost_micros.saturating_add(right.cost_micros),
    }
}

fn less(left: &Spent, right: &Spent) -> Spent {
    Spent {
        calls: left.calls.saturating_sub(right.calls),
        processed_tokens: left.processed_tokens.saturating_sub(right.processed_tokens),
        cost_micros: left.cost_micros.saturating_sub(right.cost_micros),
    }
}

fn within(wanted: &Spent, room: &Spent) -> bool {
    wanted.calls <= room.calls
        && wanted.processed_tokens <= room.processed_tokens
        && wanted.cost_micros <= room.cost_micros
}

fn acyclic(entries: &BTreeMap<NodeId, Entry>) -> Result<(), SchedulerError> {
    for (id, entry) in entries {
        if let Some(dependency) = entry
            .depends_on
            .iter()
            .find(|dependency| !entries.contains_key(*dependency))
        {
            return Err(SchedulerError::UnknownDependency {
                node: id.as_str().to_string(),
                dependency: dependency.as_str().to_string(),
            });
        }
    }
    let mut placed: BTreeSet<&NodeId> = BTreeSet::new();
    while placed.len() < entries.len() {
        let next: Vec<&NodeId> = entries
            .iter()
            .filter(|(id, entry)| {
                !placed.contains(id) && entry.depends_on.iter().all(|dep| placed.contains(dep))
            })
            .map(|(id, _)| id)
            .collect();
        if next.is_empty() {
            let looped = entries
                .keys()
                .find(|id| !placed.contains(id))
                .map_or_else(String::new, |id| id.as_str().to_string());
            return Err(SchedulerError::Cycle(looped));
        }
        placed.extend(next);
    }
    Ok(())
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}
