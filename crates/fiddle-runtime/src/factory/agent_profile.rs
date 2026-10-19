use std::collections::BTreeSet;

use rig_agent::agent::OutputMode;
use rig_core::completion::message::ToolChoice;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use super::budget::{CacheReport, ProviderContract, ReasoningReport, UsageShape};
use crate::agent::account::Metering;
use crate::agent::Ability;
use crate::gateway::Protocol;

pub const TERMINAL: &str = "terminal";

pub const PAYLOAD: &str = "payload";

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TerminalKind {
    Finished,
    NoChange,
    NeedsInput,
    Rejected,
}

impl TerminalKind {
    pub const ALL: [TerminalKind; 4] = [
        TerminalKind::Finished,
        TerminalKind::NoChange,
        TerminalKind::NeedsInput,
        TerminalKind::Rejected,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            TerminalKind::Finished => "finished",
            TerminalKind::NoChange => "no_change",
            TerminalKind::NeedsInput => "needs_input",
            TerminalKind::Rejected => "rejected",
        }
    }

    fn named(name: &str) -> Option<TerminalKind> {
        TerminalKind::ALL
            .into_iter()
            .find(|kind| kind.as_str() == name)
    }
}

impl std::fmt::Display for TerminalKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub trait TerminalPayloads: Send + Sync + 'static {
    type Finished: Payload;
    type NoChange: Payload;
    type NeedsInput: Payload;
    type Rejected: Payload;
}

pub trait Payload:
    Serialize + DeserializeOwned + JsonSchema + Clone + std::fmt::Debug + PartialEq + Send + Sync
{
}

impl<T> Payload for T where
    T: Serialize
        + DeserializeOwned
        + JsonSchema
        + Clone
        + std::fmt::Debug
        + PartialEq
        + Send
        + Sync
{
}

pub enum Terminal<P: TerminalPayloads> {
    Finished(P::Finished),
    NoChange(P::NoChange),
    NeedsInput(P::NeedsInput),
    Rejected(P::Rejected),
}

impl<P: TerminalPayloads> Clone for Terminal<P> {
    fn clone(&self) -> Self {
        match self {
            Terminal::Finished(payload) => Terminal::Finished(payload.clone()),
            Terminal::NoChange(payload) => Terminal::NoChange(payload.clone()),
            Terminal::NeedsInput(payload) => Terminal::NeedsInput(payload.clone()),
            Terminal::Rejected(payload) => Terminal::Rejected(payload.clone()),
        }
    }
}

impl<P: TerminalPayloads> PartialEq for Terminal<P> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Terminal::Finished(left), Terminal::Finished(right)) => left == right,
            (Terminal::NoChange(left), Terminal::NoChange(right)) => left == right,
            (Terminal::NeedsInput(left), Terminal::NeedsInput(right)) => left == right,
            (Terminal::Rejected(left), Terminal::Rejected(right)) => left == right,
            _ => false,
        }
    }
}

impl<P: TerminalPayloads> std::fmt::Debug for Terminal<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Terminal::Finished(payload) => f.debug_tuple("Finished").field(payload).finish(),
            Terminal::NoChange(payload) => f.debug_tuple("NoChange").field(payload).finish(),
            Terminal::NeedsInput(payload) => f.debug_tuple("NeedsInput").field(payload).finish(),
            Terminal::Rejected(payload) => f.debug_tuple("Rejected").field(payload).finish(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum TerminalError {
    #[error("the answer is empty")]
    Empty,

    #[error("the answer is not one JSON object")]
    NotAnObject,

    #[error("the answer names no terminal in its `{TERMINAL}` field")]
    Unnamed,

    #[error(
        "the answer names a terminal that is not finished, no_change, needs_input or rejected"
    )]
    Unknown,

    #[error("the answer carries a field other than `{TERMINAL}` and `{PAYLOAD}`")]
    ExtraField,

    #[error("the {0} answer carries no `{PAYLOAD}`")]
    NoPayload(TerminalKind),

    #[error("the {0} payload does not match the schema of a {0} payload")]
    Payload(TerminalKind),
}

impl<P: TerminalPayloads> Terminal<P> {
    pub fn kind(&self) -> TerminalKind {
        match self {
            Terminal::Finished(_) => TerminalKind::Finished,
            Terminal::NoChange(_) => TerminalKind::NoChange,
            Terminal::NeedsInput(_) => TerminalKind::NeedsInput,
            Terminal::Rejected(_) => TerminalKind::Rejected,
        }
    }

