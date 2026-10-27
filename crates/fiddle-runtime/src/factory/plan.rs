use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use fiddle_core::{DefinitionDigest, IdentityError, NodeId, ProducerDigest, ProducerProfile};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use super::fan_out::{JoinPolicy, Joined, SlotOutcome, SlotResult};
use super::registry::ContractRequirements;
use super::schema::{self, SchemaError};
use super::sources::FactContents;
use super::validate::{self, PreflightError, Validated};
use crate::agent::account::RequestAccount;

pub const MAX_BOUND: u32 = 1024;

pub const MAX_PLAN_NODES: usize = 4096;

const PURE_STEP: &str = "pure";
const THEN: &str = "then";
const ELSE: &str = "else";

pub trait Payload: Serialize + DeserializeOwned + JsonSchema + Send + 'static {}

impl<T> Payload for T where T: Serialize + DeserializeOwned + JsonSchema + Send + 'static {}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct StepFailure(pub String);

pub trait PureStep: Send + Sync + 'static {
    type Input: Payload;
    type Output: Payload;

    fn requirements(&self) -> ContractRequirements;

    fn producer(&self) -> Option<ProducerProfile> {
        None
    }

    fn run(&self, input: Self::Input) -> Result<Self::Output, StepFailure>;

    fn run_given(
        &self,
        input: Self::Input,
        given: &Given<'_>,
    ) -> Result<Self::Output, StepFailure> {
        match (self.producer(), given.account()) {
            (Some(_), Some(account)) => Err(StepFailure(format!(
                "the agent step declares a producer and does not debit its model requests, so \
                 it does not run under the attempt envelope {}",
                account.envelope()
            ))),
            _ => self.run(input),
        }
    }
}

pub struct Given<'a> {
    node: &'a str,
    declared: &'a [String],
    contents: Option<&'a FactContents>,
    account: Option<&'a RequestAccount>,
}

