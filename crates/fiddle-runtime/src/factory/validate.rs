use std::collections::{BTreeMap, BTreeSet};

use fiddle_core::{Digest, NodeId};
use serde_json::Value;

use super::plan::{Arm, Construct, Enclosure, NodeDescriptor, MAX_BOUND, MAX_PLAN_NODES};
use super::schema::{SchemaError, SchemaGraph, Spread};

pub const SCHEMA_DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

const PLAN_CONTRACT: &str = "plan_contract";
const PLAN_INPUT: &str = "the plan input";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EdgeKind {
    Value,
    Element { depth: usize },
    Collect { depth: usize },
}

impl std::fmt::Display for EdgeKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EdgeKind::Value => write!(f, "value edge"),
            EdgeKind::Element { depth } => write!(f, "element edge of depth {depth}"),
            EdgeKind::Collect { depth } => write!(f, "collect edge of depth {depth}"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Edge {
    pub from: Option<NodeId>,
    pub to: NodeId,
    pub kind: EdgeKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Alternative {
    pub at: NodeId,
    pub then: Vec<NodeId>,
    pub otherwise: Vec<NodeId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ContractDigest(pub Digest);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Validated {
    pub edges: Vec<Edge>,
    pub alternatives: Vec<Alternative>,
    pub contract: ContractDigest,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PreflightError {
    #[error("the plan expands to {reached} nodes; the limit is {limit}")]
    TooLarge { limit: usize, reached: usize },

    #[error("more than one node of the plan has the path `{path}`")]
    DuplicatePath { path: String },

    #[error(
        "the node `{path}` declares its {port} schema in the dialect `{found}`; \
         preflight supports only `{SCHEMA_DIALECT}`"
    )]
    UnsupportedDialect {
        path: String,
        port: &'static str,
        found: String,
    },

    #[error(
        "the node `{path}` is inside the {construct} at `{at}`, which declares a bound of \
         {bound}; a bound is between 1 and {limit}"
    )]
    Unbounded {
        path: String,
        construct: &'static str,
        at: String,
        bound: u32,
        limit: u32,
    },

    #[error(
        "the node `{path}` is position {position} of the {construct} at `{at}`, past its bound \
         of {bound}"
    )]
    OutsideBound {
        path: String,
        construct: &'static str,
        at: String,
        position: u32,
        bound: u32,
    },

    #[error("the node `{path}` reads from `{port}`, and the plan has no node at that path")]
    MissingPort { path: String, port: String },

    #[error("the node `{path}` depends on itself through {}", quoted(through))]
    Cycle { path: String, through: Vec<String> },

    #[error("the edge from `{from}` to `{to}` is not supported: {reason}")]
    UnsupportedEdge {
        from: String,
        to: String,
        reason: String,
    },

    #[error("the plan input schema cannot be compared: {0}")]
    InputSchema(SchemaError),

    #[error("the node `{path}` declares an {port} schema preflight cannot compare: {source}")]
    Schema {
        path: String,
        port: &'static str,
        source: SchemaError,
    },

    #[error("the node `{path}` requires the fact `{fact}`, and preflight holds no binding for it")]
    MissingFact { path: String, fact: String },
}

pub fn preflight(
    input_schema: &Value,
    nodes: &[NodeDescriptor],
    facts: &BTreeSet<String>,
) -> Result<Validated, PreflightError> {
    let validated = structure(input_schema, nodes)?;
    for node in nodes {
        if let Some(fact) = node
            .requirements
            .facts
            .iter()
            .find(|fact| !facts.contains(*fact))
        {
            return Err(PreflightError::MissingFact {
                path: node.path.as_str().to_string(),
                fact: fact.clone(),
            });
        }
    }
    Ok(validated)
}