    pub fn to_value(&self) -> Result<Value, serde_json::Error> {
        let payload = match self {
            Terminal::Finished(payload) => serde_json::to_value(payload)?,
            Terminal::NoChange(payload) => serde_json::to_value(payload)?,
            Terminal::NeedsInput(payload) => serde_json::to_value(payload)?,
            Terminal::Rejected(payload) => serde_json::to_value(payload)?,
        };
        Ok(serde_json::json!({ TERMINAL: self.kind().as_str(), PAYLOAD: payload }))
    }

    pub fn schema() -> Schema {
        let mut generator = SchemaGenerator::default();
        let branches = vec![
            branch(
                TerminalKind::Finished,
                P::Finished::json_schema(&mut generator),
            ),
            branch(
                TerminalKind::NoChange,
                P::NoChange::json_schema(&mut generator),
            ),
            branch(
                TerminalKind::NeedsInput,
                P::NeedsInput::json_schema(&mut generator),
            ),
            branch(
                TerminalKind::Rejected,
                P::Rejected::json_schema(&mut generator),
            ),
        ];
        let definitions = generator.take_definitions(true);
        let mut schema = schemars::json_schema!({
            "title": "Terminal",
            "type": "object",
            "anyOf": branches,
        });
        if !definitions.is_empty() {
            schema.insert("$defs".to_string(), Value::Object(definitions));
        }
        schema
    }

    pub fn parse(answered: &str) -> Result<Terminal<P>, TerminalError> {
        if answered.trim().is_empty() {
            return Err(TerminalError::Empty);
        }
        let Ok(Value::Object(mut fields)) =
            serde_json::from_str::<Value>(crate::agent::unfenced(answered))
        else {
            return Err(TerminalError::NotAnObject);
        };
        let kind = match fields.remove(TERMINAL) {
            Some(Value::String(name)) => {
                TerminalKind::named(&name).ok_or(TerminalError::Unknown)?
            }
            Some(_) => return Err(TerminalError::Unknown),
            None => return Err(TerminalError::Unnamed),
        };
        let payload = fields
            .remove(PAYLOAD)
            .ok_or(TerminalError::NoPayload(kind))?;
        if !fields.is_empty() {
            return Err(TerminalError::ExtraField);
        }
        let refused = |_| TerminalError::Payload(kind);
        Ok(match kind {
            TerminalKind::Finished => {
                Terminal::Finished(serde_json::from_value(payload).map_err(refused)?)
            }
            TerminalKind::NoChange => {
                Terminal::NoChange(serde_json::from_value(payload).map_err(refused)?)
            }
            TerminalKind::NeedsInput => {
                Terminal::NeedsInput(serde_json::from_value(payload).map_err(refused)?)
            }
            TerminalKind::Rejected => {
                Terminal::Rejected(serde_json::from_value(payload).map_err(refused)?)
            }
        })
    }
}

fn branch(kind: TerminalKind, payload: Schema) -> Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": [TERMINAL, PAYLOAD],
        "properties": {
            TERMINAL: { "const": kind.as_str() },
            PAYLOAD: payload,
        },
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ToolChoiceMode {
    Auto,
    None,
    Required,
}

