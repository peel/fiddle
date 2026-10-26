use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard};

use fiddle_core::Digest;
use rig_core::completion::{CompletionRequest, Message, ToolDefinition};
use rig_core::OneOrMany;

use crate::agent::{fence_for, ProjectRules};
use crate::factory::tool_cache::{
    unchanged_note, CacheKey, Lookup, NoProgress, NoProgressAllowance, Observed, Reuse, ToolCache,
};
use crate::gateway::GatewayModel;
use crate::workspace::{declared, DeclaredCommand};

pub const CONTEXT_PACK_VERSION: &str = "fiddle.context.v1";

pub const SOURCE_DOMAIN: &str = "context_source";

pub const ATTEMPT_ID_MAX_BYTES: usize = 64;

pub const ATTEMPT_LABEL: &str = "THIS ATTEMPT:";

pub const WIDEST_ATTEMPT_CHARACTER: char = '"';

pub fn configured_model(gateway: &GatewayModel) -> &str {
    match gateway {
        GatewayModel::ChatCompletions(model) => &model.model,
        GatewayModel::Messages(model, _) => &model.model,
    }
}

const OPENING: &str = "\
CONTEXT FOR THIS WORK. Each section below starts with one line that names its \
source, the revision and the digest it was read from, its size in bytes, the \
byte ranges kept and the byte ranges left out. A section that leaves out bytes \
is cut. The bytes left out are held, and a request for a range of a source by \
its digest returns them.";

const CHANGING: &str = "\
The sections below change between attempts. Every section above this point is \
the same for each attempt on this work.";

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct ContextBound {
    pub max_prompt_tokens: u64,
    pub max_result_bytes: u64,
}

impl ContextBound {
    pub fn diagnostics_reserve_bytes(&self) -> u64 {
        self.max_result_bytes
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "estimator", rename_all = "snake_case", deny_unknown_fields)]
pub enum TokenEstimator {
    ConservativeBytes,
    BytesPerToken { bytes: NonZeroU64 },
}

impl TokenEstimator {
    pub fn tokens(self, bytes: u64) -> u64 {
        match self {
            TokenEstimator::ConservativeBytes => bytes,
            TokenEstimator::BytesPerToken { bytes: per } => bytes.div_ceil(per.get()),
        }
    }

    pub fn bytes(self, tokens: u64) -> u64 {
        match self {
            TokenEstimator::ConservativeBytes => tokens,
            TokenEstimator::BytesPerToken { bytes: per } => tokens.saturating_mul(per.get()),
        }
    }

    pub fn provider_body_tokens(self, request: &CompletionRequest, configured_model: &str) -> u64 {
        self.tokens(ProviderBody::bound_bytes(request, configured_model))
    }
}

pub struct ProviderBody;

impl ProviderBody {
    pub const FRAMING_BYTES: u64 = 512;

    pub const FRAMING_BYTES_PER_TOOL: u64 = 64;

    pub fn serialized_bytes(request: &CompletionRequest) -> u64 {
        serde_json::to_vec(request).map_or(u64::MAX, |sent| sent.len() as u64)
    }

    pub fn bound_bytes(request: &CompletionRequest, configured_model: &str) -> u64 {
        let named = serde_json::to_vec(configured_model).map_or(u64::MAX, |name| name.len() as u64);
        let framing = Self::FRAMING_BYTES
            .saturating_add(Self::FRAMING_BYTES_PER_TOOL.saturating_mul(request.tools.len() as u64))
            .saturating_add(named);
        Self::serialized_bytes(request).saturating_add(framing)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Rules,
    Request,
    Commands,
    RepositoryMap,
    Diagnostic,
}

impl Section {
    fn label(self) -> &'static str {
        match self {
            Section::Rules => "RULES",
            Section::Request => "REQUEST",
            Section::Commands => "COMMANDS",
            Section::RepositoryMap => "REPOSITORY MAP",
            Section::Diagnostic => "DIAGNOSTIC",
        }
    }

    fn required(self) -> bool {
        matches!(self, Section::Rules | Section::Request | Section::Commands)
    }

