use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use std::collections::BTreeSet;

pub const MAX_RECORDS: usize = 1000;
pub const MAX_BODY_BYTES: usize = 4 << 20;
pub const MAX_USAGE_LINES: usize = 32;
pub const MAX_REFS_PER_ROLE: usize = 64;
pub const MAX_REF_BYTES: usize = 256;
pub const MAX_NOTE_BYTES: usize = 4096;
pub const MAX_PAYLOAD_BYTES: usize = 16 << 10;
pub const MAX_NAME_CHARS: usize = 64;
pub const MAX_HARNESS_CHARS: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum LedgerRecordError {
    #[error("{value:?} is not a hyphenated RFC 4122 UUID")]
    InvalidUuid { value: String },

    #[error("{value:?} is not a declared name: lowercase letters, digits and hyphens, starting with a letter, at most 64 characters")]
    InvalidName { value: String },

    #[error("{value:?} is not an RFC 3339 UTC timestamp with a Z suffix")]
    InvalidTimestamp { value: String },

    #[error("{value:?} is not a ref of the form system:key")]
    InvalidRef { value: String },

    #[error("a ref holds {bytes} bytes; the ledger accepts at most 256")]
    RefTooLong { bytes: usize },

    #[error("a ref role holds {count} refs; the ledger accepts at most 64")]
    TooManyRefs { count: usize },

    #[error("a ref role holds no refs; a present role needs at least one")]
    EmptyRefList,

    #[error("a state change names no refs in any role")]
    NoRefs,

    #[error("notes hold {bytes} bytes; the ledger accepts at most 4096")]
    NotesTooLong { bytes: usize },

    #[error("a harness name holds {chars} characters; the ledger accepts at most 64")]
    HarnessTooLong { chars: usize },

    #[error("a run event payload encodes to {bytes} bytes; the ledger accepts at most 16384")]
    PayloadTooLarge { bytes: usize },

    #[error("reported_cost {value} is not a finite, non-negative USD amount")]
    InvalidCost { value: String },

    #[error(
        "the usage line for {model:?} counts no input, output, cache-read or cache-write tokens"
    )]
    UsageWithoutTokens { model: String },

    #[error("a run reports {count} usage lines; the ledger accepts at most 32")]
    TooManyUsageLines { count: usize },

    #[error("two usage lines share model {model:?}; the ledger accepts one line per model")]
    DuplicateModel { model: String },

    #[error("a {kind} state change requires {field}")]
    StateFieldMissing {
        kind: &'static str,
        field: &'static str,
    },

    #[error("a {kind} state change does not carry {field}")]
    StateFieldNotAllowed {
        kind: &'static str,
        field: &'static str,
    },

    #[error("a batch holds {count} records; the ledger accepts at most 1000")]
    TooManyRecords { count: usize },

    #[error("the batch body encodes to {bytes} bytes; the ledger accepts at most 4194304")]
    BodyTooLarge { bytes: usize },

    #[error("could not encode the batch body: {source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
}

macro_rules! string_wire {
    ($type:ident, $build:expr) => {
        impl TryFrom<String> for $type {
            type Error = LedgerRecordError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                $build(value)
            }
        }

        impl From<$type> for String {
            fn from(value: $type) -> Self {
                value.0
            }
        }
    };
}

string_wire!(RecordId, |value: String| RecordId::parse(&value));
string_wire!(Name, |value: String| Name::parse(&value));
string_wire!(Timestamp, |value: String| Timestamp::parse(&value));
string_wire!(Ref, |value: String| Ref::parse(&value));
string_wire!(Notes, Notes::new);
string_wire!(Harness, Harness::new);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RecordId(String);

