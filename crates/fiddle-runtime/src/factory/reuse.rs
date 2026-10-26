use std::collections::{BTreeMap, BTreeSet, HashMap};

use fiddle_core::{Digest, FactBinding, GenerationId, NodeId, NodeKey, ProducerDigest};

use super::artifact::{ArtifactError, ArtifactRef, ObjectReader};
use super::plan::{NodeDescriptor, Payload, Plan};
use super::record::OutputBinding;
use super::validate::{self, PreflightError};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reuse {
    Valid,
    Invalid { reasons: Vec<String> },
    Unavailable { sources: Vec<String> },
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum ReuseError {
    #[error("the plan cannot be assessed: {0}")]
    Plan(#[from] PreflightError),

    #[error("the node `{0}` has no current semantic input digest")]
    MissingInput(String),

    #[error("the fact `{0}` is observed more than once")]
    DuplicateFact(String),

    #[error("the current {entry} name the node `{node}`, which the plan does not hold")]
    UnknownNode { entry: &'static str, node: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Current {
    pub generation: GenerationId,
    pub inputs: BTreeMap<NodeId, Digest>,
    pub facts: Vec<FactBinding>,
    pub producers: BTreeMap<NodeId, ProducerDigest>,
}

#[derive(Clone, Default)]
pub struct ArtifactChecks(HashMap<ArtifactRef, Check>);

#[derive(Clone)]
struct Check {
    nodes: BTreeSet<NodeId>,
    outcome: Result<(), ArtifactError>,
}

impl ArtifactChecks {
    pub fn inspect(reader: &ObjectReader, outputs: &[OutputBinding]) -> ArtifactChecks {
        let mut checked: HashMap<ArtifactRef, Check> = HashMap::new();
        for output in outputs {
            for artifact in &output.artifacts {
                let check = checked.entry(artifact.clone()).or_insert_with(|| Check {
                    nodes: BTreeSet::new(),
                    outcome: reader.resolve(artifact).map(|_| ()),
                });
                check.nodes.insert(output.key.node.clone());
            }
        }
        ArtifactChecks(checked)
    }

    fn outcome(&self, artifact: &ArtifactRef) -> Option<&Result<(), ArtifactError>> {
        self.0.get(artifact).map(|check| &check.outcome)
    }
}

impl std::fmt::Debug for ArtifactChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut lines = BTreeSet::new();
        for (artifact, check) in &self.0 {
            let state = match &check.outcome {
                Ok(()) => "intact",
                Err(error) => error.state(),
            };
            for node in &check.nodes {
                lines.insert(format!(
                    "{} {} of node `{}`: {state}",
                    artifact.kind.as_str(),
                    artifact.object,
                    node.as_str()
                ));
            }
        }
        f.debug_tuple("ArtifactChecks").field(&lines).finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Assessment {
    nodes: BTreeMap<NodeId, Reuse>,
    blocking: Vec<String>,
}

impl Assessment {
    pub fn nodes(&self) -> &BTreeMap<NodeId, Reuse> {
        &self.nodes
    }

    pub fn blocking(&self) -> &[String] {
        &self.blocking
    }

    pub fn permits_mutation(&self) -> bool {
        self.blocking.is_empty()
    }
}

pub fn assess<T: Payload>(
    plan: &Plan<T>,
    current: &Current,
    outputs: &[OutputBinding],
    artifacts: &ArtifactChecks,
) -> Result<Assessment, ReuseError> {
    assess_settled(plan, current, outputs, artifacts, &BTreeSet::new())
}

pub fn assess_settled<T: Payload>(
    plan: &Plan<T>,
    current: &Current,
    outputs: &[OutputBinding],
    artifacts: &ArtifactChecks,
    settled: &BTreeSet<NodeId>,
) -> Result<Assessment, ReuseError> {
    validate::structure(plan.input_schema(), plan.nodes())?;
    let mut facts = BTreeMap::new();
    for fact in &current.facts {
        if facts.insert(fact.source.as_str(), fact).is_some() {
            return Err(ReuseError::DuplicateFact(fact.source.clone()));
        }
    }
    let held: BTreeSet<&NodeId> = plan.nodes().iter().map(|node| &node.path).collect();
    unknown(&held, "inputs", current.inputs.keys())?;
    unknown(&held, "producers", current.producers.keys())?;
    let mut keys = BTreeMap::new();
    for node in plan.nodes() {
        let Some(input) = current.inputs.get(&node.path) else {
            return Err(ReuseError::MissingInput(node.path.as_str().to_string()));
        };
        let key = NodeKey {
            generation: current.generation,
            node: node.path.clone(),
            definition: node.definition,
            input: *input,
        };
        keys.insert(&node.path, key);
    }
    let assessor = Assessor {
        current,
        facts,
        outputs,
        artifacts,
    };
    let mut nodes: BTreeMap<NodeId, Reuse> = BTreeMap::new();
    let mut blocking = BTreeSet::new();
    let mut pending: Vec<&NodeDescriptor> = plan.nodes().iter().collect();
    while !pending.is_empty() {
        let (ready, waiting): (Vec<_>, Vec<_>) = pending.into_iter().partition(|node| {
            node.depends_on
                .iter()
                .all(|dependency| nodes.contains_key(dependency))
        });
        assert!(
            !ready.is_empty(),
            "preflight structure refuses cycles and missing ports"
        );
        for node in ready {
            let own = match settled.contains(&node.path) {
                true => assessor.available(node),
                false => assessor.own(node, &keys[&node.path]),
            };
            blocking.extend(own.unavailable.iter().cloned());
            blocking.extend(own.lost.iter().cloned());
            let upstream = node
                .depends_on
                .iter()
                .map(|dependency| (dependency, &nodes[dependency]));
            let reuse = combined(&node.path, own, upstream);
            nodes.insert(node.path.clone(), reuse);
        }
        pending = waiting;
    }
    Ok(Assessment {
        nodes,
        blocking: blocking.into_iter().collect(),
    })
}

fn unknown<'a>(
    held: &BTreeSet<&NodeId>,
    entry: &'static str,
    mut nodes: impl Iterator<Item = &'a NodeId>,
) -> Result<(), ReuseError> {
    match nodes.find(|node| !held.contains(node)) {
        Some(node) => Err(ReuseError::UnknownNode {
            entry,
            node: node.as_str().to_string(),
        }),
        None => Ok(()),
    }
}

struct Assessor<'a> {
    current: &'a Current,
    facts: BTreeMap<&'a str, &'a FactBinding>,
    outputs: &'a [OutputBinding],
    artifacts: &'a ArtifactChecks,
}

#[derive(Default)]
struct Own {
    reasons: Vec<String>,
    unavailable: Vec<String>,
    lost: Vec<String>,
}

impl Assessor<'_> {
    fn available(&self, node: &NodeDescriptor) -> Own {
        let path = node.path.as_str();
        let mut own = Own::default();
        for source in &node.requirements.facts {
            if !self.facts.contains_key(source.as_str()) {
                own.unavailable
                    .push(format!("fact `{source}` required by node `{path}`"));
            }
        }
        own
    }

    fn own(&self, node: &NodeDescriptor, key: &NodeKey) -> Own {
        let path = node.path.as_str();
        let mut own = self.available(node);
        if !own.unavailable.is_empty() {
            return own;
        }
        let Some(output) = self.bound(key) else {
            own.reasons
                .push(format!("node `{path}` has no accepted output"));
            return own;
        };
        own.reasons.extend(changed_key(path, key, &output.key));
        for source in &node.requirements.facts {
            let current = self.facts[source.as_str()];
            own.reasons.extend(changed_fact(path, current, output));
        }
        if let Some(required) = self.current.producers.get(&node.path) {
            if output.producer != *required {
                own.reasons.push(format!(
                    "node `{path}` requires producer {}; its output was produced by {}",
                    required.0, output.producer.0
                ));
            }
        }
        if !own.reasons.is_empty() {
            return own;
        }
        if output.artifacts.is_empty() {
            own.reasons.push(format!(
                "node `{path}` has an output that names no Git object"
            ));
            own.lost.push(format!("the output of node `{path}`"));
        }
        for artifact in &output.artifacts {
            let named = format!(
                "the {} artifact {} of node `{path}`",
                artifact.kind.as_str(),
                artifact.object
            );
            match self.artifacts.outcome(artifact) {
                Some(Ok(())) => {}
                None => own
                    .unavailable
                    .push(format!("{named}, which was not checked")),
                Some(Err(ArtifactError::Unreadable { .. })) => own
                    .unavailable
                    .push(format!("{named}, which cannot be read")),
                Some(Err(error)) => {
                    own.reasons.push(format!("node `{path}`: {error}"));
                    own.lost.push(named);
                }
            }
        }
        own
    }

    fn bound(&self, key: &NodeKey) -> Option<&OutputBinding> {
        self.outputs
            .iter()
            .find(|output| output.key == *key)
            .or_else(|| {
                self.outputs
                    .iter()
                    .rev()
                    .find(|output| output.key.node == key.node)
            })
    }
}