    fn class(self) -> Class {
        match self {
            Section::Diagnostic => Class::Changing,
            _ => Class::Stable,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Class {
    Stable,
    Changing,
}

struct Fitted {
    budget: u64,
    pack: ContextPack,
    tokens: u64,
}

fn kept_bytes(excerpt: &Excerpt) -> u64 {
    excerpt.kept.iter().map(|kept| kept.len()).sum()
}

fn fitted(
    sources: &[(Section, Held)],
    class: Class,
    limit: u64,
    bound: ContextBound,
    estimator: TokenEstimator,
    mut draft: impl FnMut(u64) -> (ContextPack, u64),
) -> Result<Fitted, u64> {
    let cut = |section: Section| section.class() == class && !section.required();
    let optional = sources
        .iter()
        .filter(|(section, _)| cut(*section))
        .count()
        .max(1) as u64;
    let mut budget = bound.max_result_bytes;
    loop {
        let (pack, tokens) = draft(budget);
        if tokens <= limit {
            return Ok(Fitted {
                budget,
                pack,
                tokens,
            });
        }
        if budget == 0 {
            return Err(tokens);
        }
        let largest = pack
            .excerpts
            .iter()
            .filter(|excerpt| cut(excerpt.section))
            .map(kept_bytes)
            .max()
            .unwrap_or(0);
        let over = estimator.bytes(tokens - limit);
        budget = budget
            .min(largest)
            .saturating_sub(over.div_ceil(optional).max(1));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    fn len(self) -> u64 {
        self.end - self.start
    }
}

impl std::fmt::Display for ByteRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}..{}", self.start, self.end)
    }
}

#[derive(Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRef {
    pub name: String,
    pub revision: String,
    pub digest: Digest,
    pub bytes: u64,
}

impl std::fmt::Debug for SourceRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceRef")
            .field("name", &source_digest(&self.name))
            .field("revision", &self.revision)
            .field("digest", &self.digest)
            .field("bytes", &self.bytes)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Excerpt {
    pub section: Section,
    pub source: SourceRef,
    pub kept: Vec<ByteRange>,
    pub omitted: Vec<ByteRange>,
}

#[derive(Clone, Eq, PartialEq)]
pub struct SourceText {
    pub name: String,
    pub revision: String,
    pub text: String,
}

impl std::fmt::Debug for SourceText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceText")
            .field("digest", &source_digest(&self.text))
            .field("bytes", &self.text.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DeclaredCommands<'a> {
    pub revision: &'a str,
    pub declared: &'a [DeclaredCommand],
}

#[derive(Clone)]
pub struct ContextInputs<'a> {
    pub rules: &'a ProjectRules,
    pub request: SourceText,
    pub commands: DeclaredCommands<'a>,
    pub repository_map: SourceText,
    pub diagnostics: Vec<SourceText>,
}

#[derive(Clone, Debug)]
pub struct RequestShape {
    pub configured_model: String,
    pub tools: Vec<ToolDefinition>,
    pub max_output_tokens: u64,
}

impl RequestShape {
    pub fn for_gateway(
        gateway: &GatewayModel,
        tools: Vec<ToolDefinition>,
        max_output_tokens: u64,
    ) -> RequestShape {
        RequestShape {
            configured_model: configured_model(gateway).to_string(),
            tools,
            max_output_tokens,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ContextRefused {
    #[error(
        "the context bound sets {field} to zero, and a context needs room for the brief. \
         Set {field} above zero"
    )]
    ZeroBound { field: &'static str },

    #[error(
        "the brief needs {required_tokens} tokens with its optional excerpts cut to nothing, and \
         the bound is {max_prompt_tokens}. The rules, the request and the declared commands \
         are never cut, so no request is sent. Raise max_prompt_tokens or shorten the brief"
    )]
    BriefOverBound {
        required_tokens: u64,
        max_prompt_tokens: u64,
    },