impl RecordId {
    pub fn parse(value: &str) -> Result<Self, LedgerRecordError> {
        let bytes = value.as_bytes();
        let shaped = bytes.len() == 36
            && bytes.iter().enumerate().all(|(at, byte)| match at {
                8 | 13 | 18 | 23 => *byte == b'-',
                _ => byte.is_ascii_hexdigit(),
            });
        if shaped {
            Ok(RecordId(value.to_string()))
        } else {
            Err(LedgerRecordError::InvalidUuid {
                value: value.to_string(),
            })
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Name(String);

impl Name {
    pub fn parse(value: &str) -> Result<Self, LedgerRecordError> {
        let mut chars = value.chars();
        let leads = chars.next().is_some_and(|first| first.is_ascii_lowercase());
        let follows = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if leads && follows && value.chars().count() <= MAX_NAME_CHARS {
            Ok(Name(value.to_string()))
        } else {
            Err(LedgerRecordError::InvalidName {
                value: value.to_string(),
            })
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Timestamp(String);

impl Timestamp {
    pub fn parse(value: &str) -> Result<Self, LedgerRecordError> {
        let utc = value.ends_with('Z') && value.as_bytes().get(10) == Some(&b'T');
        let parsed =
            time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339);
        if utc && parsed.is_ok() {
            Ok(Timestamp(value.to_string()))
        } else {
            Err(LedgerRecordError::InvalidTimestamp {
                value: value.to_string(),
            })
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Ref(String);

impl Ref {
    pub fn parse(value: &str) -> Result<Self, LedgerRecordError> {
        let invalid = || LedgerRecordError::InvalidRef {
            value: value.to_string(),
        };
        let (system, key) = value.split_once(':').ok_or_else(invalid)?;
        let system_shaped = system
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_lowercase())
            && system
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        if !system_shaped || key.is_empty() || key.contains('\n') {
            return Err(invalid());
        }
        if value.len() > MAX_REF_BYTES {
            return Err(LedgerRecordError::RefTooLong { bytes: value.len() });
        }
        Ok(Ref(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<Ref>", into = "Vec<Ref>")]
pub struct RefList(Vec<Ref>);

impl RefList {
    pub fn new(refs: Vec<Ref>) -> Result<Self, LedgerRecordError> {
        if refs.is_empty() {
            return Err(LedgerRecordError::EmptyRefList);
        }
        if refs.len() > MAX_REFS_PER_ROLE {
            return Err(LedgerRecordError::TooManyRefs { count: refs.len() });
        }
        Ok(RefList(refs))
    }

    pub fn refs(&self) -> &[Ref] {
        &self.0
    }
}

impl TryFrom<Vec<Ref>> for RefList {
    type Error = LedgerRecordError;

    fn try_from(refs: Vec<Ref>) -> Result<Self, Self::Error> {
        RefList::new(refs)
    }
}

impl From<RefList> for Vec<Ref> {
    fn from(list: RefList) -> Self {
        list.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RefsWire", into = "RefsWire")]
pub struct Refs {
    derived_from: Option<RefList>,
    produced: Option<RefList>,
    touched: Option<RefList>,
}

impl Refs {
    pub fn new(
        derived_from: Option<RefList>,
        produced: Option<RefList>,
        touched: Option<RefList>,
    ) -> Result<Self, LedgerRecordError> {
        if derived_from.is_none() && produced.is_none() && touched.is_none() {
            return Err(LedgerRecordError::NoRefs);
        }
        Ok(Refs {
            derived_from,
            produced,
            touched,
        })
    }

    pub fn derived_from(&self) -> Option<&RefList> {
        self.derived_from.as_ref()
    }

    pub fn produced(&self) -> Option<&RefList> {
        self.produced.as_ref()
    }

    pub fn touched(&self) -> Option<&RefList> {
        self.touched.as_ref()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefsWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    derived_from: Option<RefList>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    produced: Option<RefList>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    touched: Option<RefList>,
}

impl TryFrom<RefsWire> for Refs {
    type Error = LedgerRecordError;

    fn try_from(wire: RefsWire) -> Result<Self, Self::Error> {
        Refs::new(wire.derived_from, wire.produced, wire.touched)
    }
}

impl From<Refs> for RefsWire {
    fn from(refs: Refs) -> Self {
        RefsWire {
            derived_from: refs.derived_from,
            produced: refs.produced,
            touched: refs.touched,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Notes(String);

impl Notes {
    pub fn new(text: impl Into<String>) -> Result<Self, LedgerRecordError> {
        let text = text.into();
        if text.len() > MAX_NOTE_BYTES {
            return Err(LedgerRecordError::NotesTooLong { bytes: text.len() });
        }
        Ok(Notes(text))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Harness(String);

impl Harness {
    pub fn new(name: impl Into<String>) -> Result<Self, LedgerRecordError> {
        let name = name.into();
        let chars = name.chars().count();
        if chars > MAX_HARNESS_CHARS {
            return Err(LedgerRecordError::HarnessTooLong { chars });
        }
        Ok(Harness(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    Schedule,
    Event,
    Manual,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Value", into = "Value")]
pub struct EventPayload(Value);

impl EventPayload {
    pub fn new(payload: Value) -> Result<Self, LedgerRecordError> {
        let bytes = server_encoded_len(&payload);
        if bytes > MAX_PAYLOAD_BYTES {
            return Err(LedgerRecordError::PayloadTooLarge { bytes });
        }
        Ok(EventPayload(payload))
    }

    pub fn value(&self) -> &Value {
        &self.0
    }
}

impl TryFrom<Value> for EventPayload {
    type Error = LedgerRecordError;

    fn try_from(payload: Value) -> Result<Self, Self::Error> {
        EventPayload::new(payload)
    }
}

impl From<EventPayload> for Value {
    fn from(payload: EventPayload) -> Self {
        payload.0
    }
}

fn server_encoded_len(payload: &Value) -> usize {
    let encoded = payload.to_string();
    let html_escapes = encoded
        .bytes()
        .filter(|b| matches!(b, b'<' | b'>' | b'&'))
        .count();
    let separator_escapes = encoded
        .chars()
        .filter(|c| matches!(c, '\u{2028}' | '\u{2029}'))
        .count();
    encoded.len() + 5 * html_escapes + 3 * separator_escapes
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Number", into = "Number")]
pub struct ReportedCost(Number);

impl ReportedCost {
    pub fn new(usd: f64) -> Result<Self, LedgerRecordError> {
        let number = Number::from_f64(usd).ok_or_else(|| LedgerRecordError::InvalidCost {
            value: usd.to_string(),
        })?;
        ReportedCost::try_from(number)
    }

    pub fn usd(&self) -> f64 {
        self.0.as_f64().unwrap_or_default()
    }
}

impl TryFrom<Number> for ReportedCost {
    type Error = LedgerRecordError;

    fn try_from(number: Number) -> Result<Self, Self::Error> {
        match number.as_f64() {
            Some(usd) if usd.is_finite() && usd >= 0.0 => Ok(ReportedCost(number)),
            _ => Err(LedgerRecordError::InvalidCost {
                value: number.to_string(),
            }),
        }
    }
}

impl From<ReportedCost> for Number {
    fn from(cost: ReportedCost) -> Self {
        cost.0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageCounts {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub calls: Option<u64>,
    pub web_search_requests: Option<u64>,
    pub reported_cost: Option<ReportedCost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "UsageLineWire", into = "UsageLineWire")]
pub struct UsageLine {
    model: String,
    counts: UsageCounts,
}

impl UsageLine {
    pub fn new(model: impl Into<String>, counts: UsageCounts) -> Result<Self, LedgerRecordError> {
        let model = model.into();
        let counts_tokens = counts.input_tokens.is_some()
            || counts.output_tokens.is_some()
            || counts.cache_read_tokens.is_some()
            || counts.cache_write_tokens.is_some();
        if !counts_tokens {
            return Err(LedgerRecordError::UsageWithoutTokens { model });
        }
        Ok(UsageLine { model, counts })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn counts(&self) -> &UsageCounts {
        &self.counts
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UsageLineWire {
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web_search_requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reported_cost: Option<ReportedCost>,
}

impl TryFrom<UsageLineWire> for UsageLine {
    type Error = LedgerRecordError;

    fn try_from(wire: UsageLineWire) -> Result<Self, Self::Error> {
        UsageLine::new(
            wire.model,
            UsageCounts {
                input_tokens: wire.input_tokens,
                output_tokens: wire.output_tokens,
                cache_read_tokens: wire.cache_read_tokens,
                cache_write_tokens: wire.cache_write_tokens,
                calls: wire.calls,
                web_search_requests: wire.web_search_requests,
                reported_cost: wire.reported_cost,
            },
        )
    }
}

impl From<UsageLine> for UsageLineWire {
    fn from(line: UsageLine) -> Self {
        let counts = line.counts;
        UsageLineWire {
            model: line.model,
            input_tokens: counts.input_tokens,
            output_tokens: counts.output_tokens,
            cache_read_tokens: counts.cache_read_tokens,
            cache_write_tokens: counts.cache_write_tokens,
            calls: counts.calls,
            web_search_requests: counts.web_search_requests,
            reported_cost: counts.reported_cost,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<UsageLine>", into = "Vec<UsageLine>")]
pub struct Usage(Vec<UsageLine>);

impl Usage {
    pub fn new(lines: Vec<UsageLine>) -> Result<Self, LedgerRecordError> {
        if lines.len() > MAX_USAGE_LINES {
            return Err(LedgerRecordError::TooManyUsageLines { count: lines.len() });
        }
        let mut models = BTreeSet::new();
        for line in &lines {
            if !models.insert(line.model()) {
                return Err(LedgerRecordError::DuplicateModel {
                    model: line.model().to_string(),
                });
            }
        }
        Ok(Usage(lines))
    }

    pub fn lines(&self) -> &[UsageLine] {
        &self.0
    }
}

impl TryFrom<Vec<UsageLine>> for Usage {
    type Error = LedgerRecordError;

    fn try_from(lines: Vec<UsageLine>) -> Result<Self, Self::Error> {
        Usage::new(lines)
    }
}

impl From<Usage> for Vec<UsageLine> {
    fn from(usage: Usage) -> Self {
        usage.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunStarted {
    pub id: RecordId,
    pub actor: Name,
    pub run_id: RecordId,
    pub occurred_at: Timestamp,
    pub harness: Harness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Trigger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunFinished {
    pub id: RecordId,
    pub actor: Name,
    pub run_id: RecordId,
    pub occurred_at: Timestamp,
    pub outcome: Name,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<Notes>,
    pub usage: Usage,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunEvent {
    pub id: RecordId,
    pub actor: Name,
    pub run_id: RecordId,
    pub occurred_at: Timestamp,
    pub kind: String,
    pub payload: EventPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateChange {
    EnteredQueue { queue: Name },
    LeftQueue { queue: Name },
    CheckPassed { queue: Name, rule: Ref },
    CheckFailed { queue: Name, rule: Option<Ref> },
    CheckpointReached { queue: Name, checkpoint: String },
    Halted { queue: Name },
    Filed { queue: Name },
    Shipped { queue: Option<Name> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "StateChangedWire", into = "StateChangedWire")]
pub struct StateChanged {
    pub id: RecordId,
    pub run_id: RecordId,
    pub occurred_at: Timestamp,
    pub change: StateChange,
    pub refs: Refs,
    pub notes: Option<Notes>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StateKind {
    EnteredQueue,
    LeftQueue,
    CheckPassed,
    CheckFailed,
    CheckpointReached,
    Halted,
    Filed,
    Shipped,
}

impl StateKind {
    fn name(self) -> &'static str {
        match self {
            StateKind::EnteredQueue => "entered_queue",
            StateKind::LeftQueue => "left_queue",
            StateKind::CheckPassed => "check_passed",
            StateKind::CheckFailed => "check_failed",
            StateKind::CheckpointReached => "checkpoint_reached",
            StateKind::Halted => "halted",
            StateKind::Filed => "filed",
            StateKind::Shipped => "shipped",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateChangedWire {
    id: RecordId,
    run_id: RecordId,
    occurred_at: Timestamp,
    kind: StateKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queue: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule: Option<Ref>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint: Option<String>,
    refs: Refs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notes: Option<Notes>,
}

impl TryFrom<StateChangedWire> for StateChanged {
    type Error = LedgerRecordError;

    fn try_from(wire: StateChangedWire) -> Result<Self, Self::Error> {
        let kind = wire.kind.name();
        let missing = |field| LedgerRecordError::StateFieldMissing { kind, field };
        let refuse = |present: bool, field| {
            if present {
                Err(LedgerRecordError::StateFieldNotAllowed { kind, field })
            } else {
                Ok(())
            }
        };
        let checks = matches!(wire.kind, StateKind::CheckPassed | StateKind::CheckFailed);
        refuse(!checks && wire.rule.is_some(), "rule")?;
        refuse(
            wire.kind != StateKind::CheckpointReached && wire.checkpoint.is_some(),
            "checkpoint",
        )?;

        let queue = wire.queue;
        let queued = || queue.clone().ok_or_else(|| missing("queue"));
        let change = match wire.kind {
            StateKind::EnteredQueue => StateChange::EnteredQueue { queue: queued()? },
            StateKind::LeftQueue => StateChange::LeftQueue { queue: queued()? },
            StateKind::CheckPassed => StateChange::CheckPassed {
                queue: queued()?,
                rule: wire.rule.ok_or_else(|| missing("rule"))?,
            },
            StateKind::CheckFailed => StateChange::CheckFailed {
                queue: queued()?,
                rule: wire.rule,
            },
            StateKind::CheckpointReached => StateChange::CheckpointReached {
                queue: queued()?,
                checkpoint: wire.checkpoint.ok_or_else(|| missing("checkpoint"))?,
            },
            StateKind::Halted => StateChange::Halted { queue: queued()? },
            StateKind::Filed => StateChange::Filed { queue: queued()? },
            StateKind::Shipped => StateChange::Shipped {
                queue: queue.clone(),
            },
        };
        Ok(StateChanged {
            id: wire.id,
            run_id: wire.run_id,
            occurred_at: wire.occurred_at,
            change,
            refs: wire.refs,
            notes: wire.notes,
        })
    }
}

impl From<StateChanged> for StateChangedWire {
    fn from(record: StateChanged) -> Self {
        let (kind, queue, rule, checkpoint) = match record.change {
            StateChange::EnteredQueue { queue } => {
                (StateKind::EnteredQueue, Some(queue), None, None)
            }
            StateChange::LeftQueue { queue } => (StateKind::LeftQueue, Some(queue), None, None),
            StateChange::CheckPassed { queue, rule } => {
                (StateKind::CheckPassed, Some(queue), Some(rule), None)
            }
            StateChange::CheckFailed { queue, rule } => {
                (StateKind::CheckFailed, Some(queue), rule, None)
            }
            StateChange::CheckpointReached { queue, checkpoint } => (
                StateKind::CheckpointReached,
                Some(queue),
                None,
                Some(checkpoint),
            ),
            StateChange::Halted { queue } => (StateKind::Halted, Some(queue), None, None),
            StateChange::Filed { queue } => (StateKind::Filed, Some(queue), None, None),
            StateChange::Shipped { queue } => (StateKind::Shipped, queue, None, None),
        };
        StateChangedWire {
            id: record.id,
            run_id: record.run_id,
            occurred_at: record.occurred_at,
            kind,
            queue,
            rule,
            checkpoint,
            refs: record.refs,
            notes: record.notes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WriteRecord {
    #[serde(rename = "run.started")]
    RunStarted(RunStarted),
    #[serde(rename = "run.finished")]
    RunFinished(RunFinished),
    #[serde(rename = "state.changed")]
    StateChanged(StateChanged),
    #[serde(rename = "run.event")]
    RunEvent(RunEvent),
}

impl WriteRecord {
    pub fn id(&self) -> &RecordId {
        match self {
            WriteRecord::RunStarted(record) => &record.id,
            WriteRecord::RunFinished(record) => &record.id,
            WriteRecord::StateChanged(record) => &record.id,
            WriteRecord::RunEvent(record) => &record.id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "WriteBatchWire", into = "WriteBatchWire")]
pub struct WriteBatch {
    records: Vec<WriteRecord>,
}

impl WriteBatch {
    pub fn new(records: Vec<WriteRecord>) -> Result<Self, LedgerRecordError> {
        if records.len() > MAX_RECORDS {
            return Err(LedgerRecordError::TooManyRecords {
                count: records.len(),
            });
        }
        Ok(WriteBatch { records })
    }

    pub fn records(&self) -> &[WriteRecord] {
        &self.records
    }

    pub fn encode(&self) -> Result<Vec<u8>, LedgerRecordError> {
        let body = serde_json::to_vec(&WriteBatchRef {
            records: &self.records,
        })
        .map_err(|source| LedgerRecordError::Encode { source })?;
        if body.len() > MAX_BODY_BYTES {
            return Err(LedgerRecordError::BodyTooLarge { bytes: body.len() });
        }
        Ok(body)
    }
}

#[derive(Serialize)]
struct WriteBatchRef<'a> {
    records: &'a [WriteRecord],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteBatchWire {
    records: Vec<WriteRecord>,
}

impl TryFrom<WriteBatchWire> for WriteBatch {
    type Error = LedgerRecordError;

    fn try_from(wire: WriteBatchWire) -> Result<Self, Self::Error> {
        WriteBatch::new(wire.records)
    }
}

impl From<WriteBatch> for WriteBatchWire {
    fn from(batch: WriteBatch) -> Self {
        WriteBatchWire {
            records: batch.records,
        }
    }
}
