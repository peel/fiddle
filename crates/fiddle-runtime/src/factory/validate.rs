use std::collections::{BTreeMap, BTreeSet};

use fiddle_core::{Digest, NodeId};
use serde_json::{Map, Value};

use super::plan::{Arm, Construct, Enclosure, NodeDescriptor, MAX_BOUND, MAX_PLAN_NODES};

pub const SCHEMA_DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

const PLAN_CONTRACT: &str = "plan_contract";
const PLAN_INPUT: &str = "the plan input";
const DEFINITION_REF: &str = "#/$defs/";
const ROOT_REF: &str = "#";
const BINDER_REF: &str = "#binder/";
const ANNOTATIONS: [&str; 4] = ["$schema", "$defs", "title", "description"];
const SCHEMA_KEYWORDS: [&str; 11] = [
    "items",
    "prefixItems",
    "additionalProperties",
    "unevaluatedProperties",
    "unevaluatedItems",
    "contains",
    "propertyNames",
    "not",
    "if",
    "then",
    "else",
];
const SCHEMA_LISTS: [&str; 3] = ["anyOf", "oneOf", "allOf"];
const SCHEMA_MAPS: [&str; 3] = ["properties", "patternProperties", "dependentSchemas"];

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
    acyclic(nodes, &index)?;
    let edges = edges(input_schema, nodes, &index)?;
    Ok(Validated {
        edges,
        alternatives: alternatives(nodes),
        contract: contract(input_schema, nodes),
    })
}

pub fn canonical_schema(schema: &Value) -> Value {
    let definitions = schema
        .get("$defs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let root = without(schema, &["$schema", "$defs"]);
    let root_alias = definitions
        .iter()
        .find(|(_, definition)| without(definition, &["$schema", "$defs"]) == root)
        .map(|(name, _)| name.clone());
    let resolver = Resolver {
        definitions: &definitions,
        root_alias: root_alias.as_deref(),
    };
    resolver.canonical(schema, &mut vec![Scope::Root])
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Scope<'a> {
    Root,
    Definition(&'a str),
}

struct Resolver<'a> {
    definitions: &'a Map<String, Value>,
    root_alias: Option<&'a str>,
}

impl<'a> Resolver<'a> {
    fn scope(&self, reference: &'a str) -> Option<Scope<'a>> {
        match reference {
            ROOT_REF => Some(Scope::Root),
            reference => {
                let name = reference.strip_prefix(DEFINITION_REF)?;
                match Some(name) == self.root_alias {
                    true => Some(Scope::Root),
                    false => Some(Scope::Definition(name)),
                }
            }
        }
    }

    fn canonical(&self, schema: &'a Value, open: &mut Vec<Scope<'a>>) -> Value {
        let Value::Object(object) = schema else {
            return schema.clone();
        };
        let target = object
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| self.scope(reference));
        let mut out: BTreeMap<String, Value> = BTreeMap::new();
        let mut resolved = false;
        if let Some(target) = target {
            if let Some(entered) = open.iter().rposition(|scope| *scope == target) {
                let depth = open.len() - 1 - entered;
                out.insert(
                    "$ref".to_string(),
                    Value::String(format!("{BINDER_REF}{depth}")),
                );
                resolved = true;
            } else if let Scope::Definition(name) = target {
                if let Some(definition) = self.definitions.get(name) {
                    open.push(target);
                    let inlined = self.canonical(definition, open);
                    open.pop();
                    match inlined {
                        Value::Object(inlined) => out.extend(inlined),
                        other => return other,
                    }
                    resolved = true;
                }
            }
        }
        for (key, value) in object {
            let key = key.as_str();
            if ANNOTATIONS.contains(&key) || (key == "$ref" && resolved) {
                continue;
            }
            let value = match (key, value) {
                (key, value) if SCHEMA_KEYWORDS.contains(&key) => self.canonical(value, open),
                (key, Value::Array(list)) if SCHEMA_LISTS.contains(&key) => {
                    Value::Array(list.iter().map(|item| self.canonical(item, open)).collect())
                }
                (key, Value::Object(map)) if SCHEMA_MAPS.contains(&key) => Value::Object(
                    map.iter()
                        .map(|(name, item)| (name.clone(), self.canonical(item, open)))
                        .collect::<BTreeMap<_, _>>()
                        .into_iter()
                        .collect(),
                ),
                ("required", Value::Array(names)) => {
                    let mut names = names.clone();
                    names.sort_by_key(Value::to_string);
                    Value::Array(names)
                }
                (_, value) => value.clone(),
            };
            out.insert(key.to_string(), value);
        }
        Value::Object(out.into_iter().collect())
    }
}

fn without(schema: &Value, keys: &[&str]) -> Value {
    match schema {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| !keys.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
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

fn edges(
    input_schema: &Value,
    nodes: &[NodeDescriptor],
    index: &BTreeMap<&str, usize>,
) -> Result<Vec<Edge>, PreflightError> {
    let input = canonical_schema(input_schema);
    let inputs: Vec<Value> = nodes
        .iter()
        .map(|node| canonical_schema(&node.input_schema))
        .collect();
    let outputs: Vec<Value> = nodes
        .iter()
        .map(|node| canonical_schema(&node.output_schema))
        .collect();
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
                    &outputs[source],
                ),
                None => (None, [].as_slice(), &input),
            };
            let unsupported = |reason: String| PreflightError::UnsupportedEdge {
                from: from.as_ref().map_or(PLAN_INPUT, NodeId::as_str).to_string(),
                to: node.path.as_str().to_string(),
                reason,
            };
            let kind = kind_of(within, &node.within).map_err(unsupported)?;
            if !carries(kind, carried, &inputs[target]) {
                return Err(unsupported(format!(
                    "the {kind} carries a schema the target does not read"
                )));
            }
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

fn carries(kind: EdgeKind, source: &Value, target: &Value) -> bool {
    match kind {
        EdgeKind::Value => source == target,
        EdgeKind::Element { depth } => elements(source, depth) == Some(target),
        EdgeKind::Collect { depth } => elements(target, depth) == Some(source),
    }
}

fn elements(schema: &Value, depth: usize) -> Option<&Value> {
    (0..depth).try_fold(schema, |schema, _| {
        match schema.get("type").and_then(Value::as_str) {
            Some("array") => schema.get("items"),
            _ => None,
        }
    })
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

fn contract(input_schema: &Value, nodes: &[NodeDescriptor]) -> ContractDigest {
    let mut ordered: Vec<&NodeDescriptor> = nodes.iter().collect();
    ordered.sort_by(|left, right| left.path.cmp(&right.path));
    let mut fields: Vec<Vec<u8>> = vec![
        canonical_schema(input_schema).to_string().into_bytes(),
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