    #[error(
        "an attempt identifier holds {bytes} bytes, and the context admits at most \
         {ATTEMPT_ID_MAX_BYTES} printable ASCII bytes"
    )]
    AttemptTooLong { bytes: usize },

    #[error(
        "the context was sized for the model name its request shape gives, and the gateway \
         sends another configured model, so no request is built. Build the shape from the \
         gateway that sends the request"
    )]
    ModelMismatch,

    #[error(
        "with the stable sections fitted first, the diagnostics need {needed_tokens} tokens \
         with every diagnostic excerpt left out, and the bound is {max_prompt_tokens}. The \
         stable sections leave the diagnostics the reserve of max_result_bytes, \
         {reserve_bytes} bytes. Raise max_result_bytes or send fewer diagnostics"
    )]
    DiagnosticsOverReserve {
        needed_tokens: u64,
        max_prompt_tokens: u64,
        reserve_bytes: u64,
    },

    #[error("an attempt identifier holds a byte that is not printable ASCII")]
    AttemptUnprintable,

    #[error(
        "the request with the earlier turns of this attempt needs {required_tokens} tokens, and \
         the bound is {max_prompt_tokens}. No request is sent. Raise max_prompt_tokens or end \
         the attempt in fewer turns"
    )]
    TurnsOverBound {
        required_tokens: u64,
        max_prompt_tokens: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RetrievalRefused {
    #[error("this context holds no source under the name the request gives for `{digest}`")]
    Unknown { digest: Digest },

    #[error(
        "this context holds the source of `{digest}` at another revision or digest. Read the \
         source again at the revision this context names"
    )]
    Stale { digest: Digest },

    #[error("the range {range} is outside the {bytes} bytes of the source `{digest}`")]
    OutOfRange {
        digest: Digest,
        range: ByteRange,
        bytes: u64,
    },

    #[error(
        "the range {range} holds {} bytes, and one read returns at most {max_result_bytes}. \
         Read the range in parts",
        .range.len()
    )]
    OverResultBound {
        range: ByteRange,
        max_result_bytes: u64,
    },

    #[error("the range {range} does not start and end between two UTF-8 characters")]
    NotOnCharBoundary { range: ByteRange },
}

#[derive(Clone)]
struct Held {
    source: SourceRef,
    text: String,
}

#[derive(Clone)]
pub struct ContextPack {
    bound: ContextBound,
    estimator: TokenEstimator,
    shape: RequestShape,
    excerpts: Vec<Excerpt>,
    held: Vec<Held>,
    stable: String,
    changing: String,
    estimated_tokens: u64,
}

