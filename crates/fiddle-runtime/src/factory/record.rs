use std::collections::BTreeSet;

use fiddle_core::{
    BudgetLimits, Digest, FactBinding, GenerationId, NodeKey, ProducerDigest, RequestKey, Spent,
    WorkKey,
};

use super::artifact::ArtifactRef;
use super::budget::Reservation;
use super::claim::{ClaimPhase, DispatchBar};

pub const RECORD_SCHEMA: &str = "fiddle.record.v1";
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;

const OUTPUT_ENTRY: &str = "record.output";
const SLOT_ENTRY: &str = "record.slot";

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum RecordError {
    #[error("the record holds {size} bytes; the limit is {limit} bytes")]
    TooLarge { size: usize, limit: usize },

    #[error("the record schema `{0}` is not supported; this runtime reads `{RECORD_SCHEMA}`")]
    UnsupportedSchema(String),

    #[error("the record is not a {RECORD_SCHEMA} document: {0}")]
    Malformed(String),

    #[error(
        "the generation entry {id} does not belong to its request; \
         the generation of that request is {expected}"
    )]
    GenerationMismatch { id: Digest, expected: Digest },

    #[error("the record holds the {collection} entry {id} more than once")]
    DuplicateEntry {
        collection: &'static str,
        id: Digest,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationEntry {
    pub id: GenerationId,
    pub request: RequestKey,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputBinding {
    pub key: NodeKey,
    pub producer: ProducerDigest,
    pub facts: Vec<FactBinding>,
    pub artifacts: Vec<ArtifactRef>,
    pub evidence: Vec<String>,
}

impl OutputBinding {
    pub fn id(&self) -> Digest {
        let key = &self.key;
        Digest::of_fields(
            OUTPUT_ENTRY,
            &[
                &key.generation.0 .0,
                key.node.as_str().as_bytes(),
                &key.definition.0 .0,
                &key.input.0,
            ],
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseEntry {
    pub generation: GenerationId,
    pub owner: String,
    pub epoch: u64,
    pub expires_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Implementation,
    Verification,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    Measured,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settlement {
    pub basis: Basis,
    pub charged: Spent,
    pub overrun: Option<Spent>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReservationEntry {
    pub id: Digest,
    pub generation: GenerationId,
    pub epoch: u64,
    pub purpose: Purpose,
    pub allowance: Reservation,
    pub settlement: Option<Settlement>,
}

impl ReservationEntry {
    pub fn charged(&self) -> Spent {
        self.settlement
            .as_ref()
            .map_or_else(|| self.allowance.spent(), |settled| settled.charged)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Amendment {
    pub operator: String,
    pub reason: String,
    pub limits: BudgetLimits,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountEntry {
    pub generation: GenerationId,
    pub limits: BudgetLimits,
    pub verification: Spent,
    pub amendments: Vec<Amendment>,
}

impl AccountEntry {
    pub fn effective(&self) -> &BudgetLimits {
        self.amendments
            .last()
            .map_or(&self.limits, |amendment| &amendment.limits)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimEntry {
    pub id: Digest,
    pub operation: String,
    pub resource: String,
    pub payload: Digest,
    pub approval: Option<Digest>,
    pub epoch: u64,
    pub phase: ClaimPhase,
    pub receipt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar: Option<DispatchBar>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SlotRecord {
    Accepted { output: Digest },
    Rejected { reason: String },
    Cancelled { reason: String },
}

impl SlotRecord {
    pub fn is_settled(&self) -> bool {
        matches!(
            self,
            SlotRecord::Accepted { .. } | SlotRecord::Rejected { .. }
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotEntry {
    pub key: NodeKey,
    pub epoch: u64,
    pub outcome: SlotRecord,
}

impl SlotEntry {
    pub fn id(&self) -> Digest {
        let key = &self.key;
        Digest::of_fields(
            SLOT_ENTRY,
            &[
                &key.generation.0 .0,
                key.node.as_str().as_bytes(),
                &key.definition.0 .0,
                &key.input.0,
            ],
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkRecord {
    pub schema: String,
    pub work: WorkKey,
    pub generations: Vec<GenerationEntry>,
    pub outputs: Vec<OutputBinding>,
    pub leases: Vec<LeaseEntry>,
    pub reservations: Vec<ReservationEntry>,
    pub claims: Vec<ClaimEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<AccountEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<SlotEntry>,
}

#[derive(serde::Deserialize)]
struct Envelope {
    schema: String,
}

impl WorkRecord {
    pub fn empty(work: WorkKey) -> WorkRecord {
        WorkRecord {
            schema: RECORD_SCHEMA.to_string(),
            work,
            generations: vec![],
            outputs: vec![],
            leases: vec![],
            reservations: vec![],
            claims: vec![],
            accounts: vec![],
            slots: vec![],
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<WorkRecord, RecordError> {
        bounded(bytes.len())?;
        let envelope: Envelope = serde_json::from_slice(bytes)
            .map_err(|error| RecordError::Malformed(error.to_string()))?;
        if envelope.schema != RECORD_SCHEMA {
            return Err(RecordError::UnsupportedSchema(envelope.schema));
        }
        let record: WorkRecord = serde_json::from_slice(bytes)
            .map_err(|error| RecordError::Malformed(error.to_string()))?;
        record.validate()?;
        Ok(record)
    }

    pub fn encode(&self) -> Result<Vec<u8>, RecordError> {
        if self.schema != RECORD_SCHEMA {
            return Err(RecordError::UnsupportedSchema(self.schema.clone()));
        }
        self.validate()?;
        let bytes =
            serde_json::to_vec(self).map_err(|error| RecordError::Malformed(error.to_string()))?;
        bounded(bytes.len())?;
        Ok(bytes)
    }

    fn validate(&self) -> Result<(), RecordError> {
        for entry in &self.generations {
            let expected = GenerationId::of(&entry.request);
            if entry.id != expected {
                return Err(RecordError::GenerationMismatch {
                    id: entry.id.0,
                    expected: expected.0,
                });
            }
        }
        unique(
            "generation",
            self.generations.iter().map(|entry| entry.id.0),
        )?;
        unique("output", self.outputs.iter().map(OutputBinding::id))?;
        unique("lease", self.leases.iter().map(|entry| entry.generation.0))?;
        unique(
            "reservation",
            self.reservations.iter().map(|entry| entry.id),
        )?;
        unique("claim", self.claims.iter().map(|entry| entry.id))?;
        unique(
            "account",
            self.accounts.iter().map(|entry| entry.generation.0),
        )?;
        unique("slot", self.slots.iter().map(SlotEntry::id))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordHead {
    revision: String,
    record: WorkRecord,
}

impl RecordHead {
    pub(crate) fn new(revision: String, record: WorkRecord) -> RecordHead {
        RecordHead { revision, record }
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }

    pub fn record(&self) -> &WorkRecord {
        &self.record
    }

    pub fn into_record(self) -> WorkRecord {
        self.record
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum CompareResult {
    Stored(RecordHead),
    Conflict { current: Option<String> },
}

fn bounded(size: usize) -> Result<(), RecordError> {
    match size > MAX_RECORD_BYTES {
        true => Err(RecordError::TooLarge {
            size,
            limit: MAX_RECORD_BYTES,
        }),
        false => Ok(()),
    }
}

fn unique(collection: &'static str, ids: impl Iterator<Item = Digest>) -> Result<(), RecordError> {
    let mut seen = BTreeSet::new();
    for id in ids {
        if !seen.insert(id) {
            return Err(RecordError::DuplicateEntry { collection, id });
        }
    }
    Ok(())
}