impl ToolChoiceMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            ToolChoiceMode::Auto => "auto",
            ToolChoiceMode::None => "none",
            ToolChoiceMode::Required => "required",
        }
    }

    pub const fn forces_a_tool(self) -> bool {
        match self {
            ToolChoiceMode::Auto | ToolChoiceMode::None => false,
            ToolChoiceMode::Required => true,
        }
    }

    pub fn choice(self) -> ToolChoice {
        match self {
            ToolChoiceMode::Auto => ToolChoice::Auto,
            ToolChoiceMode::None => ToolChoice::None,
            ToolChoiceMode::Required => ToolChoice::Required,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum OutputProtocol {
    Native,
    Prompted,
}

impl OutputProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            OutputProtocol::Native => "native",
            OutputProtocol::Prompted => "prompted",
        }
    }

    pub fn mode(self) -> OutputMode {
        match self {
            OutputProtocol::Native => OutputMode::Native,
            OutputProtocol::Prompted => OutputMode::Prompted,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cancellation {
    Unsupported,
    DropsRequest,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransportProfile {
    pub protocol: Protocol,
    pub tools: bool,
    pub tool_choices: BTreeSet<ToolChoiceMode>,
    pub outputs: BTreeSet<OutputProtocol>,
    pub native_output_with_tools: bool,
    pub usage: ProviderContract,
    pub caches: bool,
    pub cancellation: Cancellation,
}

impl TransportProfile {
    pub fn supported(protocol: Protocol) -> TransportProfile {
        let tool_choices = BTreeSet::from([
            ToolChoiceMode::Auto,
            ToolChoiceMode::None,
            ToolChoiceMode::Required,
        ]);
        let outputs = BTreeSet::from([OutputProtocol::Native, OutputProtocol::Prompted]);
        let (cache, native_output_with_tools) = match protocol {
            Protocol::ChatCompletions => (CacheReport::InsideInput, false),
            Protocol::Messages => (CacheReport::BesideInput, true),
        };
        TransportProfile {
            protocol,
            tools: true,
            tool_choices,
            outputs,
            native_output_with_tools,
            usage: ProviderContract {
                shape: UsageShape {
                    cache,
                    reasoning: ReasoningReport::InsideOutput,
                },
                reports_usage: true,
                caps_output: true,
            },
            caches: protocol.caches(),
            cancellation: Cancellation::DropsRequest,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalAttempt {
    pub output: OutputProtocol,
    pub tool_choice: ToolChoiceMode,
    pub tools: Vec<Ability>,
    pub cancellable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Admitted {
    protocol: Protocol,
    attempt: TerminalAttempt,
}

impl Admitted {
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    pub fn output(&self) -> OutputProtocol {
        self.attempt.output
    }

    pub fn tool_choice(&self) -> ToolChoiceMode {
        self.attempt.tool_choice
    }

    pub fn tools(&self) -> &[Ability] {
        &self.attempt.tools
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ProfileError {
    #[error("the profile describes the {profile} protocol, and the model speaks {transport}")]
    Protocol {
        profile: &'static str,
        transport: &'static str,
    },

    #[error(
        "tool_choice {0} forces a tool call, so a turn it governs cannot return a terminal value"
    )]
    ForcedToolCall(&'static str),

    #[error("the profile does not advertise tool_choice {0}")]
    ToolChoice(&'static str),

    #[error("the profile advertises no tools, and the attempt offers {0}")]
    Tools(usize),

    #[error("the profile does not advertise {0} structured output")]
    Output(&'static str),

    #[error("the profile does not compose native structured output with tools")]
    NativeWithTools,

    #[error("the profile cannot stop a request in flight, and the attempt can be cancelled")]
    Cancellation,

    #[error("the profile advertises a prompt cache, and the {0} protocol requests none")]
    Cache(&'static str),

    #[error("the profile advertises a prompt cache, and its usage contract reports no usage")]
    CacheUnreported,

    #[error("the profile's usage contract is not the contract the attempt account meters with")]
    Metering,

    #[error("the profile claims {0} that the {1} transport does not support")]
    Widened(&'static str, &'static str),
}

fn widened(declared: &TransportProfile, supported: &TransportProfile) -> Option<&'static str> {
    let claims = [
        (declared.tools && !supported.tools, "tools"),
        (
            !declared.tool_choices.is_subset(&supported.tool_choices),
            "a tool choice",
        ),
        (
            !declared.outputs.is_subset(&supported.outputs),
            "a structured output",
        ),
        (
            declared.native_output_with_tools && !supported.native_output_with_tools,
            "native structured output with tools",
        ),
        (declared.caches && !supported.caches, "a prompt cache"),
    ];
    claims
        .into_iter()
        .find_map(|(claimed, claim)| claimed.then_some(claim))
}

pub fn preflight(
    profile: &TransportProfile,
    transport: Protocol,
    attempt: TerminalAttempt,
    metering: Option<&Metering>,
) -> Result<Admitted, ProfileError> {
    if profile.protocol != transport {
        return Err(ProfileError::Protocol {
            profile: profile.protocol.name(),
            transport: transport.name(),
        });
    }
    if profile.caches && !profile.protocol.caches() {
        return Err(ProfileError::Cache(profile.protocol.name()));
    }
    if profile.caches && !profile.usage.reports_usage {
        return Err(ProfileError::CacheUnreported);
    }
    if let Some(claim) = widened(profile, &TransportProfile::supported(transport)) {
        return Err(ProfileError::Widened(claim, transport.name()));
    }
    if attempt.tool_choice.forces_a_tool() {
        return Err(ProfileError::ForcedToolCall(attempt.tool_choice.as_str()));
    }
    if !attempt.tools.is_empty() && !profile.tools {
        return Err(ProfileError::Tools(attempt.tools.len()));
    }
    if !profile.tool_choices.contains(&attempt.tool_choice) {
        return Err(ProfileError::ToolChoice(attempt.tool_choice.as_str()));
    }
    if !profile.outputs.contains(&attempt.output) {
        return Err(ProfileError::Output(attempt.output.as_str()));
    }
    if attempt.output == OutputProtocol::Native
        && !attempt.tools.is_empty()
        && !profile.native_output_with_tools
    {
        return Err(ProfileError::NativeWithTools);
    }
    if attempt.cancellable && profile.cancellation == Cancellation::Unsupported {
        return Err(ProfileError::Cancellation);
    }
    if metering.is_some_and(|metering| *metering.contract() != profile.usage) {
        return Err(ProfileError::Metering);
    }
    Ok(Admitted {
        protocol: transport,
        attempt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENTINEL: &str = "the-model-wrote-this-5d1a";

    #[derive(
        Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
    )]
    #[serde(deny_unknown_fields)]
    struct Said {
        said: String,
    }

    #[derive(
        Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
    )]
    #[serde(deny_unknown_fields)]
    struct Asked {
        question: String,
    }

    struct Plain;

    impl TerminalPayloads for Plain {
        type Finished = Said;
        type NoChange = Said;
        type NeedsInput = Asked;
        type Rejected = Said;
    }

    fn parsed(answered: &str) -> Result<Terminal<Plain>, TerminalError> {
        Terminal::<Plain>::parse(answered)
    }

    #[test]
    fn each_terminal_kind_parses_and_serializes_to_the_same_value() {
        for kind in TerminalKind::ALL {
            let payload = match kind {
                TerminalKind::NeedsInput => serde_json::json!({"question": "which one?"}),
                _ => serde_json::json!({"said": "done"}),
            };
            let sent = serde_json::json!({TERMINAL: kind.as_str(), PAYLOAD: payload});
            let terminal = parsed(&sent.to_string()).expect("a legal terminal parses");
            assert_eq!(terminal.kind(), kind);
            assert_eq!(terminal.to_value().unwrap(), sent);
        }
    }

    #[test]
    fn each_malformed_answer_is_refused_by_its_own_rule() {
        let cases = [
            ("  ", TerminalError::Empty),
            (SENTINEL, TerminalError::NotAnObject),
            ("[1, 2]", TerminalError::NotAnObject),
            (r#"{"payload": {"said": "x"}}"#, TerminalError::Unnamed),
            (
                r#"{"terminal": 3, "payload": {"said": "x"}}"#,
                TerminalError::Unknown,
            ),
            (
                &format!(r#"{{"terminal": "{SENTINEL}", "payload": {{"said": "x"}}}}"#),
                TerminalError::Unknown,
            ),
            (
                &format!(
                    r#"{{"terminal": "finished", "payload": {{"said": "x"}}, "{SENTINEL}": 1}}"#
                ),
                TerminalError::ExtraField,
            ),
            (
                r#"{"terminal": "rejected"}"#,
                TerminalError::NoPayload(TerminalKind::Rejected),
            ),
            (
                &format!(r#"{{"terminal": "needs_input", "payload": {{"said": "{SENTINEL}"}}}}"#),
                TerminalError::Payload(TerminalKind::NeedsInput),
            ),
        ];
        for (answered, expected) in cases {
            let refused = parsed(answered).expect_err(answered);
            assert_eq!(refused, expected, "{answered}");
            let rendered = format!("{refused}\n{refused:?}");
            assert!(
                !rendered.contains(SENTINEL),
                "a refusal quoted the answer it refused: {rendered}"
            );
        }
    }

    #[test]
    fn each_supported_usage_contract_reads_what_rig_reports_for_its_protocol() {
        use crate::factory::budget::{normalize, AccountingError, Reported};
        use rig_core::completion::GetTokenUsage;

        let messages: rig_core::providers::anthropic::completion::Usage =
            serde_json::from_value(serde_json::json!({
                "input_tokens": 12,
                "cache_read_input_tokens": 1800,
                "cache_creation_input_tokens": 40,
                "output_tokens": 3,
            }))
            .unwrap();
        let chat: rig_core::providers::openai::completion::Usage =
            serde_json::from_value(serde_json::json!({
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "total_tokens": 120,
                "prompt_tokens_details": {"cached_tokens": 40},
                "completion_tokens_details": {"reasoning_tokens": 5},
            }))
            .unwrap();
        let messages_contract = TransportProfile::supported(Protocol::Messages).usage;
        let chat_contract = TransportProfile::supported(Protocol::ChatCompletions).usage;

        assert_eq!(
            normalize(&messages_contract, &messages.token_usage()),
            Ok(Reported::Usage(fiddle_core::Usage {
                fresh_input: 12,
                cache_read: 1800,
                cache_write: 40,
                output: 3,
            }))
        );
        assert_eq!(
            normalize(&chat_contract, &chat.token_usage()),
            Ok(Reported::Usage(fiddle_core::Usage {
                fresh_input: 60,
                cache_read: 40,
                cache_write: 0,
                output: 20,
            }))
        );
        assert_eq!(
            normalize(&chat_contract, &messages.token_usage()),
            Err(AccountingError::CacheExceedsInput {
                cache: 1840,
                input: 12
            }),
            "the chat contract misreads a Messages usage, so each protocol needs its own"
        );
    }

    #[test]
    fn the_supported_profiles_state_what_rig_sends() {
        let chat = TransportProfile::supported(Protocol::ChatCompletions);
        let messages = TransportProfile::supported(Protocol::Messages);
        assert!(
            !chat.native_output_with_tools,
            "rig defers response_format until a tool result exists, so a first chat turn with \
             tools carries no schema"
        );
        assert!(messages.native_output_with_tools);
        assert_eq!(chat.caches, Protocol::ChatCompletions.caches());
        assert_eq!(messages.caches, Protocol::Messages.caches());
        for profile in [&chat, &messages] {
            assert!(profile.usage.bounds_requests().is_ok());
        }
    }

    #[test]
    fn a_declared_profile_is_refused_for_each_claim_past_what_is_supported() {
        let supported = TransportProfile::supported(Protocol::Messages);
        assert_eq!(widened(&supported, &supported), None);

        let mut narrow = supported.clone();
        narrow.tools = false;
        narrow.tool_choices = BTreeSet::from([ToolChoiceMode::Auto]);
        narrow.outputs = BTreeSet::from([OutputProtocol::Prompted]);
        narrow.native_output_with_tools = false;
        narrow.caches = false;
        assert_eq!(
            widened(&narrow, &supported),
            None,
            "a profile narrower than the transport claims nothing more"
        );

        let past = |widen: fn(&mut TransportProfile)| {
            let mut declared = narrow.clone();
            widen(&mut declared);
            widened(&declared, &narrow)
        };
        assert_eq!(past(|p| p.tools = true), Some("tools"));
        assert_eq!(
            past(|p| {
                p.tool_choices.insert(ToolChoiceMode::None);
            }),
            Some("a tool choice")
        );
        assert_eq!(
            past(|p| {
                p.outputs.insert(OutputProtocol::Native);
            }),
            Some("a structured output")
        );
        assert_eq!(
            past(|p| p.native_output_with_tools = true),
            Some("native structured output with tools")
        );
        assert_eq!(past(|p| p.caches = true), Some("a prompt cache"));
    }

    #[test]
    fn a_fenced_terminal_is_read_as_its_content() {
        let fenced = "```json\n{\"terminal\": \"no_change\", \"payload\": {\"said\": \"x\"}}\n```";
        assert_eq!(parsed(fenced).unwrap().kind(), TerminalKind::NoChange);
    }

    #[test]
    fn the_schema_offers_one_branch_for_each_terminal_kind() {
        let schema = Terminal::<Plain>::schema().to_value();
        let named: Vec<&str> = schema["anyOf"]
            .as_array()
            .expect("the schema lists its branches")
            .iter()
            .map(|branch| {
                branch["properties"][TERMINAL]["const"]
                    .as_str()
                    .expect("a branch names its terminal")
            })
            .collect();
        assert_eq!(named, TerminalKind::ALL.map(TerminalKind::as_str).to_vec());
        assert_eq!(
            schema["anyOf"][2]["properties"][PAYLOAD]["properties"]["question"]["type"], "string",
            "the needs_input branch carries the capability's own payload schema: {schema}"
        );
    }
}
