use std::num::NonZeroU64;

use fiddle_core::Digest;
use rig_core::completion::{CompletionRequest, Message, ToolDefinition};
use rig_core::OneOrMany;

use crate::agent::{fence_for, ProjectRules};
use crate::workspace::{declared, DeclaredCommand};

pub const CONTEXT_PACK_VERSION: &str = "fiddle.context.v1";

pub const SOURCE_DOMAIN: &str = "context_source";

pub const ATTEMPT_ID_MAX_BYTES: usize = 64;

pub const ATTEMPT_LABEL: &str = "THIS ATTEMPT:";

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

    pub fn request_tokens(self, request: &CompletionRequest) -> u64 {
        serde_json::to_vec(request).map_or(u64::MAX, |sent| self.tokens(sent.len() as u64))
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

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRef {
    pub name: String,
    pub revision: String,
    pub digest: Digest,
    pub bytes: u64,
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
    pub tools: Vec<ToolDefinition>,
    pub max_output_tokens: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ContextRefused {
    #[error(
        "the context bound sets {field} to zero, and a context needs room for the brief. \
         Set {field} above zero"
    )]
    ZeroBound { field: &'static str },

    #[error(
        "the brief needs {required_tokens} tokens with every optional excerpt left out, and \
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

    #[error("an attempt identifier holds a byte that is not printable ASCII")]
    AttemptUnprintable,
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
        let optional = sources
            .iter()
            .filter(|(section, _)| !section.required())
            .count()
            .max(1) as u64;
        let widest = "x".repeat(ATTEMPT_ID_MAX_BYTES);
        let mut budget = bound.max_result_bytes;
        loop {
            let excerpts: Vec<Excerpt> = sources
                .iter()
                .map(|(section, held)| selected(*section, held, budget))
                .collect();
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
            pack.render(&sources);
            let tokens = estimator.request_tokens(&pack.built(&widest));
            if tokens <= bound.max_prompt_tokens {
                pack.estimated_tokens = tokens;
                pack.held = sources.into_iter().map(|(_, held)| held).collect();
                return Ok(pack);
            }
            if budget == 0 {
                return Err(ContextRefused::BriefOverBound {
                    required_tokens: tokens,
                    max_prompt_tokens: bound.max_prompt_tokens,
                });
            }
            let over = estimator.bytes(tokens - bound.max_prompt_tokens);
            budget = budget.saturating_sub(over.div_ceil(optional).max(1));
        }
    }

    fn render(&mut self, sources: &[(Section, Held)]) {
        let mut stable = vec![format!("{CONTEXT_PACK_VERSION}. {OPENING}")];
        let mut changing = vec![CHANGING.to_string()];
        for (excerpt, (_, held)) in self.excerpts.iter().zip(sources) {
            let section = rendered(excerpt, &held.text);
            match excerpt.section {
                Section::Diagnostic => changing.push(section),
                _ => stable.push(section),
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

    pub fn request(&self, attempt: &str) -> Result<CompletionRequest, ContextRefused> {
        checked(attempt)?;
        let request = self.built(attempt);
        let tokens = self.estimator.request_tokens(&request);
        match tokens <= self.bound.max_prompt_tokens {
            true => Ok(request),
            false => Err(ContextRefused::BriefOverBound {
                required_tokens: tokens,
                max_prompt_tokens: self.bound.max_prompt_tokens,
            }),
        }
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
        if range.start > range.end || range.end > held.source.bytes {
            return Err(RetrievalRefused::OutOfRange {
                digest,
                range,
                bytes: held.source.bytes,
            });
        }
        if range.len() > self.bound.max_result_bytes {
            return Err(RetrievalRefused::OverResultBound {
                range,
                max_result_bytes: self.bound.max_result_bytes,
            });
        }
        let (start, end) = (range.start as usize, range.end as usize);
        match held.text.is_char_boundary(start) && held.text.is_char_boundary(end) {
            true => Ok(&held.text[start..end]),
            false => Err(RetrievalRefused::NotOnCharBoundary { range }),
        }
    }
}
