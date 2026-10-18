use std::path::Path;

use fiddle_core::{
    Digest, FactBinding, GenerationId, IdentityError, NodeId, NodeKey, ProducerDigest,
    ProducerProfile,
};
use serde_json::Value;

use super::artifact::{ArtifactKind, ObjectWriter, RepositoryUnavailable, WriteError};
use super::git_record::StoreError;
use super::plan::{NodeDescriptor, Plan, PlanError};
use super::record::{OutputBinding, WorkRecord, RECORD_SCHEMA};
use super::record_authority::{RecordAuthority, RecordScope, RecordUpdateError};
use super::registry::CapabilityDescriptor;
use super::retain::{retain, RetainError, Retention};

const INPUT_DIGEST: &str = "factory.input";
const OUTPUT_FILE: &str = "output.json";
const DETERMINISTIC: &str = "deterministic";
const NOTHING: &str = "none";

pub struct Deterministic<'a> {
    pub descriptor: &'a CapabilityDescriptor,
    pub plan: Plan<Value>,
    pub input: &'a Value,
    pub generation: GenerationId,
    pub facts: &'a [FactBinding],
}

#[derive(Debug)]
pub struct Ran {
    pub revision: String,
    pub executed: Vec<NodeId>,
    pub outputs: Vec<OutputBinding>,
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error(
        "this route runs only deterministic steps, and the step at `{0}` is produced by an agent, \
         which needs budget and worker preflight"
    )]
    Unsupported(String),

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

    #[error("the {0} does not serialize: {1}")]
    Unserializable(&'static str, String),

    #[error(transparent)]
    Repository(#[from] RepositoryUnavailable),

    #[error(transparent)]
    Write(#[from] WriteError),

    #[error(transparent)]
    Identity(#[from] IdentityError),
}

pub async fn run_deterministic(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    repository: &Path,
    work: Deterministic<'_>,
) -> Result<Ran, RunError> {
    let nodes = work.plan.nodes().to_vec();
    if let Some(node) = nodes.iter().find(|node| node.producer.is_some()) {
        return Err(RunError::Unsupported(node.path.as_str().to_string()));
    }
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
    authority
        .authorize(scope, held.as_deref(), &current)
        .await?;
    let (binding, executed) = execute(repository, work, &nodes)?;
    match retain(authority, scope, head.as_ref(), &[binding]).await? {
        Retention::Retained(retained) => Ok(Ran {
            revision: retained.revision().to_string(),
            executed,
            outputs: retained.outputs().to_vec(),
        }),
        Retention::Conflict { current } => Err(RunError::Moved { held, current }),
    }
}

fn execute(
    repository: &Path,
    work: Deterministic<'_>,
    nodes: &[NodeDescriptor],
) -> Result<(OutputBinding, Vec<NodeId>), RunError> {
    let Deterministic {
        descriptor,
        plan,
        input,
        generation,
        facts,
    } = work;
    let ran = plan.run().map_err(RunError::Step)?;
    let terminal = ran.executed.last().cloned().ok_or(RunError::Empty)?;
    let definition = nodes
        .iter()
        .find(|node| node.path == terminal)
        .map(|node| node.definition)
        .ok_or_else(|| RunError::Untraced(terminal.as_str().to_string()))?;
    let writer = ObjectWriter::new(repository)?;
    let output = serde_json::to_vec(&ran.output)
        .map_err(|error| RunError::Unserializable("output", error.to_string()))?;
    let json = writer.blob(ArtifactKind::Json, &output)?;
    let evidence = serde_json::json!({
        "capability": descriptor.id.0,
        "acceptance": descriptor.requirements.acceptance,
        "executed": ran.executed,
        "output": json.digest,
        "facts": facts,
    });
    let evidence = serde_json::to_vec(&evidence)
        .map_err(|error| RunError::Unserializable("evidence", error.to_string()))?;
    let evidence = writer.blob(ArtifactKind::Evidence, &evidence)?;
    let candidate = writer.candidate(
        &[(OUTPUT_FILE, &json)],
        &format!("fiddle candidate {}", generation.0),
    )?;
    let producer = ProducerDigest::derive(&ProducerProfile {
        model: DETERMINISTIC.to_string(),
        reasoning: NOTHING.to_string(),
        prompt: descriptor.id.0.to_string(),
        tools: vec![],
        guides: vec![],
        context_policy: NOTHING.to_string(),
        feedback: NOTHING.to_string(),
    })?;
    let binding = OutputBinding {
        key: NodeKey {
            generation,
            node: terminal,
            definition,
            input: Digest::of_fields(INPUT_DIGEST, &[input.to_string().as_bytes()]),
        },
        producer,
        facts: facts.to_vec(),
        artifacts: vec![candidate, json, evidence],
        evidence: vec![],
    };
    Ok((binding, ran.executed))
}