fn changed_key(path: &str, current: &NodeKey, bound: &NodeKey) -> Vec<String> {
    let mut reasons = Vec::new();
    let mut differs = |field: &str, now: Digest, then: Digest| {
        if now != then {
            reasons.push(format!(
                "node `{path}`: the {field} is {now}; its output was bound to {then}"
            ));
        }
    };
    differs("generation", current.generation.0, bound.generation.0);
    differs("definition", current.definition.0, bound.definition.0);
    differs("semantic input", current.input, bound.input);
    reasons
}

fn changed_fact(path: &str, current: &FactBinding, output: &OutputBinding) -> Option<String> {
    let source = current.source.as_str();
    let bound: Vec<&FactBinding> = output
        .facts
        .iter()
        .filter(|fact| fact.source == current.source)
        .collect();
    match bound.as_slice() {
        [] => Some(format!(
            "node `{path}`: its output binds no revision of fact `{source}`"
        )),
        [bound] => match bound.retains(current) {
            Ok(true) => None,
            _ => Some(format!(
                "node `{path}`: fact `{source}` changed content at revision `{}`; \
                 its output bound revision `{}`",
                current.revision, bound.revision
            )),
        },
        _ => Some(format!(
            "node `{path}`: its output binds fact `{source}` more than once"
        )),
    }
}

fn combined<'a>(
    path: &NodeId,
    own: Own,
    upstream: impl Iterator<Item = (&'a NodeId, &'a Reuse)>,
) -> Reuse {
    let mut sources = own.unavailable;
    let mut reasons = own.reasons;
    for (dependency, reuse) in upstream {
        match reuse {
            Reuse::Valid => {}
            Reuse::Invalid { .. } => reasons.push(format!(
                "node `{}` depends on `{}`, which is invalid",
                path.as_str(),
                dependency.as_str()
            )),
            Reuse::Unavailable { sources: upstream } => {
                for source in upstream {
                    if !sources.contains(source) {
                        sources.push(source.clone());
                    }
                }
            }
        }
    }
    match (sources.is_empty(), reasons.is_empty()) {
        (false, _) => Reuse::Unavailable { sources },
        (true, false) => Reuse::Invalid { reasons },
        (true, true) => Reuse::Valid,
    }
}
