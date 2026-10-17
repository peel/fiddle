use std::collections::BTreeMap;

use serde_json::{Map, Value};

pub const MAX_SCHEMA_NODES: usize = 4096;

const DEFINITION_REF: &str = "#/$defs/";
const ROOT_REF: &str = "#";
const BOOLEAN: &str = "$boolean";
const ROOT: usize = 0;
const ROOT_POSITION: &str = "(root)";
const ANNOTATIONS: [&str; 9] = [
    "$schema",
    "$defs",
    "$comment",
    "title",
    "description",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
];
const SCALAR_KEYWORDS: [&str; 24] = [
    "type",
    "format",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "enum",
    "const",
    "minItems",
    "maxItems",
    "uniqueItems",
    "minContains",
    "maxContains",
    "minProperties",
    "maxProperties",
    "dependentRequired",
    "contentEncoding",
    "contentMediaType",
    "default",
    "nullable",
];
const SCHEMA_KEYWORDS: [&str; 11] = [
    "items",
    "additionalProperties",
    "unevaluatedProperties",
    "unevaluatedItems",
    "contains",
    "propertyNames",
    "not",
    "if",
    "then",
    "else",
    "contentSchema",
];
const SCHEMA_LISTS: [&str; 4] = ["prefixItems", "anyOf", "oneOf", "allOf"];
const SCHEMA_MAPS: [&str; 3] = ["properties", "patternProperties", "dependentSchemas"];

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SchemaError {
    #[error("the reference `{0}` names neither `#` nor one whole entry of `$defs`")]
    UnsupportedReference(String),

    #[error("the reference `{0}` names no entry of `$defs`")]
    UnresolvedReference(String),

    #[error("the reference `{0}` reaches only other references")]
    ReferenceLoop(String),

    #[error("the keyword `{0}` is not one preflight can compare")]
    UnknownKeyword(String),

    #[error("the schema graph passes {limit} nodes")]
    TooLarge { limit: usize },

    #[error("the keyword `{keyword}` does not hold {expected}")]
    MalformedKeyword {
        keyword: String,
        expected: &'static str,
    },
}

pub fn canonical_schema(schema: &Value) -> Result<Value, SchemaError> {
    let graph = SchemaGraph::of(schema)?;
    Ok(graph.serialized(graph.root))
}

pub fn canonical_elements(schema: &Value, depth: usize) -> Result<Option<Value>, SchemaError> {
    let graph = SchemaGraph::of(schema)?;
    Ok(graph
        .elements(graph.root, depth)
        .ok()
        .map(|class| graph.serialized(class)))
}

enum Slot {
    Open,
    Alias(usize, String),
    Schema {
        keywords: BTreeMap<String, Value>,
        edges: Vec<(String, usize)>,
    },
}

struct Builder<'a> {
    definitions: Option<&'a Map<String, Value>>,
    slots: Vec<Slot>,
    named: BTreeMap<String, usize>,
    pending: Vec<(usize, String, &'a Value)>,
}

impl<'a> Builder<'a> {
    fn reserve(&mut self) -> Result<usize, SchemaError> {
        if self.slots.len() >= MAX_SCHEMA_NODES {
            return Err(SchemaError::TooLarge {
                limit: MAX_SCHEMA_NODES,
            });
        }
        self.slots.push(Slot::Open);
        Ok(self.slots.len() - 1)
    }

    fn node(&mut self, position: &str, schema: &'a Value) -> Result<usize, SchemaError> {
        let at = self.reserve()?;
        self.fill(at, position, schema)?;
        Ok(at)
    }