pub fn structure(
    input_schema: &Value,
    nodes: &[NodeDescriptor],
) -> Result<Validated, PreflightError> {
    if nodes.len() > MAX_PLAN_NODES {
        return Err(PreflightError::TooLarge {
            limit: MAX_PLAN_NODES,
            reached: nodes.len(),
        });
    }
    let index = indexed(nodes)?;
    for node in nodes {
        dialect(node, "input", &node.input_schema)?;
        dialect(node, "output", &node.output_schema)?;
        bounded(node)?;
        if let Some(port) = node
            .depends_on
            .iter()
            .find(|port| !index.contains_key(port.as_str()))
        {
            return Err(PreflightError::MissingPort {
                path: node.path.as_str().to_string(),
                port: port.as_str().to_string(),
            });
        }
    }
    let input = SchemaGraph::of(input_schema).map_err(PreflightError::InputSchema)?;
    let ports = nodes
        .iter()
        .map(|node| Ok((port(node, "input")?, port(node, "output")?)))
        .collect::<Result<Vec<_>, PreflightError>>()?;
    acyclic(nodes, &index)?;
    let edges = edges(&input, nodes, &ports, &index)?;
    Ok(Validated {
        edges,
        alternatives: alternatives(nodes),
        contract: contract(&input.serialized(input.root), nodes),
    })
}

fn indexed(nodes: &[NodeDescriptor]) -> Result<BTreeMap<&str, usize>, PreflightError> {
    let mut index = BTreeMap::new();
    for (position, node) in nodes.iter().enumerate() {
        if index.insert(node.path.as_str(), position).is_some() {
            return Err(PreflightError::DuplicatePath {
                path: node.path.as_str().to_string(),
            });
        }
    }
    Ok(index)
}

fn dialect(
    node: &NodeDescriptor,
    port: &'static str,
    schema: &Value,
) -> Result<(), PreflightError> {
    match schema.get("$schema").and_then(Value::as_str) {
        Some(SCHEMA_DIALECT) => Ok(()),
        found => Err(PreflightError::UnsupportedDialect {
            path: node.path.as_str().to_string(),
            port,
            found: found.unwrap_or("none").to_string(),
        }),
    }
}

fn bounded(node: &NodeDescriptor) -> Result<(), PreflightError> {
    for enclosure in &node.within {
        let (construct, position, bound) = match enclosure.construct {
            Construct::Branch { .. } => continue,
            Construct::Repeat { iteration, bound } => ("repeat", iteration, bound),
            Construct::FanOut { lane, bound } => ("fan-out", lane, bound),
        };
        let path = node.path.as_str().to_string();
        let at = enclosure.path.as_str().to_string();
        if bound == 0 || bound > MAX_BOUND {
            return Err(PreflightError::Unbounded {
                path,
                construct,
                at,
                bound,
                limit: MAX_BOUND,
            });
        }
        if position >= bound {
            return Err(PreflightError::OutsideBound {
                path,
                construct,
                at,
                position,
                bound,
            });
        }
    }
    Ok(())
}

fn acyclic(nodes: &[NodeDescriptor], index: &BTreeMap<&str, usize>) -> Result<(), PreflightError> {
    let dependencies: Vec<Vec<usize>> = nodes
        .iter()
        .map(|node| {
            node.depends_on
                .iter()
                .map(|port| index[port.as_str()])
                .collect()
        })
        .collect();
    let mut dependents = vec![Vec::new(); nodes.len()];
    let mut waiting: Vec<usize> = dependencies.iter().map(Vec::len).collect();
    for (node, upstream) in dependencies.iter().enumerate() {
        for &dependency in upstream {
            dependents[dependency].push(node);
        }
    }
    let mut ready: Vec<usize> = (0..nodes.len()).filter(|&n| waiting[n] == 0).collect();
    let mut settled = vec![false; nodes.len()];
    while let Some(node) = ready.pop() {
        settled[node] = true;
        for &dependent in &dependents[node] {
            waiting[dependent] -= 1;
            if waiting[dependent] == 0 {
                ready.push(dependent);
            }
        }
    }
    let Some(start) = settled.iter().position(|done| !done) else {
        return Ok(());
    };
    let mut walk = vec![start];
    let mut current = start;
    loop {
        current = dependencies[current]
            .iter()
            .copied()
            .find(|&dependency| !settled[dependency])
            .expect("an unsettled node waits on an unsettled dependency");
        if let Some(entered) = walk.iter().position(|&seen| seen == current) {
            let mut through: Vec<String> = walk[entered..]
                .iter()
                .map(|&n| nodes[n].path.as_str().to_string())
                .collect();
            through.push(nodes[current].path.as_str().to_string());
            return Err(PreflightError::Cycle {
                path: nodes[current].path.as_str().to_string(),
                through,
            });
        }
        walk.push(current);
    }
}