impl std::fmt::Debug for ContextPack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextPack")
            .field("version", &CONTEXT_PACK_VERSION)
            .field("bound", &self.bound)
            .field("estimator", &self.estimator)
            .field("estimated_tokens", &self.estimated_tokens)
            .field(
                "digests",
                &self
                    .excerpts
                    .iter()
                    .map(|excerpt| excerpt.source.digest)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

pub fn source_digest(text: &str) -> Digest {
    Digest::of_fields(SOURCE_DOMAIN, &[text.as_bytes()])
}

fn held(name: &str, revision: &str, text: String) -> Held {
    Held {
        source: SourceRef {
            name: name.to_string(),
            revision: revision.to_string(),
            digest: source_digest(&text),
            bytes: text.len() as u64,
        },
        text,
    }
}

fn floor_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn ceil_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

fn range(start: usize, end: usize) -> ByteRange {
    ByteRange {
        start: start as u64,
        end: end as u64,
    }
}

fn selected(section: Section, held: &Held, budget: u64) -> Excerpt {
    let length = held.text.len();
    let whole = || Excerpt {
        section,
        source: held.source.clone(),
        kept: match length {
            0 => Vec::new(),
            _ => vec![range(0, length)],
        },
        omitted: Vec::new(),
    };
    if section.required() || length as u64 <= budget {
        return whole();
    }
    let budget = budget as usize;
    let head = floor_boundary(&held.text, budget / 4);
    let tail = ceil_boundary(&held.text, length - (budget - head));
    let mut kept = Vec::new();
    if head > 0 {
        kept.push(range(0, head));
    }
    if tail < length {
        kept.push(range(tail, length));
    }
    Excerpt {
        section,
        source: held.source.clone(),
        kept,
        omitted: vec![range(head, tail)],
    }
}

fn listed(ranges: &[ByteRange]) -> String {
    match ranges.is_empty() {
        true => "NONE".to_string(),
        false => ranges
            .iter()
            .map(ByteRange::to_string)
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn rendered(excerpt: &Excerpt, text: &str) -> String {
    let SourceRef {
        name,
        revision,
        digest,
        bytes,
    } = &excerpt.source;
    let mut out = format!(
        "{} `{}` AT REVISION `{}`, DIGEST `{digest}`, {bytes} BYTES, KEPT {}, OMITTED {}.",
        excerpt.section.label(),
        name.escape_debug(),
        revision.escape_debug(),
        listed(&excerpt.kept),
        listed(&excerpt.omitted),
    );
    if excerpt.section == Section::Rules {
        out.push('\n');
        out.push_str(text);
        return out;
    }
    let mut parts: Vec<(ByteRange, bool)> = excerpt
        .kept
        .iter()
        .map(|kept| (*kept, true))
        .chain(excerpt.omitted.iter().map(|left| (*left, false)))
        .collect();
    parts.sort_by_key(|(part, _)| part.start);
    for (part, kept) in parts {
        match kept {
            true => {
                let quoted = &text[part.start as usize..part.end as usize];
                let fence = fence_for(quoted);
                let ended = match quoted.ends_with('\n') {
                    true => "",
                    false => "\n",
                };
                out.push_str(&format!("\n{fence}\n{quoted}{ended}{fence}"));
            }
            false => out.push_str(&format!("\n[BYTES {part} LEFT OUT]")),
        }
    }
    out
}

fn attempt_line(attempt: &str) -> String {
    format!("{ATTEMPT_LABEL} `{attempt}`.")
}

fn checked(attempt: &str) -> Result<(), ContextRefused> {
    if attempt.len() > ATTEMPT_ID_MAX_BYTES {
        return Err(ContextRefused::AttemptTooLong {
            bytes: attempt.len(),
        });
    }
    match attempt.bytes().all(|byte| byte.is_ascii_graphic()) {
        true => Ok(()),
        false => Err(ContextRefused::AttemptUnprintable),
    }
}

impl ContextPack {
    pub fn assemble(
        inputs: ContextInputs<'_>,
        shape: RequestShape,
        bound: ContextBound,
        estimator: TokenEstimator,
    ) -> Result<ContextPack, ContextRefused> {
        if bound.max_prompt_tokens == 0 {
            return Err(ContextRefused::ZeroBound {
                field: "max_prompt_tokens",
            });
        }
        if bound.max_result_bytes == 0 {
            return Err(ContextRefused::ZeroBound {
                field: "max_result_bytes",
            });
        }
        let mut sources: Vec<(Section, Held)> = Vec::new();
        if let Some(fenced) = inputs.rules.fenced() {
            sources.push((
                Section::Rules,
                held("project rules", inputs.rules.revision(), fenced),
            ));
        }
        let ContextInputs {
            request,
            commands,
            repository_map,
            diagnostics,
            ..
        } = inputs;
        sources.push((
            Section::Request,
            held(&request.name, &request.revision, request.text),
        ));
        let spelled: String = declared::nameable(commands.declared)
            .iter()
            .map(|line| format!("- {line}\n"))
            .collect();
        sources.push((
            Section::Commands,
            held("declared commands", commands.revision, spelled),
        ));
        sources.push((
            Section::RepositoryMap,
            held(
                &repository_map.name,
                &repository_map.revision,
                repository_map.text,
            ),
        ));
        for diagnostic in diagnostics {
            sources.push((
                Section::Diagnostic,
                held(&diagnostic.name, &diagnostic.revision, diagnostic.text),
            ));
        }
        let widest = WIDEST_ATTEMPT_CHARACTER
            .to_string()
            .repeat(ATTEMPT_ID_MAX_BYTES);
        let draft = |excerpts: Vec<Excerpt>, with_changing: bool| {
            let mut pack = ContextPack {
                bound,
                estimator,
                shape: shape.clone(),
                stable: String::new(),
                changing: String::new(),
                held: Vec::new(),
                excerpts,
                estimated_tokens: 0,
            };
            pack.render(&sources, with_changing);
            let tokens =
                estimator.provider_body_tokens(&pack.built(&widest), &shape.configured_model);
            (pack, tokens)
        };
        let over_bound = |required_tokens| ContextRefused::BriefOverBound {
            required_tokens,
            max_prompt_tokens: bound.max_prompt_tokens,
        };
        let stable_at = |budget: u64| {
            let excerpts = sources
                .iter()
                .map(|(section, held)| match section.class() {
                    Class::Stable => selected(*section, held, budget),
                    Class::Changing => selected(*section, held, 0),
                })
                .collect();
            draft(excerpts, false)
        };
        let (_, minimal) = draft(
            sources
                .iter()
                .map(|(section, held)| selected(*section, held, 0))
                .collect(),
            true,
        );
        if minimal > bound.max_prompt_tokens {
            return Err(over_bound(minimal));
        }
        let (_, least) = stable_at(0);
        let reserved = estimator.tokens(bound.diagnostics_reserve_bytes());
        let stable_limit = bound.max_prompt_tokens.saturating_sub(reserved).max(least);
        let stable_budget = fitted(
            &sources,
            Class::Stable,
            stable_limit,
            bound,
            estimator,
            stable_at,
        )
        .map_err(over_bound)?;
        let Fitted {
            mut pack, tokens, ..
        } = fitted(
            &sources,
            Class::Changing,
            bound.max_prompt_tokens,
            bound,
            estimator,
            |budget| {
                let excerpts = sources
                    .iter()
                    .map(|(section, held)| match section.class() {
                        Class::Stable => selected(*section, held, stable_budget.budget),
                        Class::Changing => selected(*section, held, budget),
                    })
                    .collect();
                draft(excerpts, true)
            },
        )
        .map_err(|needed_tokens| ContextRefused::DiagnosticsOverReserve {
            needed_tokens,
            max_prompt_tokens: bound.max_prompt_tokens,
            reserve_bytes: bound.diagnostics_reserve_bytes(),
        })?;
        pack.estimated_tokens = tokens;
        pack.held = sources.into_iter().map(|(_, held)| held).collect();
        Ok(pack)
    }

    fn render(&mut self, sources: &[(Section, Held)], with_changing: bool) {
        let mut stable = vec![format!("{CONTEXT_PACK_VERSION}. {OPENING}")];
        let mut changing = vec![CHANGING.to_string()];
        for (excerpt, (_, held)) in self.excerpts.iter().zip(sources) {
            match excerpt.section.class() {
                Class::Stable => stable.push(rendered(excerpt, &held.text)),
                Class::Changing if with_changing => changing.push(rendered(excerpt, &held.text)),
                Class::Changing => {}
            }
        }
        self.stable = stable.join("\n\n");
        self.changing = changing.join("\n\n");
    }

    fn built(&self, attempt: &str) -> CompletionRequest {
        let changing = format!("{}\n\n{}", self.changing, attempt_line(attempt));
        CompletionRequest {
            model: None,
            preamble: None,
            chat_history: OneOrMany::many([
                Message::system(self.stable.clone()),
                Message::user(changing),
            ])
            .expect("a context request holds two messages"),
            documents: Vec::new(),
            tools: self.shape.tools.clone(),
            temperature: None,
            max_tokens: Some(self.shape.max_output_tokens),
            tool_choice: None,
            additional_params: None,
            output_schema: None,
            record_telemetry_content: false,
        }
    }

    pub fn request(
        &self,
        gateway: &GatewayModel,
        attempt: &str,
    ) -> Result<CompletionRequest, ContextRefused> {
        if configured_model(gateway) != self.shape.configured_model {
            return Err(ContextRefused::ModelMismatch);
        }
        checked(attempt)?;
        let request = self.built(attempt);
        let tokens = self
            .estimator
            .provider_body_tokens(&request, &self.shape.configured_model);
        match tokens <= self.bound.max_prompt_tokens {
            true => Ok(request),
            false => Err(ContextRefused::BriefOverBound {
                required_tokens: tokens,
                max_prompt_tokens: self.bound.max_prompt_tokens,
            }),
        }
    }

    pub fn continued(
        &self,
        gateway: &GatewayModel,
        attempt: &str,
        turns: &[Message],
    ) -> Result<CompletionRequest, ContextRefused> {
        if configured_model(gateway) != self.shape.configured_model {
            return Err(ContextRefused::ModelMismatch);
        }
        checked(attempt)?;
        let mut request = self.built(attempt);
        for turn in turns {
            request.chat_history.push(turn.clone());
        }
        let tokens = self
            .estimator
            .provider_body_tokens(&request, &self.shape.configured_model);
        match tokens <= self.bound.max_prompt_tokens {
            true => Ok(request),
            false => Err(ContextRefused::TurnsOverBound {
                required_tokens: tokens,
                max_prompt_tokens: self.bound.max_prompt_tokens,
            }),
        }
    }

    pub fn omitted_bytes(&self) -> u64 {
        self.excerpts
            .iter()
            .flat_map(|excerpt| excerpt.omitted.iter())
            .map(|omitted| omitted.len())
            .sum()
    }

    pub fn version(&self) -> &'static str {
        CONTEXT_PACK_VERSION
    }

    pub fn bound(&self) -> ContextBound {
        self.bound
    }

    pub fn estimator(&self) -> TokenEstimator {
        self.estimator
    }

    pub fn estimated_tokens(&self) -> u64 {
        self.estimated_tokens
    }

    pub fn excerpts(&self) -> &[Excerpt] {
        &self.excerpts
    }

    pub fn retrieve(&self, source: &SourceRef, range: ByteRange) -> Result<&str, RetrievalRefused> {
        let digest = source.digest;
        let named: Vec<&Held> = self
            .held
            .iter()
            .filter(|held| held.source.name == source.name)
            .collect();
        if named.is_empty() {
            return Err(RetrievalRefused::Unknown { digest });
        }
        let held = named
            .into_iter()
            .find(|held| held.source == *source)
            .ok_or(RetrievalRefused::Stale { digest })?;
        ranged(&held.source, &held.text, range, self.bound.max_result_bytes)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextSettings {
    pub bound: ContextBound,
    pub estimator: TokenEstimator,
    pub allowance: NoProgressAllowance,
    pub reuse: Reuse,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContextMeasure {
    pub attempts: u64,
    pub packs: u64,
    pub estimated_prompt_tokens: u64,
    pub omitted_bytes: u64,
    pub lookups: u64,
    pub unchanged: u64,
    pub withheld_bytes: u64,
    pub exhausted: u64,
}

impl ContextMeasure {
    pub fn plus(self, other: ContextMeasure) -> ContextMeasure {
        ContextMeasure {
            attempts: self.attempts.saturating_add(other.attempts),
            packs: self.packs.saturating_add(other.packs),
            estimated_prompt_tokens: self
                .estimated_prompt_tokens
                .saturating_add(other.estimated_prompt_tokens),
            omitted_bytes: self.omitted_bytes.saturating_add(other.omitted_bytes),
            lookups: self.lookups.saturating_add(other.lookups),
            unchanged: self.unchanged.saturating_add(other.unchanged),
            withheld_bytes: self.withheld_bytes.saturating_add(other.withheld_bytes),
            exhausted: self.exhausted.saturating_add(other.exhausted),
        }
    }
}

#[derive(Clone)]
pub struct AttemptContext {
    settings: ContextSettings,
    cache: ToolCache,
    measure: Arc<Mutex<ContextMeasure>>,
}

impl std::fmt::Debug for AttemptContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttemptContext")
            .field("settings", &self.settings)
            .field("cache", &self.cache)
            .field("measure", &self.measured())
            .finish()
    }
}

impl AttemptContext {
    pub fn open(settings: ContextSettings) -> AttemptContext {
        AttemptContext {
            settings,
            cache: ToolCache::reusing(settings.allowance, settings.bound, settings.reuse),
            measure: Arc::new(Mutex::new(ContextMeasure {
                attempts: 1,
                ..ContextMeasure::default()
            })),
        }
    }

    pub fn settings(&self) -> ContextSettings {
        self.settings
    }

    pub fn cache(&self) -> &ToolCache {
        &self.cache
    }

    pub fn assemble(
        &self,
        inputs: ContextInputs<'_>,
        shape: RequestShape,
    ) -> Result<ContextPack, ContextRefused> {
        let pack =
            ContextPack::assemble(inputs, shape, self.settings.bound, self.settings.estimator)?;
        let mut measure = self.measure();
        measure.packs = measure.packs.saturating_add(1);
        measure.estimated_prompt_tokens = measure
            .estimated_prompt_tokens
            .saturating_add(pack.estimated_tokens());
        measure.omitted_bytes = measure.omitted_bytes.saturating_add(pack.omitted_bytes());
        Ok(pack)
    }

    pub fn answered(
        &self,
        key: CacheKey,
        observed: Observed,
        text: String,
        found_nothing: bool,
    ) -> Result<String, NoProgress> {
        let tool = key.tool;
        let whole = text.len() as u64;
        let (shown, unchanged) =
            match self
                .cache
                .answered(key, observed, text.clone(), found_nothing)
            {
                Lookup::Fresh(_) => (text, false),
                Lookup::Unchanged(source) => (unchanged_note(tool, &source), true),
            };
        let exhausted = self.cache.exhausted();
        let mut measure = self.measure();
        measure.lookups = measure.lookups.saturating_add(1);
        if unchanged {
            measure.unchanged = measure.unchanged.saturating_add(1);
            measure.withheld_bytes = measure
                .withheld_bytes
                .saturating_add(whole.saturating_sub(shown.len() as u64));
        }
        match exhausted {
            Some(exhausted) => {
                measure.exhausted = 1;
                Err(exhausted)
            }
            None => Ok(shown),
        }
    }

    pub fn measured(&self) -> ContextMeasure {
        *self.measure()
    }

    fn measure(&self) -> MutexGuard<'_, ContextMeasure> {
        self.measure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub(crate) fn ranged<'a>(
    source: &SourceRef,
    text: &'a str,
    range: ByteRange,
    max_result_bytes: u64,
) -> Result<&'a str, RetrievalRefused> {
    let digest = source.digest;
    if range.start > range.end || range.end > source.bytes {
        return Err(RetrievalRefused::OutOfRange {
            digest,
            range,
            bytes: source.bytes,
        });
    }
    if range.len() > max_result_bytes {
        return Err(RetrievalRefused::OverResultBound {
            range,
            max_result_bytes,
        });
    }
    let (start, end) = (range.start as usize, range.end as usize);
    match text.is_char_boundary(start) && text.is_char_boundary(end) {
        true => Ok(&text[start..end]),
        false => Err(RetrievalRefused::NotOnCharBoundary { range }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::tool_cache::VisibilityGrant;

    fn settings(reuse: Reuse) -> ContextSettings {
        ContextSettings {
            bound: ContextBound {
                max_prompt_tokens: 4096,
                max_result_bytes: 4096,
            },
            estimator: TokenEstimator::ConservativeBytes,
            allowance: NoProgressAllowance {
                max_repeated_queries: std::num::NonZeroU32::new(2).unwrap(),
            },
            reuse,
        }
    }

    fn looked_up(context: &AttemptContext, text: &str) -> Result<String, NoProgress> {
        context.answered(
            CacheKey {
                tool: "read_file",
                args: "src/lib.rs".to_string(),
                grant: VisibilityGrant::of("workspace", b"one"),
            },
            Observed {
                revision: source_digest("revision-one"),
                epoch: context.cache().epoch(),
            },
            text.to_string(),
            false,
        )
    }

    #[test]
    fn an_attempt_counts_what_its_cache_withheld_and_stops_at_the_allowance() {
        let text = "x".repeat(1000);
        let referencing = AttemptContext::open(settings(Reuse::Reference));
        assert_eq!(looked_up(&referencing, &text), Ok(text.clone()));
        let note = looked_up(&referencing, &text).unwrap();
        assert!(
            note.len() < text.len() && note.contains("digest `"),
            "{note}"
        );
        let measured = referencing.measured();
        assert_eq!(
            (
                measured.attempts,
                measured.lookups,
                measured.unchanged,
                measured.withheld_bytes,
                measured.exhausted
            ),
            (1, 2, 1, (text.len() - note.len()) as u64, 0)
        );
        assert_eq!(
            looked_up(&referencing, &text),
            Err(NoProgress { allowance: 2 })
        );
        assert_eq!(referencing.measured().exhausted, 1);

        let resending = AttemptContext::open(settings(Reuse::Resend));
        assert_eq!(looked_up(&resending, &text), Ok(text.clone()));
        assert_eq!(looked_up(&resending, &text), Ok(text.clone()));
        let measured = resending.measured();
        assert_eq!(
            (
                measured.lookups,
                measured.unchanged,
                measured.withheld_bytes
            ),
            (2, 0, 0)
        );
        assert_eq!(
            looked_up(&resending, &text),
            Err(NoProgress { allowance: 2 })
        );
    }
}