    fn fill(&mut self, at: usize, position: &str, schema: &'a Value) -> Result<(), SchemaError> {
        let object = match schema {
            Value::Object(object) => object,
            Value::Bool(accepts) => {
                self.slots[at] = Slot::Schema {
                    keywords: BTreeMap::from([(BOOLEAN.to_string(), Value::Bool(*accepts))]),
                    edges: Vec::new(),
                };
                return Ok(());
            }
            _ => {
                return Err(SchemaError::MalformedKeyword {
                    keyword: position.to_string(),
                    expected: "an object or a boolean",
                })
            }
        };
        let mut keywords = BTreeMap::new();
        let mut edges = Vec::new();
        let mut reference = None;
        for (key, value) in object {
            let keyword = key.as_str();
            if ANNOTATIONS.contains(&keyword) {
                continue;
            }
            if keyword == "$ref" {
                let text = value
                    .as_str()
                    .ok_or_else(|| SchemaError::MalformedKeyword {
                        keyword: key.clone(),
                        expected: "a string",
                    })?;
                reference = Some((self.target(text)?, text.to_string()));
            } else if keyword == "required" || (keyword == "type" && value.is_array()) {
                keywords.insert(key.clone(), sorted(key, value)?);
            } else if SCALAR_KEYWORDS.contains(&keyword) {
                keywords.insert(key.clone(), value.clone());
            } else if SCHEMA_KEYWORDS.contains(&keyword) {
                edges.push((key.clone(), self.node(key, value)?));
            } else if SCHEMA_LISTS.contains(&keyword) {
                let list = value
                    .as_array()
                    .ok_or_else(|| SchemaError::MalformedKeyword {
                        keyword: key.clone(),
                        expected: "a list of schemas",
                    })?;
                for (position, item) in list.iter().enumerate() {
                    let label = format!("{key}/{position}");
                    let at = self.node(&label, item)?;
                    edges.push((label, at));
                }
            } else if SCHEMA_MAPS.contains(&keyword) {
                let map = value
                    .as_object()
                    .ok_or_else(|| SchemaError::MalformedKeyword {
                        keyword: key.clone(),
                        expected: "a map of schemas",
                    })?;
                for (name, item) in map {
                    let label = format!("{key}/{name}");
                    let at = self.node(&label, item)?;
                    edges.push((label, at));
                }
            } else {
                return Err(SchemaError::UnknownKeyword(key.clone()));
            }
        }
        self.slots[at] = match (reference, keywords.is_empty() && edges.is_empty()) {
            (Some((target, text)), true) => Slot::Alias(target, text),
            (Some((target, _)), false) => {
                edges.push(("$ref".to_string(), target));
                Slot::Schema { keywords, edges }
            }
            (None, _) => Slot::Schema { keywords, edges },
        };
        Ok(())
    }

    fn target(&mut self, reference: &str) -> Result<usize, SchemaError> {
        if reference == ROOT_REF {
            return Ok(ROOT);
        }
        let unsupported = || SchemaError::UnsupportedReference(reference.to_string());
        let token = reference
            .strip_prefix(DEFINITION_REF)
            .ok_or_else(unsupported)?;
        let decoded = percent_decoded(token).ok_or_else(unsupported)?;
        if decoded.contains('/') {
            return Err(unsupported());
        }
        let name = decoded.replace("~1", "/").replace("~0", "~");
        if let Some(&at) = self.named.get(&name) {
            return Ok(at);
        }
        let definition = self
            .definitions
            .and_then(|definitions| definitions.get(&name))
            .ok_or_else(|| SchemaError::UnresolvedReference(reference.to_string()))?;
        let at = self.reserve()?;
        self.named.insert(name.clone(), at);
        self.pending.push((at, name, definition));
        Ok(at)
    }
}

pub(super) struct SchemaGraph {
    keywords: Vec<String>,
    labels: Vec<Value>,
    edges: Vec<Vec<(String, usize)>>,
    class: Vec<usize>,
    members: Vec<usize>,
    pub(super) root: usize,
}

impl SchemaGraph {
    pub(super) fn of(schema: &Value) -> Result<SchemaGraph, SchemaError> {
        let mut builder = Builder {
            definitions: schema.get("$defs").and_then(Value::as_object),
            slots: Vec::new(),
            named: BTreeMap::new(),
            pending: Vec::new(),
        };
        builder.node(ROOT_POSITION, schema)?;
        while let Some((at, name, definition)) = builder.pending.pop() {
            builder.fill(at, &format!("$defs/{name}"), definition)?;
        }
        let slots = builder.slots;
        let resolve = |start: usize| -> Result<usize, SchemaError> {
            let mut at = start;
            for _ in 0..=slots.len() {
                match &slots[at] {
                    Slot::Alias(target, _) => at = *target,
                    _ => return Ok(at),
                }
            }
            match &slots[start] {
                Slot::Alias(_, text) => Err(SchemaError::ReferenceLoop(text.clone())),
                _ => Ok(start),
            }
        };
        let root = resolve(ROOT)?;
        let mut order = vec![root];
        let mut dense = BTreeMap::from([(root, 0)]);
        let mut keywords = Vec::new();
        let mut labels = Vec::new();
        let mut edges = Vec::new();
        let mut cursor = 0;
        while cursor < order.len() {
            let Slot::Schema {
                keywords: local,
                edges: outgoing,
            } = &slots[order[cursor]]
            else {
                unreachable!("an alias resolves to a schema before it is visited")
            };
            let mut resolved = Vec::with_capacity(outgoing.len());
            for (label, target) in outgoing {
                let target = resolve(*target)?;
                let next = dense.len();
                let id = *dense.entry(target).or_insert_with(|| {
                    order.push(target);
                    next
                });
                resolved.push((label.clone(), id));
            }
            resolved.sort();
            let local: Map<String, Value> = local.clone().into_iter().collect();
            keywords.push(Value::Object(local.clone()).to_string());
            labels.push(Value::Object(local));
            edges.push(resolved);
            cursor += 1;
        }
        let mut graph = SchemaGraph {
            keywords,
            labels,
            edges,
            class: Vec::new(),
            members: Vec::new(),
            root: 0,
        };
        graph.minimize();
        graph.root = graph.class[0];
        Ok(graph)
    }

