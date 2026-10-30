use std::collections::BTreeSet;

use crate::identity::InvocationRef;

pub const IDENTITY_VERSION: &str = "fiddle.identity.v1";

const WORK: &str = "work";
const REQUEST: &str = "request";
const SCHEDULED_REQUEST: &str = "scheduled_request";
const GENERATION: &str = "generation";
const DEFINITION: &str = "definition";
const PRODUCER: &str = "producer";
const FACT: &str = "fact";

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum IdentityError {
    #[error(
        "a digest is 64 lowercase hexadecimal characters; this text has {length} characters \
         or a character outside 0-9 and a-f"
    )]
    MalformedDigest { length: usize },

    #[error(
        "`{0}` is not a node path: write non-empty segments of lowercase ASCII letters, \
         digits, `_` and `-`, separated by `/`"
    )]
    MalformedNodeId(String),

    #[error("the {0} of an identity must not be empty")]
    EmptyField(&'static str),

    #[error("the {field} `{entry}` appears more than once")]
    DuplicateEntry { field: &'static str, entry: String },

    #[error("the selected direction `{0}` is not in the observed conversation")]
    UnobservedDirection(String),

    #[error("the selected direction `{0}` was observed without authority")]
    UnauthorizedDirection(String),

    #[error("a fact bound from `{bound}` cannot be compared with a fact read from `{current}`")]
    FactSourceMismatch { bound: String, current: String },
}

#[derive(
    Clone, Copy, Eq, PartialEq, Hash, Ord, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct Digest(pub [u8; 32]);

impl Digest {
    pub fn of_fields(domain: &str, fields: &[&[u8]]) -> Digest {
        let mut hasher = blake3::Hasher::new();
        let framed = [IDENTITY_VERSION.as_bytes(), domain.as_bytes()];
        for part in framed.into_iter().chain(fields.iter().copied()) {
            hasher.update(&(part.len() as u64).to_be_bytes());
            hasher.update(part);
        }
        Digest(*hasher.finalize().as_bytes())
    }

    pub fn parse(text: &str) -> Result<Digest, IdentityError> {
        let malformed = || IdentityError::MalformedDigest {
            length: text.chars().count(),
        };
        let lowercase_hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
        if text.len() != 64 || !text.bytes().all(lowercase_hex) {
            return Err(malformed());
        }
        let mut bytes = [0u8; 32];
        for (index, pair) in text.as_bytes().chunks(2).enumerate() {
            let pair = std::str::from_utf8(pair).map_err(|_| malformed())?;
            bytes[index] = u8::from_str_radix(pair, 16).map_err(|_| malformed())?;
        }
        Ok(Digest(bytes))
    }
}

impl std::fmt::Display for Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Digest({self})")
    }
}

impl TryFrom<String> for Digest {
    type Error = IdentityError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Digest::parse(&text)
    }
}

