use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use fiddle_core::{
    DefinitionDigest, Digest, EffectName, FactBinding, GenerationId, IdentityError, NodeId,
    NodeKey, ProducerDigest, ProducerProfile, RequestKey,
};
use serde_json::Value;

use super::artifact::{
    artifact_digest, ArtifactKind, ArtifactRef, ObjectReader, ObjectWriter, RepositoryUnavailable,
    ResolvedArtifact, WriteError,
};
use super::evaluation::{
    self, accept, AcceptanceError, AcceptanceWorker, EvaluationBinding, Oracle, Request,
    SemanticReviewer, Validator, Verdict,
};
use super::git_record::StoreError;
use super::plan::{NodeDescriptor, Plan, PlanError};
use super::record::{OutputBinding, RecordHead, WorkRecord, RECORD_SCHEMA};
use super::record_authority::{RecordAuthority, RecordScope, RecordUpdateError};
use super::registry::CapabilityDescriptor;
use super::retain::{retain, supersede, RetainError, Retention};
use super::reuse::{assess, ArtifactChecks, Assessment, Current, Reuse, ReuseError};
use crate::effect::{
    DynEffect, EffectContext, EffectError, EffectTrace, ErasedReceipt, Executor, ReadRetry,
    StepParams,
};

const INPUT_DIGEST: &str = "factory.input";
const ABSENT: &str = "absent";
const EVALUATION_INPUT: &str = "factory.evaluation.input";
const TAIL_DEFINITION: &str = "factory.tail";
const TAIL_INPUT: &str = "factory.tail.input";
const OUTPUT_FILE: &str = "output.json";
const ACCEPTANCE: &str = "acceptance";
const CONTROLLER: &str = "controller";
const NOTHING: &str = "none";
const ACCEPTED: &str = "accepted";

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
}

pub type BuildEffect =
    dyn Fn(&Delivered<'_>) -> Result<Box<dyn DynEffect>, EffectError> + Send + Sync;

pub struct TailStep<'a> {
    pub segment: &'a str,
    pub kind: EffectName,
    pub delivery: DeliveryClass,
    pub effect: &'a BuildEffect,
}

pub struct Tail<'a> {
    pub context: &'a EffectContext,
    pub trace: &'a dyn EffectTrace,
    pub steps: &'a [TailStep<'a>],
}

pub struct Acceptance<'a> {
    pub oracle: &'a Oracle,
    pub validator: &'a Validator,
    pub worker: &'a dyn AcceptanceWorker,
    pub reviewer: &'a dyn SemanticReviewer,
}

pub struct Work<'a> {
    pub descriptor: &'a CapabilityDescriptor,
    pub plan: Plan<Value>,
    pub input: &'a Value,
    pub request: RequestKey,
    pub facts: &'a [FactBinding],
    pub acceptance: Option<Acceptance<'a>>,
    pub tail: Option<Tail<'a>>,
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
        "the tail step `{segment}` declares {} delivery; this runner dispatches only \
         convergent effects until effect claims exist",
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
         effect claims, and this runner does not honour them yet"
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
    Rejected(String),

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
}

struct Reached {
    terminal: NodeId,
    output: Value,
    candidate: ArtifactRef,
}

struct Session<'a, 'b> {
    authority: &'a RecordAuthority,
    scope: &'a RecordScope<'b>,
    reader: ObjectReader,
    writer: ObjectWriter,
    held: Option<String>,
    head: Option<RecordHead>,
    producer: ProducerDigest,
    facts: &'a [FactBinding],
    generation: GenerationId,
}

impl Session<'_, '_> {
    fn outputs(&self) -> &[OutputBinding] {
        self.head
            .as_ref()
            .map_or(&[][..], |head| head.record.outputs.as_slice())
    }

    fn intact(&self, key: &NodeKey) -> Option<&OutputBinding> {
        self.outputs()
            .iter()
            .find(|output| output.key == *key)
            .filter(|output| self.reader.accept(output).is_ok())
    }