impl Given<'_> {
    pub fn account(&self) -> Option<&RequestAccount> {
        self.account
    }

    pub fn content(&self, fact: &str) -> Result<&Value, StepFailure> {
        if !self.declared.iter().any(|held| held == fact) {
            return Err(StepFailure(format!(
                "the step at `{}` does not declare the fact `{fact}`, so it cannot read it",
                self.node
            )));
        }
        self.contents
            .and_then(|contents| contents.content(fact))
            .ok_or_else(|| {
                StepFailure(format!(
                    "the step at `{}` declares the fact `{fact}`, and this run holds no bound \
                     content for it",
                    self.node
                ))
            })
    }

    pub fn typed<T: DeserializeOwned>(&self, fact: &str) -> Result<T, StepFailure> {
        serde_json::from_value(self.content(fact)?.clone()).map_err(|error| {
            StepFailure(format!(
                "the content of the fact `{fact}` is not the type the step at `{}` reads: {error}",
                self.node
            ))
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PlanError {
    #[error(
        "`{0}` is not a node segment: write one non-empty segment of lowercase ASCII letters, \
         digits, `_` and `-`, without `/`"
    )]
    MalformedSegment(String),

    #[error(transparent)]
    Identity(#[from] IdentityError),

    #[error(
        "the {construct} at `{path}` declares a bound of 0; a bounded construct runs at least once"
    )]
    ZeroBound {
        construct: &'static str,
        path: String,
    },

    #[error("the {construct} at `{path}` declares a bound of {bound}; the limit is {limit}")]
    BoundAboveLimit {
        construct: &'static str,
        path: String,
        bound: u32,
        limit: u32,
    },

    #[error("the effect `{0}` names its minimum authority more than once")]
    DuplicateAuthority(String),

    #[error("the step at `{path}` failed: {failure}")]
    Step { path: String, failure: StepFailure },

    #[error("the repeat at `{path}` ran all {bound} iterations and its condition did not hold")]
    RepeatExhausted { path: String, bound: u32 },

    #[error("the fan-out at `{path}` received {items} items; its bound is {bound}")]
    FanOutExceeded {
        path: String,
        bound: u32,
        items: usize,
    },

    #[error("the boundary input does not match the declared input type: {0}")]
    BoundaryInput(String),

    #[error("the output does not serialize to its declared schema: {0}")]
    Output(String),

    #[error("the wiring of `{0}` received an instance of another capability type")]
    WiringMismatch(String),

    #[error("the plan would expand to {reached} nodes; the limit is {limit}")]
    PlanTooLarge { limit: usize, reached: usize },

    #[error("the schema cannot be compared: {0}")]
    Schema(#[from] SchemaError),

    #[error("the step at `{path}` declares an {port} schema that cannot be compared: {source}")]
    PortSchema {
        path: String,
        port: &'static str,
        source: SchemaError,
    },

    #[error("preflight refused the plan: {0}")]
    Preflight(#[from] PreflightError),

    #[error("the retained output of `{path}` does not match the declared output type: {reason}")]
    Retained { path: String, reason: String },

    #[error(
        "the join at `{path}` requires {required} accepted lanes, and {accepted} lanes were \
         accepted"
    )]
    JoinNotMet {
        path: String,
        required: u32,
        accepted: u32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Construct {
    Branch { arm: Arm },
    Repeat { iteration: u32, bound: u32 },
    FanOut { lane: u32, bound: u32 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arm {
    Then,
    Else,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Enclosure {
    pub path: NodeId,
    pub construct: Construct,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NodeDescriptor {
    pub path: NodeId,
    pub depends_on: Vec<NodeId>,
    pub within: Vec<Enclosure>,
    pub input_schema: Value,
    pub output_schema: Value,
    pub requirements: ContractRequirements,
    pub definition: DefinitionDigest,
    pub producer: Option<ProducerDigest>,
}

enum Halt {
    Failed(PlanError),
    Paused,
}

impl<E: Into<PlanError>> From<E> for Halt {
    fn from(error: E) -> Halt {
        Halt::Failed(error.into())
    }
}

struct Execution<'a> {
    retained: &'a BTreeMap<NodeId, Value>,
    visited: Vec<NodeId>,
    executed: Vec<NodeId>,
    fresh: Vec<(NodeId, Value)>,
    pause: Option<&'a Pause<'a>>,
    paused: bool,
    account: Option<&'a RequestAccount>,
    fanned: Option<&'a BTreeMap<NodeId, Vec<Value>>>,
    request: Option<FanOutRequest>,
    contents: Option<&'a FactContents>,
}

pub struct FanOutRequest {
    pub at: NodeId,
    pub bound: u32,
    pub policy: JoinPolicy,
    pub lanes: Vec<LaneRequest>,
}

pub struct LaneRequest {
    pub plan: Plan<Value>,
    pub item: Vec<u8>,
}

impl std::fmt::Debug for FanOutRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FanOutRequest")
            .field("at", &self.at)
            .field("bound", &self.bound)
            .field("policy", &self.policy)
            .field("lanes", &self.lanes.len())
            .finish()
    }
}

pub type Pause<'a> = dyn Fn(&[(NodeId, Value)]) -> bool + Sync + 'a;

type Runner<I, O> = Arc<dyn Fn(&mut Execution<'_>, &str, I) -> Result<O, Halt> + Send + Sync>;

type Invocation<T> = Arc<dyn Fn(&mut Execution<'_>) -> Result<T, Halt> + Send + Sync>;

pub struct Flow<I, O> {
    nodes: Vec<NodeDescriptor>,
    exits: Vec<NodeId>,
    run: Runner<I, O>,
}

pub struct FanOut<E, P> {
    segment: String,
    bound: u32,
    lane: Flow<E, P>,
}

pub struct Plan<T> {
    input_schema: Value,
    nodes: Vec<NodeDescriptor>,
    run: Invocation<T>,
}

#[derive(Debug)]
pub struct Ran<T> {
    pub output: T,
    pub executed: Vec<NodeId>,
}

#[derive(Debug)]
pub struct Advanced<T> {
    pub output: Option<T>,
    pub visited: Vec<NodeId>,
    pub executed: Vec<NodeId>,
    pub fresh: Vec<(NodeId, Value)>,
    pub fan_out: Option<FanOutRequest>,
}

pub fn schema_of<T: JsonSchema>() -> Value {
    schemars::schema_for!(T).to_value()
}

pub fn step<S: PureStep>(segment: &str, step: S) -> Result<Flow<S::Input, S::Output>, PlanError> {
    let path = segment_of(segment)?;
    let input_schema = schema_of::<S::Input>();
    let output_schema = schema_of::<S::Output>();
    for (port, schema) in [("input", &input_schema), ("output", &output_schema)] {
        schema::canonical_schema(schema).map_err(|source| PlanError::PortSchema {
            path: segment.to_string(),
            port,
            source,
        })?;
    }
    let requirements = step.requirements();
    let facts = requirements.facts.clone();
    let definition = requirements.definition(PURE_STEP, &input_schema, &output_schema)?;
    let producer = step
        .producer()
        .map(|profile| ProducerDigest::derive(&profile))
        .transpose()?;
    let node = NodeDescriptor {
        path: path.clone(),
        depends_on: Vec::new(),
        within: Vec::new(),
        input_schema,
        output_schema,
        requirements,
        definition,
        producer,
    };
    let produced = producer.is_some();
    let run: Runner<S::Input, S::Output> = Arc::new(move |trace, prefix, input| {
        let path = NodeId::parse(&joined(prefix, path.as_str()))?;
        if let Some(retained) = trace.retained.get(&path) {
            let output =
                serde_json::from_value(retained.clone()).map_err(|error| PlanError::Retained {
                    path: path.as_str().to_string(),
                    reason: error.to_string(),
                })?;
            trace.visited.push(path);
            return Ok(output);
        }
        if trace.paused {
            return Err(Halt::Paused);
        }
        trace.visited.push(path.clone());
        trace.executed.push(path.clone());
        let given = Given {
            node: path.as_str(),
            declared: &facts,
            contents: trace.contents,
            account: trace.account,
        };
        let output = step
            .run_given(input, &given)
            .map_err(|failure| PlanError::Step {
                path: path.as_str().to_string(),
                failure,
            })?;
        let value =
            serde_json::to_value(&output).map_err(|error| PlanError::Output(error.to_string()))?;
        trace.fresh.push((path, value));
        trace.paused = trace
            .pause
            .is_some_and(|pause| produced || pause(&trace.fresh));
        Ok(output)
    });
    Ok(Flow {
        nodes: vec![node],
        exits: vec![NodeId::parse(segment)?],
        run,
    })
}

pub fn branch<I: Payload, O: Payload>(
    segment: &str,
    predicate: fn(&I) -> bool,
    then: Flow<I, O>,
    otherwise: Flow<I, O>,
) -> Result<Flow<I, O>, PlanError> {
    segment_of(segment)?;
    let then_at = joined(segment, THEN);
    let else_at = joined(segment, ELSE);
    sized(then.nodes.len().saturating_add(otherwise.nodes.len()))?;
    let mut nodes = then.nested(segment, &then_at, Construct::Branch { arm: Arm::Then }, &[])?;
    nodes.extend(otherwise.nested(segment, &else_at, Construct::Branch { arm: Arm::Else }, &[])?);
    let mut exits = then.exits_under(&then_at)?;
    exits.extend(otherwise.exits_under(&else_at)?);
    let (when_then, when_else) = (then.run, otherwise.run);
    let run: Runner<I, O> = Arc::new(move |trace, prefix, input| match predicate(&input) {
        true => when_then(trace, &joined(prefix, &then_at), input),
        false => when_else(trace, &joined(prefix, &else_at), input),
    });
    Ok(Flow { nodes, exits, run })
}

pub fn repeat<T: Payload>(
    segment: &str,
    bound: u32,
    body: Flow<T, T>,
    until: fn(&T) -> bool,
) -> Result<Flow<T, T>, PlanError> {
    let bound = bounded("repeat", segment, bound)?;
    sized(body.nodes.len().saturating_mul(bound as usize))?;
    let mut nodes = Vec::new();
    let mut exits = Vec::new();
    let mut previous: Vec<NodeId> = Vec::new();
    for iteration in 0..bound {
        let at = joined(segment, &iteration.to_string());
        let construct = Construct::Repeat { iteration, bound };
        nodes.extend(body.nested(segment, &at, construct, &previous)?);
        previous = body.exits_under(&at)?;
        exits.extend(previous.iter().cloned());
    }
    let segment = segment.to_string();
    let body = body.run;
    let run: Runner<T, T> = Arc::new(move |trace, prefix, mut value| {
        for iteration in 0..bound {
            let at = joined(prefix, &joined(&segment, &iteration.to_string()));
            value = body(trace, &at, value)?;
            if until(&value) {
                return Ok(value);
            }
        }
        Err(Halt::Failed(PlanError::RepeatExhausted {
            path: joined(prefix, &segment),
            bound,
        }))
    });
    Ok(Flow { nodes, exits, run })
}

pub fn fan_out<E: Payload, P: Payload>(
    segment: &str,
    bound: u32,
    lane: Flow<E, P>,
) -> Result<FanOut<E, P>, PlanError> {
    let bound = bounded("fan_out", segment, bound)?;
    Ok(FanOut {
        segment: segment.to_string(),
        bound,
        lane,
    })
}

impl<E: Payload, P: Payload> FanOut<E, P> {
    pub fn bound(&self) -> u32 {
        self.bound
    }

    pub fn segment(&self) -> &str {
        &self.segment
    }

    pub fn slot(&self, index: u32) -> Result<NodeId, PlanError> {
        self.within(index)?;
        Ok(NodeId::parse(&joined(&self.segment, &index.to_string()))?)
    }

    pub fn lane(&self, index: u32, item: E) -> Result<Plan<P>, PlanError> {
        let at = self.slot(index)?.as_str().to_string();
        let nodes = self.lane.relocated(&at)?;
        let run = Arc::clone(&self.lane.run);
        Ok(Plan::rooted(
            item,
            nodes,
            Arc::new(move |trace, _, input| run(trace, &at, input)),
        ))
    }

    fn within(&self, index: u32) -> Result<(), PlanError> {
        match index < self.bound {
            true => Ok(()),
            false => Err(PlanError::FanOutExceeded {
                path: self.segment.clone(),
                bound: self.bound,
                items: (index as usize).saturating_add(1),
            }),
        }
    }

    pub fn join<S>(self, segment: &str, step: S) -> Result<Flow<Vec<E>, S::Output>, PlanError>
    where
        S: PureStep<Input = Vec<P>>,
    {
        self.joined(segment, None, step)
    }

    pub fn join_with<S>(
        self,
        segment: &str,
        policy: JoinPolicy,
        step: S,
    ) -> Result<Flow<Vec<E>, S::Output>, PlanError>
    where
        S: PureStep<Input = Vec<P>>,
    {
        self.joined(segment, Some(policy), step)
    }

    fn joined<S>(
        self,
        segment: &str,
        declared: Option<JoinPolicy>,
        step: S,
    ) -> Result<Flow<Vec<E>, S::Output>, PlanError>
    where
        S: PureStep<Input = Vec<P>>,
    {
        let FanOut {
            segment: lanes_at,
            bound,
            lane,
        } = self;
        let joiner = self::step(segment, step)?;
        sized(
            lane.nodes
                .len()
                .saturating_mul(bound as usize)
                .saturating_add(joiner.nodes.len()),
        )?;
        let mut nodes = Vec::new();
        let mut lane_exits = Vec::new();
        for index in 0..bound {
            let at = joined(&lanes_at, &index.to_string());
            let construct = Construct::FanOut { lane: index, bound };
            nodes.extend(lane.nested(&lanes_at, &at, construct, &[])?);
            lane_exits.extend(lane.exits_under(&at)?);
        }
        nodes.extend(
            joiner
                .nodes
                .into_iter()
                .map(|node| entered(node, &lane_exits)),
        );
        let lane_nodes = lane.nodes;
        let (lane, join) = (lane.run, joiner.run);
        let run: Runner<Vec<E>, S::Output> = Arc::new(move |trace, prefix, items: Vec<E>| {
            let at = joined(prefix, &lanes_at);
            if items.len() > bound as usize {
                return Err(Halt::Failed(PlanError::FanOutExceeded {
                    path: at,
                    bound,
                    items: items.len(),
                }));
            }
            let count = u32::try_from(items.len()).unwrap_or(u32::MAX);
            if let Some(fanned) = trace.fanned.filter(|_| count > 0) {
                let path = NodeId::parse(&at)?;
                if let Some(selected) = fanned.get(&path) {
                    let outputs = selected
                        .iter()
                        .map(|value| {
                            serde_json::from_value(value.clone()).map_err(|error| {
                                PlanError::Retained {
                                    path: at.clone(),
                                    reason: error.to_string(),
                                }
                            })
                        })
                        .collect::<Result<Vec<P>, PlanError>>()?;
                    return join(trace, prefix, outputs);
                }
                if trace.paused {
                    return Err(Halt::Paused);
                }
                let mut lanes = Vec::with_capacity(items.len());
                for (index, item) in items.into_iter().enumerate() {
                    let slot = joined(&at, &index.to_string());
                    let encoded = serde_json::to_vec(&item)
                        .map_err(|error| PlanError::BoundaryInput(error.to_string()))?;
                    let run = Arc::clone(&lane);
                    let nodes = relocate(&lane_nodes, &slot)?;
                    let runner: Runner<E, P> =
                        Arc::new(move |trace, _, input| run(trace, &slot, input));
                    lanes.push(LaneRequest {
                        plan: Plan::rooted(item, nodes, runner).erase(),
                        item: encoded,
                    });
                }
                trace.request = Some(FanOutRequest {
                    at: path,
                    bound,
                    policy: declared.unwrap_or_else(|| JoinPolicy::every(count)),
                    lanes,
                });
                return Err(Halt::Paused);
            }
            let Some(policy) = declared else {
                let mut outputs = Vec::with_capacity(items.len());
                for (index, item) in items.into_iter().enumerate() {
                    outputs.push(lane(trace, &joined(&at, &index.to_string()), item)?);
                }
                return join(trace, prefix, outputs);
            };
            let mut slots = Vec::with_capacity(items.len());
            for (index, item) in items.into_iter().enumerate() {
                let slot = joined(&at, &index.to_string());
                let outcome = match lane(trace, &slot, item) {
                    Ok(output) => SlotOutcome::Accepted(output),
                    Err(Halt::Failed(failure @ PlanError::Step { .. })) => SlotOutcome::Rejected {
                        reason: failure.to_string(),
                    },
                    Err(halt) => return Err(halt),
                };
                slots.push(SlotResult {
                    slot: NodeId::parse(&slot)?,
                    outcome,
                });
            }
            match policy.settle(slots) {
                Joined::Passed { selected } => join(
                    trace,
                    prefix,
                    selected.into_iter().map(|(_, output)| output).collect(),
                ),
                Joined::Suspended {
                    required, accepted, ..
                }
                | Joined::Unreachable {
                    required, accepted, ..
                } => Err(Halt::Failed(PlanError::JoinNotMet {
                    path: at,
                    required,
                    accepted,
                })),
            }
        });
        Ok(Flow {
            nodes,
            exits: joiner.exits,
            run,
        })
    }
}

impl<I: Payload, O: Payload> Flow<I, O> {
    pub fn sequence<P: Payload>(self, next: Flow<O, P>) -> Result<Flow<I, P>, PlanError> {
        sized(self.nodes.len().saturating_add(next.nodes.len()))?;
        let mut nodes = self.nodes;
        nodes.extend(
            next.nodes
                .into_iter()
                .map(|node| entered(node, &self.exits)),
        );
        let (first, second) = (self.run, next.run);
        let run: Runner<I, P> = Arc::new(move |trace, prefix, input| {
            let middle = first(trace, prefix, input)?;
            second(trace, prefix, middle)
        });
        Ok(Flow {
            nodes,
            exits: next.exits,
            run,
        })
    }

    pub fn then<S: PureStep<Input = O>>(
        self,
        segment: &str,
        step: S,
    ) -> Result<Flow<I, S::Output>, PlanError> {
        self.sequence(self::step(segment, step)?)
    }

    pub fn nodes(&self) -> &[NodeDescriptor] {
        &self.nodes
    }

    fn nested(
        &self,
        enclosing: &str,
        at: &str,
        construct: Construct,
        entry: &[NodeId],
    ) -> Result<Vec<NodeDescriptor>, PlanError> {
        let enclosure = Enclosure {
            path: NodeId::parse(enclosing)?,
            construct,
        };
        self.nodes
            .iter()
            .map(|node| {
                let mut within = vec![enclosure.clone()];
                for inner in &node.within {
                    within.push(Enclosure {
                        path: under(at, &inner.path)?,
                        construct: inner.construct,
                    });
                }
                let depends_on = match node.depends_on.is_empty() {
                    true => entry.to_vec(),
                    false => node
                        .depends_on
                        .iter()
                        .map(|dependency| under(at, dependency))
                        .collect::<Result<_, _>>()?,
                };
                Ok(NodeDescriptor {
                    path: under(at, &node.path)?,
                    depends_on,
                    within,
                    ..node.clone()
                })
            })
            .collect()
    }

    fn relocated(&self, at: &str) -> Result<Vec<NodeDescriptor>, PlanError> {
        relocate(&self.nodes, at)
    }

    fn exits_under(&self, at: &str) -> Result<Vec<NodeId>, PlanError> {
        self.exits.iter().map(|exit| under(at, exit)).collect()
    }
}

fn relocate(nodes: &[NodeDescriptor], at: &str) -> Result<Vec<NodeDescriptor>, PlanError> {
    nodes
        .iter()
        .map(|node| {
            Ok(NodeDescriptor {
                path: under(at, &node.path)?,
                depends_on: node
                    .depends_on
                    .iter()
                    .map(|dependency| under(at, dependency))
                    .collect::<Result<_, _>>()?,
                within: node
                    .within
                    .iter()
                    .map(|inner| {
                        Ok(Enclosure {
                            path: under(at, &inner.path)?,
                            construct: inner.construct,
                        })
                    })
                    .collect::<Result<_, PlanError>>()?,
                ..node.clone()
            })
        })
        .collect()
}

impl<T: Payload> Plan<T> {
    pub fn new<I: Payload>(input: I, flow: Flow<I, T>) -> Plan<T> {
        Plan::rooted(input, flow.nodes, flow.run)
    }

    fn rooted<I: Payload>(input: I, nodes: Vec<NodeDescriptor>, run: Runner<I, T>) -> Plan<T> {
        let input = serde_json::to_value(input).map_err(|error| error.to_string());
        Plan {
            input_schema: schema_of::<I>(),
            nodes,
            run: Arc::new(move |trace| {
                let input = input.clone().map_err(PlanError::BoundaryInput)?;
                let input: I = serde_json::from_value(input)
                    .map_err(|error| PlanError::BoundaryInput(error.to_string()))?;
                run(trace, "", input)
            }),
        }
    }

    pub fn nodes(&self) -> &[NodeDescriptor] {
        &self.nodes
    }

    pub fn input_schema(&self) -> &Value {
        &self.input_schema
    }

    pub fn preflight(&self, facts: &BTreeSet<String>) -> Result<Validated, PreflightError> {
        validate::preflight(&self.input_schema, &self.nodes, facts)
    }

    pub fn run(&self) -> Result<Ran<T>, PlanError> {
        let retained = BTreeMap::new();
        let advanced = self.execute(&retained, None, None, None, None)?;
        match advanced.output {
            Some(output) => Ok(Ran {
                output,
                executed: advanced.executed,
            }),
            None => unreachable!("a plan that never pauses always finishes or fails"),
        }
    }

    pub fn run_reading(&self, contents: &FactContents) -> Result<Ran<T>, PlanError> {
        let retained = BTreeMap::new();
        let advanced = self.execute(&retained, None, None, None, Some(contents))?;
        match advanced.output {
            Some(output) => Ok(Ran {
                output,
                executed: advanced.executed,
            }),
            None => unreachable!("a plan that never pauses always finishes or fails"),
        }
    }

    pub fn advance(
        &self,
        retained: &BTreeMap<NodeId, Value>,
        pause: &Pause<'_>,
    ) -> Result<Advanced<T>, PlanError> {
        self.execute(retained, Some(pause), None, None, None)
    }

    pub fn advance_within(
        &self,
        retained: &BTreeMap<NodeId, Value>,
        pause: &Pause<'_>,
        account: Option<&RequestAccount>,
    ) -> Result<Advanced<T>, PlanError> {
        self.execute(retained, Some(pause), account, None, None)
    }

    pub fn advance_fanning(
        &self,
        retained: &BTreeMap<NodeId, Value>,
        pause: &Pause<'_>,
        account: Option<&RequestAccount>,
        fanned: &BTreeMap<NodeId, Vec<Value>>,
    ) -> Result<Advanced<T>, PlanError> {
        self.execute(retained, Some(pause), account, Some(fanned), None)
    }

    pub fn advance_reading(
        &self,
        retained: &BTreeMap<NodeId, Value>,
        pause: &Pause<'_>,
        account: Option<&RequestAccount>,
        fanned: Option<&BTreeMap<NodeId, Vec<Value>>>,
        contents: &FactContents,
    ) -> Result<Advanced<T>, PlanError> {
        self.execute(retained, Some(pause), account, fanned, Some(contents))
    }

    fn execute(
        &self,
        retained: &BTreeMap<NodeId, Value>,
        pause: Option<&Pause<'_>>,
        account: Option<&RequestAccount>,
        fanned: Option<&BTreeMap<NodeId, Vec<Value>>>,
        contents: Option<&FactContents>,
    ) -> Result<Advanced<T>, PlanError> {
        validate::structure(&self.input_schema, &self.nodes)?;
        let mut trace = Execution {
            retained,
            visited: Vec::new(),
            executed: Vec::new(),
            fresh: Vec::new(),
            pause,
            paused: false,
            account,
            fanned,
            request: None,
            contents,
        };
        let output = match (self.run)(&mut trace) {
            Ok(output) => Some(output),
            Err(Halt::Paused) => None,
            Err(Halt::Failed(error)) => return Err(error),
        };
        Ok(Advanced {
            output,
            visited: trace.visited,
            executed: trace.executed,
            fresh: trace.fresh,
            fan_out: trace.request,
        })
    }

    pub fn erase(self) -> Plan<Value> {
        let run = self.run;
        Plan {
            input_schema: self.input_schema,
            nodes: self.nodes,
            run: Arc::new(move |trace| {
                let output = run(trace)?;
                serde_json::to_value(output)
                    .map_err(|error| Halt::Failed(PlanError::Output(error.to_string())))
            }),
        }
    }
}

fn segment_of(segment: &str) -> Result<NodeId, PlanError> {
    match segment.contains('/') {
        true => Err(PlanError::MalformedSegment(segment.to_string())),
        false => {
            NodeId::parse(segment).map_err(|_| PlanError::MalformedSegment(segment.to_string()))
        }
    }
}

fn sized(count: usize) -> Result<usize, PlanError> {
    match count > MAX_PLAN_NODES {
        true => Err(PlanError::PlanTooLarge {
            limit: MAX_PLAN_NODES,
            reached: count,
        }),
        false => Ok(count),
    }
}

fn bounded(construct: &'static str, segment: &str, bound: u32) -> Result<u32, PlanError> {
    segment_of(segment)?;
    match bound {
        0 => Err(PlanError::ZeroBound {
            construct,
            path: segment.to_string(),
        }),
        bound if bound > MAX_BOUND => Err(PlanError::BoundAboveLimit {
            construct,
            path: segment.to_string(),
            bound,
            limit: MAX_BOUND,
        }),
        bound => Ok(bound),
    }
}

fn joined(prefix: &str, rest: &str) -> String {
    match prefix.is_empty() {
        true => rest.to_string(),
        false => format!("{prefix}/{rest}"),
    }
}

fn under(at: &str, path: &NodeId) -> Result<NodeId, PlanError> {
    Ok(NodeId::parse(&joined(at, path.as_str()))?)
}

fn entered(node: NodeDescriptor, entry: &[NodeId]) -> NodeDescriptor {
    match node.depends_on.is_empty() {
        true => NodeDescriptor {
            depends_on: entry.to_vec(),
            ..node
        },
        false => node,
    }
}