fn port(node: &NodeDescriptor, port: &'static str) -> Result<SchemaGraph, PreflightError> {
    let schema = match port {
        "input" => &node.input_schema,
        _ => &node.output_schema,
    };
    SchemaGraph::of(schema).map_err(|source| PreflightError::Schema {
        path: node.path.as_str().to_string(),
        port,
        source,
    })
}

fn edges(
    input: &SchemaGraph,
    nodes: &[NodeDescriptor],
    ports: &[(SchemaGraph, SchemaGraph)],
    index: &BTreeMap<&str, usize>,
) -> Result<Vec<Edge>, PreflightError> {
    let mut edges = Vec::new();
    for (target, node) in nodes.iter().enumerate() {
        let sources: Vec<Option<usize>> = match node.depends_on.is_empty() {
            true => vec![None],
            false => node
                .depends_on
                .iter()
                .map(|port| Some(index[port.as_str()]))
                .collect(),
        };
        for source in sources {
            let (from, within, carried) = match source {
                Some(source) => (
                    Some(nodes[source].path.clone()),
                    nodes[source].within.as_slice(),
                    &ports[source].1,
                ),
                None => (None, [].as_slice(), input),
            };
            let unsupported = |reason: String| PreflightError::UnsupportedEdge {
                from: from.as_ref().map_or(PLAN_INPUT, NodeId::as_str).to_string(),
                to: node.path.as_str().to_string(),
                reason,
            };
            let kind = kind_of(within, &node.within).map_err(unsupported)?;
            carries(kind, carried, &ports[target].0).map_err(unsupported)?;
            edges.push(Edge {
                from,
                to: node.path.clone(),
                kind,
            });
        }
    }
    Ok(edges)
}

fn kind_of(from: &[Enclosure], to: &[Enclosure]) -> Result<EdgeKind, String> {
    let mut shared = 0;
    while let (Some(left), Some(right)) = (from.get(shared), to.get(shared)) {
        if left.path != right.path {
            break;
        }
        let at = left.path.as_str();
        match (left.construct, right.construct) {
            (same, other) if same == other => shared += 1,
            (Construct::Repeat { iteration: a, .. }, Construct::Repeat { iteration: b, .. })
                if b == a + 1 =>
            {
                shared += 1;
                break;
            }
            (Construct::Repeat { iteration: a, .. }, Construct::Repeat { iteration: b, .. }) => {
                return Err(format!(
                    "it runs from iteration {a} to iteration {b} of the repeat at `{at}`"
                ))
            }
            (Construct::FanOut { lane: a, .. }, Construct::FanOut { lane: b, .. }) => {
                return Err(format!(
                    "it joins lane {a} and lane {b} of the fan-out at `{at}`"
                ))
            }
            (Construct::Branch { arm: a }, Construct::Branch { arm: b }) => {
                return Err(format!(
                    "it joins the {} and {} arms of the branch at `{at}`",
                    arm_name(a),
                    arm_name(b)
                ))
            }
            _ => return Err(format!("its ends disagree about the construct at `{at}`")),
        }
    }
    let (left, entered) = (&from[shared..], &to[shared..]);
    if let Some((at, iteration)) = entered
        .iter()
        .find_map(|enclosure| match enclosure.construct {
            Construct::Repeat { iteration, .. } if iteration > 0 => {
                Some((enclosure.path.as_str(), iteration))
            }
            _ => None,
        })
    {
        return Err(format!(
            "it enters iteration {iteration} of the repeat at `{at}` from outside it"
        ));
    }
    let fan_outs = |enclosures: &[Enclosure]| {
        enclosures
            .iter()
            .filter(|enclosure| matches!(enclosure.construct, Construct::FanOut { .. }))
            .count()
    };
    match (fan_outs(left), fan_outs(entered)) {
        (0, 0) => Ok(EdgeKind::Value),
        (0, depth) => Ok(EdgeKind::Element { depth }),
        (depth, 0) => Ok(EdgeKind::Collect { depth }),
        (_, _) => Err("it leaves one fan-out and enters another without a join".to_string()),
    }
}