    fn minimize(&mut self) {
        let mut class = classify(self.keywords.iter().zip(&self.edges).map(|(local, out)| {
            let labels: Vec<&str> = out.iter().map(|(label, _)| label.as_str()).collect();
            (local.as_str(), labels)
        }));
        loop {
            let count = class.iter().max().map_or(0, |top| top + 1);
            let refined = classify(self.edges.iter().enumerate().map(|(node, out)| {
                let targets: Vec<(&str, usize)> = out
                    .iter()
                    .map(|(label, target)| (label.as_str(), class[*target]))
                    .collect();
                (class[node], targets)
            }));
            let settled = refined.iter().max().map_or(0, |top| top + 1) == count;
            class = refined;
            if settled {
                break;
            }
        }
        let classes = class.iter().max().map_or(0, |top| top + 1);
        let mut members = vec![usize::MAX; classes];
        for (node, &id) in class.iter().enumerate() {
            if members[id] == usize::MAX {
                members[id] = node;
            }
        }
        self.class = class;
        self.members = members;
    }

    pub(super) fn serialized(&self, from: usize) -> Value {
        let mut number = BTreeMap::from([(from, 0usize)]);
        let mut queue = vec![from];
        let mut out = Vec::new();
        let mut cursor = 0;
        while cursor < queue.len() {
            let node = self.members[queue[cursor]];
            let mut edges = Map::new();
            for (label, target) in &self.edges[node] {
                let id = self.class[*target];
                let next = number.len();
                let at = *number.entry(id).or_insert_with(|| {
                    queue.push(id);
                    next
                });
                edges.insert(label.clone(), Value::from(at));
            }
            out.push(Value::Object(Map::from_iter([
                ("edges".to_string(), Value::Object(edges)),
                ("keywords".to_string(), self.labels[node].clone()),
            ])));
            cursor += 1;
        }
        Value::Array(out)
    }

    pub(super) fn elements(&self, from: usize, depth: usize) -> Result<usize, Spread> {
        (0..depth).try_fold(from, |class, _| {
            let node = self.members[class];
            let keywords = &self.labels[node];
            if keywords.get("type").and_then(Value::as_str) != Some("array") {
                return Err(Spread::NotArray);
            }
            match (
                keywords.as_object().map(Map::len),
                self.edges[node].as_slice(),
            ) {
                (Some(1), [(label, target)]) if label == "items" => Ok(self.class[*target]),
                _ => Err(Spread::Constrained),
            }
        })
    }
}

pub(super) enum Spread {
    NotArray,
    Constrained,
}

fn classify<K: Ord>(signatures: impl Iterator<Item = K>) -> Vec<usize> {
    let mut ids = BTreeMap::new();
    signatures
        .map(|signature| {
            let next = ids.len();
            *ids.entry(signature).or_insert(next)
        })
        .collect()
}

fn sorted(keyword: &str, value: &Value) -> Result<Value, SchemaError> {
    let mut names = value
        .as_array()
        .cloned()
        .ok_or_else(|| SchemaError::MalformedKeyword {
            keyword: keyword.to_string(),
            expected: "a list",
        })?;
    names.sort_by_key(Value::to_string);
    Ok(Value::Array(names))
}

fn percent_decoded(token: &str) -> Option<String> {
    let bytes = token.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' => {
                let pair = token.get(at + 1..at + 3)?;
                out.push(u8::from_str_radix(pair, 16).ok()?);
                at += 3;
            }
            byte => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}