impl From<Digest> for String {
    fn from(digest: Digest) -> String {
        digest.to_string()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct WorkKey(String);

impl WorkKey {
    pub fn derive(project: &str, invocation: &InvocationRef) -> Result<WorkKey, IdentityError> {
        let project = non_empty("project", project)?;
        let invocation = invocation.as_str();
        let digest = Digest::of_fields(WORK, &[project.as_bytes(), invocation.as_bytes()]);
        Ok(WorkKey(digest.to_string()))
    }

    pub fn parse(text: &str) -> Result<WorkKey, IdentityError> {
        Digest::parse(text).map(|digest| WorkKey(digest.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn digest(&self) -> Digest {
        Digest::parse(&self.0).expect("a work key holds a digest it was built from")
    }
}

impl TryFrom<String> for WorkKey {
    type Error = IdentityError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        WorkKey::parse(&text)
    }
}

impl From<WorkKey> for String {
    fn from(key: WorkKey) -> String {
        key.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct Direction {
    pub id: String,
    pub authorized: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct RequestKey(pub Digest);

impl RequestKey {
    pub fn derive(
        work: &WorkKey,
        requirements: &str,
        observed: &[Direction],
        selected: &[&str],
    ) -> Result<RequestKey, IdentityError> {
        set(
            "observed direction",
            observed.iter().map(|direction| direction.id.as_str()),
        )?;
        let selected = set("selected direction", selected.iter().copied())?;
        for id in &selected {
            match observed.iter().find(|direction| direction.id == *id) {
                None => return Err(IdentityError::UnobservedDirection(id.to_string())),
                Some(direction) if !direction.authorized => {
                    return Err(IdentityError::UnauthorizedDirection(id.to_string()))
                }
                Some(_) => {}
            }
        }
        let work = work.digest();
        let mut fields: Vec<Vec<u8>> = vec![work.0.to_vec(), requirements.as_bytes().to_vec()];
        fields.extend(framed_set(&selected));
        Ok(RequestKey(digest_of(REQUEST, &fields)))
    }

    pub fn scheduled(
        work: &WorkKey,
        slot: &str,
        observed_input: &Digest,
    ) -> Result<RequestKey, IdentityError> {
        let slot = non_empty("slot", slot)?;
        let work = work.digest();
        Ok(RequestKey(Digest::of_fields(
            SCHEDULED_REQUEST,
            &[&work.0, slot.as_bytes(), &observed_input.0],
        )))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct GenerationId(pub Digest);

impl GenerationId {
    pub fn of(request: &RequestKey) -> GenerationId {
        GenerationId(Digest::of_fields(GENERATION, &[&request.0 .0]))
    }
}

#[derive(
    Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct NodeId(String);

impl NodeId {
    pub fn parse(path: &str) -> Result<NodeId, IdentityError> {
        let legal =
            |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-');
        let segment = |s: &str| !s.is_empty() && s.chars().all(legal);
        match path.split('/').all(segment) {
            true => Ok(NodeId(path.to_string())),
            false => Err(IdentityError::MalformedNodeId(path.to_string())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NodeId {
    type Error = IdentityError;

    fn try_from(path: String) -> Result<Self, Self::Error> {
        NodeId::parse(&path)
    }
}

impl From<NodeId> for String {
    fn from(node: NodeId) -> String {
        node.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct DefinitionContract {
    pub step_kind: String,
    pub input_schema: String,
    pub output_schema: String,
    pub required_facts: Vec<String>,
    pub minimum_authority: String,
    pub acceptance: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct DefinitionDigest(pub Digest);

impl DefinitionDigest {
    pub fn derive(contract: &DefinitionContract) -> Result<DefinitionDigest, IdentityError> {
        let mut fields = vec![
            non_empty("step kind", &contract.step_kind)?,
            non_empty("input schema", &contract.input_schema)?,
            non_empty("output schema", &contract.output_schema)?,
        ]
        .into_iter()
        .map(|field| field.as_bytes().to_vec())
        .collect::<Vec<_>>();
        let facts = set(
            "required fact",
            contract.required_facts.iter().map(String::as_str),
        )?;
        fields.extend(framed_set(&facts));
        fields.push(non_empty("minimum authority", &contract.minimum_authority)?.into());
        fields.push(non_empty("acceptance", &contract.acceptance)?.into());
        Ok(DefinitionDigest(digest_of(DEFINITION, &fields)))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ProducerProfile {
    pub model: String,
    pub reasoning: String,
    pub prompt: String,
    pub tools: Vec<String>,
    pub guides: Vec<String>,
    pub context_policy: String,
    pub feedback: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ProducerDigest(pub Digest);

impl ProducerDigest {
    pub fn derive(profile: &ProducerProfile) -> Result<ProducerDigest, IdentityError> {
        let mut fields: Vec<Vec<u8>> = vec![
            non_empty("model", &profile.model)?.into(),
            non_empty("reasoning", &profile.reasoning)?.into(),
            non_empty("prompt", &profile.prompt)?.into(),
        ];
        let tools = set("tool", profile.tools.iter().map(String::as_str))?;
        fields.extend(framed_set(&tools));
        let guides = set("guide", profile.guides.iter().map(String::as_str))?;
        fields.extend(framed_set(&guides));
        fields.push(non_empty("context policy", &profile.context_policy)?.into());
        fields.push(non_empty("feedback", &profile.feedback)?.into());
        Ok(ProducerDigest(digest_of(PRODUCER, &fields)))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub struct NodeKey {
    pub generation: GenerationId,
    pub node: NodeId,
    pub definition: DefinitionDigest,
    pub input: Digest,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub struct FactBinding {
    pub source: String,
    pub revision: String,
    pub digest: Digest,
}

impl FactBinding {
    pub fn observe(
        source: &str,
        revision: &str,
        content: &[u8],
    ) -> Result<FactBinding, IdentityError> {
        let source = non_empty("fact source", source)?;
        let revision = non_empty("fact revision", revision)?;
        Ok(FactBinding {
            source: source.to_string(),
            revision: revision.to_string(),
            digest: Digest::of_fields(FACT, &[source.as_bytes(), content]),
        })
    }

    pub fn retains(&self, current: &FactBinding) -> Result<bool, IdentityError> {
        match self.source == current.source {
            true => Ok(self.digest == current.digest),
            false => Err(IdentityError::FactSourceMismatch {
                bound: self.source.clone(),
                current: current.source.clone(),
            }),
        }
    }
}

fn non_empty<'a>(field: &'static str, value: &'a str) -> Result<&'a str, IdentityError> {
    match value.is_empty() {
        true => Err(IdentityError::EmptyField(field)),
        false => Ok(value),
    }
}

fn set<'a>(
    field: &'static str,
    entries: impl Iterator<Item = &'a str>,
) -> Result<BTreeSet<&'a str>, IdentityError> {
    let mut seen = BTreeSet::new();
    for entry in entries {
        non_empty(field, entry)?;
        if !seen.insert(entry) {
            return Err(IdentityError::DuplicateEntry {
                field,
                entry: entry.to_string(),
            });
        }
    }
    Ok(seen)
}

fn framed_set(entries: &BTreeSet<&str>) -> Vec<Vec<u8>> {
    std::iter::once((entries.len() as u64).to_be_bytes().to_vec())
        .chain(entries.iter().map(|entry| entry.as_bytes().to_vec()))
        .collect()
}

fn digest_of(domain: &str, fields: &[Vec<u8>]) -> Digest {
    let fields: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    Digest::of_fields(domain, &fields)
}