fn arm_name(arm: Arm) -> &'static str {
    match arm {
        Arm::Then => "then",
        Arm::Else => "else",
    }
}

fn carries(kind: EdgeKind, source: &SchemaGraph, target: &SchemaGraph) -> Result<(), String> {
    let whole = |graph: &SchemaGraph| graph.serialized(graph.root);
    let (spread, whole_side) = match kind {
        EdgeKind::Value => {
            return match whole(source) == whole(target) {
                true => Ok(()),
                false => Err(format!(
                    "the {kind} carries a schema the target does not read"
                )),
            }
        }
        EdgeKind::Element { depth } => (
            source
                .elements(source.root, depth)
                .map(|c| source.serialized(c)),
            target,
        ),
        EdgeKind::Collect { depth } => (
            target
                .elements(target.root, depth)
                .map(|c| target.serialized(c)),
            source,
        ),
    };
    match spread {
        Ok(elements) if elements == whole(whole_side) => Ok(()),
        Err(Spread::Constrained) => Err(format!(
            "the {kind} meets an array that constrains more than its items"
        )),
        _ => Err(format!(
            "the {kind} carries a schema the target does not read"
        )),
    }
}

fn alternatives(nodes: &[NodeDescriptor]) -> Vec<Alternative> {
    let mut branches: BTreeMap<&NodeId, (Vec<NodeId>, Vec<NodeId>)> = BTreeMap::new();
    for node in nodes {
        for enclosure in &node.within {
            if let Construct::Branch { arm } = enclosure.construct {
                let (then, otherwise) = branches.entry(&enclosure.path).or_default();
                match arm {
                    Arm::Then => then.push(node.path.clone()),
                    Arm::Else => otherwise.push(node.path.clone()),
                }
            }
        }
    }
    branches
        .into_iter()
        .map(|(at, (then, otherwise))| Alternative {
            at: at.clone(),
            then,
            otherwise,
        })
        .collect()
}

fn contract(input: &Value, nodes: &[NodeDescriptor]) -> ContractDigest {
    let mut ordered: Vec<&NodeDescriptor> = nodes.iter().collect();
    ordered.sort_by(|left, right| left.path.cmp(&right.path));
    let mut fields: Vec<Vec<u8>> = vec![
        input.to_string().into_bytes(),
        (ordered.len() as u64).to_be_bytes().to_vec(),
    ];
    for node in ordered {
        fields.push(node.path.as_str().as_bytes().to_vec());
        fields.push(node.definition.0 .0.to_vec());
        let mut upstream: Vec<&str> = node.depends_on.iter().map(NodeId::as_str).collect();
        upstream.sort_unstable();
        fields.push((upstream.len() as u64).to_be_bytes().to_vec());
        fields.extend(upstream.iter().map(|port| port.as_bytes().to_vec()));
        fields.push((node.within.len() as u64).to_be_bytes().to_vec());
        fields.extend(node.within.iter().map(enclosure_field));
    }
    let fields: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    ContractDigest(Digest::of_fields(PLAN_CONTRACT, &fields))
}

fn enclosure_field(enclosure: &Enclosure) -> Vec<u8> {
    let construct = match enclosure.construct {
        Construct::Branch { arm } => format!("branch:{}", arm_name(arm)),
        Construct::Repeat { iteration, bound } => format!("repeat:{iteration}:{bound}"),
        Construct::FanOut { lane, bound } => format!("fan_out:{lane}:{bound}"),
    };
    format!("{}|{construct}", enclosure.path.as_str()).into_bytes()
}

fn quoted(through: &[String]) -> String {
    through
        .iter()
        .map(|path| format!("`{path}`"))
        .collect::<Vec<_>>()
        .join(" <- ")
}