    async fn keep(&mut self, bindings: &[OutputBinding]) -> Result<(), RunError> {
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
        let retention = match (&self.head, superseded.is_empty()) {
            (Some(head), false) => {
                supersede(self.authority, self.scope, head, &superseded, bindings).await?
            }
            _ => retain(self.authority, self.scope, self.head.as_ref(), bindings).await?,
        };
        match retention {
            Retention::Retained(_) => {
                self.head = self.authority.read(self.scope.cancel).await?;
                Ok(())
            }
            Retention::Conflict { current } => Err(RunError::Moved {
                held: self.held.clone(),
                current,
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
    let nodes = work.plan.nodes().to_vec();
    supported(&work, &nodes)?;
    unobserved(&work, &nodes)?;
    let head = authority.read(scope.cancel).await?;
    let held = head.as_ref().map(|head| head.revision.clone());
    let current = head
        .as_ref()
        .map(|head| head.record.clone())
        .unwrap_or_else(|| WorkRecord {
            schema: RECORD_SCHEMA.to_string(),
            work: authority.work().clone(),
            generations: vec![],
            outputs: vec![],
            leases: vec![],
            reservations: vec![],
            claims: vec![],
        });
    admitted(&current)?;
    authority
        .authorize(scope, held.as_deref(), &current)
        .await?;
    let generation = GenerationId::of(&work.request);
    let mut session = Session {
        authority,
        scope,
        reader: ObjectReader::new(repository)?,
        writer: ObjectWriter::new(repository)?,
        held,
        head,
        producer: controller(work.descriptor)?,
        facts: work.facts,
        generation,
    };
    let boundary = work.input.to_string();
    let mut executed: Vec<NodeId> = Vec::new();
    let mut finished = None;
    for _ in 0..=nodes.len() {
        let outputs = session.outputs().to_vec();
        let keys = keyed(&nodes, generation, &boundary, &outputs, &[])?;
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
        let assessment = assess(&work.plan, &observed, &outputs, &checks)?;
        if !assessment.permits_mutation() {
            return Err(blocked(&assessment));
        }
        let retained = hydrated(&session, &keys, assessment.nodes())?;
        let changes = |fresh: &[(NodeId, Value)]| {
            changes_the_record(&nodes, generation, &boundary, &outputs, fresh)
        };
        let advanced = work
            .plan
            .advance(&retained, &changes)
            .map_err(RunError::Step)?;
        executed.extend(advanced.executed.iter().cloned());
        let keys = keyed(&nodes, generation, &boundary, &outputs, &advanced.fresh)?;
        let mut bindings = Vec::with_capacity(advanced.fresh.len());
        for (node, value) in &advanced.fresh {
            let descriptor = nodes
                .iter()
                .find(|descriptor| descriptor.path == *node)
                .ok_or_else(|| RunError::Untraced(node.as_str().to_string()))?;
            bindings.push(bound(
                &session,
                work.descriptor,
                descriptor,
                &keys[node],
                value,
            )?);
        }
        if !bindings.is_empty() {
            session.keep(&bindings).await?;
        }
        if let Some(output) = advanced.output {
            finished = Some((output, advanced.visited));
            break;
        }
    }
    let Some((output, visited)) = finished else {
        return Err(RunError::Unbounded(nodes.len() + 1));
    };
    let terminal = visited.last().cloned().ok_or(RunError::Empty)?;
    let keys = keyed(&nodes, generation, &boundary, session.outputs(), &[])?;
    let outputs: Vec<OutputBinding> = visited
        .iter()
        .filter_map(|node| session.intact(&keys[node]).cloned())
        .collect();
    let reused = visited
        .iter()
        .filter(|node| !executed.contains(node))
        .cloned()
        .collect();
    let candidate = session
        .intact(&keys[&terminal])
        .and_then(|binding| {
            binding
                .artifacts
                .iter()
                .find(|artifact| artifact.kind == ArtifactKind::Candidate)
                .cloned()
        })
        .ok_or_else(|| RunError::Hydrate {
            node: terminal.as_str().to_string(),
            reason: "the record holds no candidate for it".to_string(),
        })?;

    let reached = Reached {
        terminal,
        output,
        candidate,
    };
    let (evaluation, accepted) = match &work.acceptance {
        None => (None, None),
        Some(acceptance) => {
            let (stage, binding) = evaluated(
                &mut session,
                repository,
                &reached,
                &work.request,
                acceptance,
            )
            .await?;
            (Some(stage), Some(binding))
        }
    };
    let mut effects = Vec::new();
    if let Some(tail) = &work.tail {
        for step in tail.steps {
            effects.push(delivered(&mut session, tail, step, &reached, accepted.as_ref()).await?);
        }
    }
    let revision = session
        .head
        .as_ref()
        .map(|head| head.revision.clone())
        .ok_or(RunError::Empty)?;
    Ok(Ran {
        revision,
        generation,
        executed,
        reused,
        outputs,
        evaluation,
        effects,
    })
}

fn supported(work: &Work<'_>, nodes: &[NodeDescriptor]) -> Result<(), RunError> {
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
    for step in work.tail.iter().flat_map(|tail| tail.steps) {
        let legal = !step.segment.contains('/') && NodeId::parse(step.segment).is_ok();
        if !legal || !segments.insert(step.segment) {
            return Err(RunError::Segment(step.segment.to_string()));
        }
        if step.delivery != DeliveryClass::Convergent {
            return Err(RunError::Delivery {
                segment: step.segment.to_string(),
                delivery: step.delivery,
            });
        }
        let declared = work
            .descriptor
            .requirements
            .authority
            .iter()
            .chain(nodes.iter().flat_map(|node| &node.requirements.authority))
            .any(|entry| entry.effect == step.kind);
        if !declared {
            return Err(RunError::Undeclared {
                segment: step.segment.to_string(),
                effect: step.kind.clone(),
            });
        }
    }
    Ok(())
}

fn admitted(record: &WorkRecord) -> Result<(), RunError> {
    match record.leases.is_empty() && record.reservations.is_empty() && record.claims.is_empty() {
        true => Ok(()),
        false => Err(RunError::Admission {
            leases: record.leases.len(),
            reservations: record.reservations.len(),
            claims: record.claims.len(),
        }),
    }
}

fn controller(descriptor: &CapabilityDescriptor) -> Result<ProducerDigest, IdentityError> {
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

fn keyed(
    nodes: &[NodeDescriptor],
    generation: GenerationId,
    boundary: &str,
    outputs: &[OutputBinding],
    fresh: &[(NodeId, Value)],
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
                    None => json_under(outputs, &keys[dependency]).map(|json| json.digest),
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
) -> bool {
    let Some((node, value)) = fresh.last() else {
        return false;
    };
    let Ok(keys) = keyed(nodes, generation, boundary, outputs, fresh) else {
        return true;
    };
    let Ok(bytes) = serde_json::to_vec(value) else {
        return true;
    };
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
) -> Result<BTreeMap<NodeId, Value>, RunError> {
    let mut retained = BTreeMap::new();
    for (node, reuse) in assessed {
        if *reuse != Reuse::Valid {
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
    let output = serde_json::to_vec(value)
        .map_err(|error| RunError::Unserializable("output", error.to_string()))?;
    let facts: Vec<FactBinding> = session
        .facts
        .iter()
        .filter(|fact| node.requirements.facts.contains(&fact.source))
        .cloned()
        .collect();
    let json = session.writer.blob(ArtifactKind::Json, &output)?;
    let evidence = session.evidence(&serde_json::json!({
        "capability": capability.id.0,
        "node": node.path,
        "acceptance": node.requirements.acceptance,
        "output": json.digest,
        "facts": facts,
    }))?;
    let candidate = session.writer.candidate(
        &[(OUTPUT_FILE, &json)],
        &format!(
            "fiddle candidate {} {}",
            session.generation.0,
            node.path.as_str()
        ),
    )?;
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
    request: &RequestKey,
    acceptance: &Acceptance<'_>,
) -> Result<(Stage, Digest), RunError> {
    let candidate = &reached.candidate;
    let node = stage(&reached.terminal, ACCEPTANCE)?;
    let expected = evaluation_key(
        session.generation,
        &node,
        &EvaluationBinding {
            candidate: candidate.clone(),
            requirements: request.0,
            rules: evaluation::rules(repository, acceptance.oracle)?,
            validator: acceptance.validator.digest()?,
            environment: acceptance.worker.environment(&acceptance.validator.checks),
        },
    );
    if let Some(binding) = session.intact(&expected) {
        match verdict(&session.reader, binding) {
            Some(verdict) if verdict == ACCEPTED => {
                return Ok((Stage { node, reused: true }, binding.id()))
            }
            Some(verdict) => return Err(RunError::Rejected(verdict.to_string())),
            None => {}
        }
    }
    let evaluated = accept(
        &Request {
            repository,
            candidate,
            requirements: request,
            oracle: acceptance.oracle,
            validator: acceptance.validator,
        },
        acceptance.worker,
        acceptance.reviewer,
    )
    .await?;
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
    session.keep(&[binding]).await?;
    if evaluated.verdict != Verdict::Accepted {
        let verdict = serde_json::to_value(&evaluated.verdict)
            .map_err(|error| RunError::Unserializable("verdict", error.to_string()))?;
        return Err(RunError::Rejected(verdict.to_string()));
    }
    Ok((
        Stage {
            node,
            reused: false,
        },
        id,
    ))
}

fn verdict(reader: &ObjectReader, binding: &OutputBinding) -> Option<Value> {
    binding
        .artifacts
        .iter()
        .filter(|artifact| artifact.kind == ArtifactKind::Evidence)
        .find_map(|artifact| match reader.resolve(artifact) {
            Ok(ResolvedArtifact::Evidence(bytes)) => serde_json::from_slice::<Value>(&bytes)
                .ok()
                .map(|evidence| evidence["verdict"].clone())
                .filter(|verdict| !verdict.is_null()),
            _ => None,
        })
}

async fn delivered(
    session: &mut Session<'_, '_>,
    tail: &Tail<'_>,
    step: &TailStep<'_>,
    reached: &Reached,
    evaluation: Option<&Digest>,
) -> Result<Stage, RunError> {
    let Reached {
        terminal,
        output,
        candidate,
    } = reached;
    let segment = step.segment.to_string();
    let node = stage(terminal, step.segment)?;
    let effect =
        (step.effect)(&Delivered { output, candidate }).map_err(|source| RunError::Effect {
            segment: segment.clone(),
            source,
        })?;
    let kind = effect.kind();
    if kind != step.kind {
        return Err(RunError::Diverged {
            segment,
            declared: step.kind.clone(),
            built: kind,
        });
    }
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
                kind.as_str().as_bytes(),
                step.delivery.as_str().as_bytes(),
            ],
        )),
        input: Digest::of_fields(TAIL_INPUT, &fields),
    };
    if session.intact(&key).is_some() {
        return Ok(Stage { node, reused: true });
    }
    let executor = Executor::new(
        session.scope.capability,
        session.scope.project.to_string(),
        session.scope.invocation_ref.to_string(),
        session.scope.deployment,
        tail.context,
        tail.trace,
        ReadRetry::none(),
    );
    let receipt: ErasedReceipt = effect
        .run(
            &executor,
            &StepParams::for_capability(session.scope.capability),
        )
        .await
        .map_err(|source| RunError::Effect {
            segment: segment.clone(),
            source,
        })?;
    let evidence = session.evidence(
        &serde_json::to_value(&receipt)
            .map_err(|error| RunError::Unserializable("receipt", error.to_string()))?,
    )?;
    let binding = OutputBinding {
        key,
        producer: session.producer,
        facts: vec![],
        artifacts: vec![candidate.clone(), evidence],
        evidence: vec![],
    };
    session.keep(&[binding]).await?;
    Ok(Stage {
        node,
        reused: false,
    })
}
