mod fixture;

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fiddle_runtime::agent::tools::{
    ReadFile, ReadFileArgs, RetrieveResult, RetrieveResultArgs, SearchFiles, SearchFilesArgs,
};
use fiddle_runtime::agent::{
    conclude, Ability, AgentBudget, AgentError, Brief, Offer, ToolHost, ToolReceipts,
};
use fiddle_runtime::core::Digest;
use fiddle_runtime::factory::agent_profile::{
    preflight, Admitted, OutputProtocol, Terminal, TerminalAttempt, TerminalPayloads,
    ToolChoiceMode, TransportProfile,
};
use fiddle_runtime::factory::context::{ContextBound, SourceRef};
use fiddle_runtime::factory::tool_cache::{Lookup, NoProgressAllowance, ToolCache};
use fiddle_runtime::gateway::Transport;
use fiddle_runtime::workspace::{
    DeclaredCommand, Extend, Workspace, WorkspaceCommand, WorkspacePath,
};
use fiddle_runtime::{Protocol, Redaction};
use rig_agent::tool::{Tool, ToolContext};
use rig_core::completion::message::{ToolResultContent, UserContent};
use rig_core::completion::{
    CompletionError, CompletionModel, CompletionRequest, CompletionResponse, Message,
};
use rig_core::streaming::StreamingCompletionResponse;
use rig_core::test_utils::{MockCompletionModel, MockTurn};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const PATIENT: Duration = Duration::from_secs(60);
const BIG: &str = "src/big.rs";
const QUERY: &str = "pub fn";
const PREAMBLE: &str = "Read the project and answer with one terminal value.";
const TASK: &str = "Decide whether the project needs a change.";
const REF_MARK: &str = "digest `";

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Finished {
    summary: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct NoChange {
    reason: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct NeedsInput {
    question: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Rejected {
    findings: Vec<String>,
}

struct Lookups;

impl TerminalPayloads for Lookups {
    type Finished = Finished;
    type NoChange = NoChange;
    type NeedsInput = NeedsInput;
    type Rejected = Rejected;
}

#[derive(Clone)]
enum Step {
    Call(&'static str, Value),
    RetrieveLatestRef,
    RetrieveEarliestRef,
    RetrieveRef(usize),
    Answer,
}

#[derive(Clone)]
struct Scripted {
    steps: Arc<Mutex<VecDeque<Step>>>,
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

impl Scripted {
    fn of(steps: Vec<Step>) -> Scripted {
        Scripted {
            steps: Arc::new(Mutex::new(steps.into())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn tool_results(request: &CompletionRequest) -> Vec<String> {
    request
        .chat_history
        .iter()
        .filter_map(|message| match message {
            Message::User { content } => Some(content.iter().cloned().collect::<Vec<_>>()),
            _ => None,
        })
        .flatten()
        .filter_map(|content| match content {
            UserContent::ToolResult(result) => Some(
                result
                    .content
                    .iter()
                    .map(|part| match part {
                        ToolResultContent::Text(text) => text.text.clone(),
                        ToolResultContent::Json { value } => value.to_string(),
                        _ => String::new(),
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect()
}

fn digest_in(text: &str) -> Option<String> {
    let at = text.find(REF_MARK)? + REF_MARK.len();
    let digest: String = text[at..]
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    (digest.len() == 64).then_some(digest)
}

fn references(request: &CompletionRequest) -> Vec<String> {
    tool_results(request)
        .iter()
        .filter_map(|text| digest_in(text))
        .collect()
}

fn referenced(request: &CompletionRequest, latest: bool) -> String {
    let refs = references(request);
    let chosen = match latest {
        true => refs.last(),
        false => refs.first(),
    };
    chosen
        .cloned()
        .expect("the script retrieves only after a bounded reference arrived")
}

impl CompletionModel for Scripted {
    type Response = <MockCompletionModel as CompletionModel>::Response;
    type StreamingResponse = <MockCompletionModel as CompletionModel>::StreamingResponse;
    type Client = ();

    fn make(_: &Self::Client, _: impl Into<String>) -> Self {
        Scripted::of(Vec::new())
    }

    async fn completion(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse<Self::Response>, CompletionError> {
        let turn = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request.clone());
            requests.len()
        };
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Answer);
        let id = format!("call-{turn}");
        let scripted = match step {
            Step::Call(tool, args) => MockTurn::tool_call(id, tool, args),
            Step::RetrieveLatestRef => MockTurn::tool_call(
                id,
                "retrieve_result",
                json!({"digest": referenced(&request, true)}),
            ),
            Step::RetrieveEarliestRef => MockTurn::tool_call(
                id,
                "retrieve_result",
                json!({"digest": referenced(&request, false)}),
            ),
            Step::RetrieveRef(at) => MockTurn::tool_call(
                id,
                "retrieve_result",
                json!({"digest": references(&request)[at]}),
            ),
            Step::Answer => MockTurn::text(
                json!({"terminal": "no_change", "payload": {"reason": "nothing to do"}})
                    .to_string(),
            ),
        };
        MockCompletionModel::new([scripted])
            .completion(request)
            .await
    }

    async fn stream(
        &self,
        request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse<Self::StreamingResponse>, CompletionError> {
        MockCompletionModel::new([MockTurn::text("")])
            .stream(request)
            .await
    }
}

impl Transport for Scripted {
    fn protocol(&self) -> Protocol {
        Protocol::ChatCompletions
    }
}

fn host() -> (ToolHost, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let repo = fixture::trivial_repo(dir.path());
    let cancel = CancellationToken::new();
    let workspace = Workspace::create(
        &repo,
        &dir.path().join("ws"),
        &fiddle_runtime::core::AttemptId("01JQZX0000000000000000000".to_string()),
        cancel.clone(),
    )
    .expect("a workspace");
    let host = ToolHost {
        workspace: Arc::new(workspace),
        cancel,
        check: WorkspaceCommand {
            program: "git".to_string(),
            args: vec!["rev-parse".to_string(), "--is-inside-work-tree".to_string()],
            timeout: PATIENT,
        },
        commands: Arc::new(Vec::new()),
        command_timeout: PATIENT,
        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
    };
    (host, dir)
}

fn seeded(host: &ToolHost, path: &str, contents: &str) {
    host.workspace
        .write(&WorkspacePath::parse(path).unwrap(), contents)
        .expect("the fixture file is written");
}

fn on_disk(host: &ToolHost, path: &str) -> String {
    host.workspace
        .read(&WorkspacePath::parse(path).unwrap())
        .expect("the fixture file is readable")
}

fn big(generation: &str) -> String {
    (0..120)
        .map(|line| format!("pub fn {generation}_{line:03}() -> u32 {{ {line} }}\n"))
        .collect()
}

fn alphabet() -> String {
    (0..16)
        .map(|line| format!("const ALPHA_{line:02}: u8 = {line};\n"))
        .collect()
}

fn budget(max_turns: usize) -> AgentBudget {
    AgentBudget {
        max_turns,
        max_tokens: 1024,
        max_tokens_total: None,
        deadline: PATIENT,
        max_changed_files: 16,
        tool_timeout: PATIENT,
    }
}

fn tools(retrieve: bool, declares_commands: bool) -> Vec<Ability> {
    let mut tools = Offer::Repair.abilities(declares_commands);
    if retrieve {
        tools.push(Ability::Retrieve);
    }
    tools
}

fn admitted(retrieve: bool, declares_commands: bool) -> Admitted {
    preflight(
        &TransportProfile::supported(Protocol::ChatCompletions),
        Protocol::ChatCompletions,
        TerminalAttempt {
            output: OutputProtocol::Prompted,
            tool_choice: ToolChoiceMode::Auto,
            tools: tools(retrieve, declares_commands),
            cancellable: true,
        },
        None,
    )
    .expect("the chat profile admits a tooled prompted attempt")
}

fn cache(max_repeated_queries: u32) -> ToolCache {
    ToolCache::for_attempt(
        NoProgressAllowance {
            max_repeated_queries: NonZeroU32::new(max_repeated_queries)
                .expect("the allowance is above zero"),
        },
        ContextBound {
            max_prompt_tokens: 64 * 1024,
            max_result_bytes: 32 * 1024,
        },
    )
}

struct Ran {
    outcome: Result<Terminal<Lookups>, AgentError>,
    requests: Vec<CompletionRequest>,
    results: Vec<String>,
}

async fn ran(
    host: &ToolHost,
    steps: Vec<Step>,
    cache: Option<&ToolCache>,
    retrieve: bool,
    max_turns: usize,
) -> Ran {
    let model = Scripted::of(steps);
    let outcome = conclude::<_, Lookups>(
        model.clone(),
        &admitted(retrieve, !host.commands.is_empty()),
        &Redaction::of("sk-tool-cache-loopback-only-5e1a"),
        host.clone(),
        budget(max_turns),
        Brief {
            preamble: PREAMBLE,
            task: TASK,
        },
        cache,
        None,
    )
    .await
    .map(|concluded| concluded.terminal);
    let requests = model.requests();
    let results = requests.last().map(tool_results).unwrap_or_default();
    Ran {
        outcome,
        requests,
        results,
    }
}

fn read_big() -> Step {
    Step::Call("read_file", json!({"path": BIG}))
}

fn search(text: &str) -> Step {
    Step::Call("search_files", json!({"text": text}))
}

fn bounded_ref(result: &str, full: &str) -> bool {
    digest_in(result).is_some()
        && result.contains("retrieve_result")
        && !result.contains("pub fn first_000")
        && result.len() * 4 < full.len()
}

fn reason_of(outcome: &Result<Terminal<Lookups>, AgentError>) -> Option<String> {
    match outcome {
        Err(AgentError::Bounded { reason }) => Some(reason.clone()),
        _ => None,
    }
}

fn exercise(input: Value) -> Value {
    let repeats = input["same_query_repeats"].as_u64().unwrap() as usize;
    let allowance = input["max_repeated_queries"].as_u64().unwrap() as u32;
    assert_eq!(input["content_change_control"], json!(true));
    assert_eq!(input["explicit_retrieval"], json!(true));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let (reader, _reader_dir) = host();
        let first = big("first");
        let second = big("second");
        seeded(&reader, BIG, &first);
        let reads = cache(allowance);
        let read = ran(
            &reader,
            vec![
                read_big(),
                read_big(),
                Step::RetrieveLatestRef,
                Step::Call("write_file", json!({"path": BIG, "contents": second})),
                read_big(),
                Step::RetrieveEarliestRef,
                Step::Answer,
            ],
            Some(&reads),
            true,
            12,
        )
        .await;
        let results = &read.results;
        assert_eq!(results.len(), 6, "{results:#?}");
        let changed_on_disk = on_disk(&reader, BIG);

        let (searcher, _searcher_dir) = host();
        seeded(&searcher, BIG, &first);
        let searches = cache(allowance);
        let looped: Vec<Step> = (0..repeats).map(|_| search(QUERY)).collect();
        let bounded = ran(&searcher, looped.clone(), Some(&searches), true, 4 * repeats).await;
        let search_results = &bounded.results;
        let exhausted = searches.exhausted();
        let named = reason_of(&bounded.outcome);

        let (uncached_host, _uncached_dir) = host();
        seeded(&uncached_host, BIG, &first);
        let uncached = ran(&uncached_host, looped, None, false, 4 * repeats).await;

        let (resetting, _resetting_dir) = host();
        seeded(&resetting, "src/alpha.rs", &alphabet());
        let fresh_each_time = cache(allowance);
        let turns = allowance as usize + 1;
        let distinct: Vec<Step> = (0..repeats)
            .map(|line| search(&format!("ALPHA_{line:02}")))
            .collect();
        let reset = ran(&resetting, distinct, Some(&fresh_each_time), true, turns).await;

        json!({
            "unchanged_results_use_bounded_refs": results[0] == first
                && bounded_ref(&results[1], &first)
                && search_results.iter().skip(1).all(|result| bounded_ref(result, &search_results[0])),
            "changed_content_returns_fresh": changed_on_disk == second
                && results[4] == second
                && results[5].contains("another revision")
                && !results[5].contains("pub fn first_000"),
            "full_content_retrieval_works": results[2] == first && digest_in(&results[1]).is_some(),
            "repeat_limit_exhausts": exhausted.as_ref().map(|it| it.allowance) == Some(allowance)
                && named == exhausted.as_ref().map(ToString::to_string)
                && named.as_deref().is_some_and(|reason| reason.contains("no-progress allowance")
                    && reason.contains("does not show that the work cannot be done")),
            "unbounded_paid_loop": bounded.requests.len() > allowance as usize + 1
                || search_results.len() != allowance as usize,
            "bounded_model_calls": bounded.requests.len(),
            "uncached_model_calls": uncached.requests.len(),
            "uncached_outcome_accepted": uncached.outcome.is_ok(),
            "reset_reason": reason_of(&reset.outcome),
            "reset_model_calls": reset.requests.len(),
            "reset_exhausted": fresh_each_time.exhausted().is_some(),
            "read_outcome_accepted": read.outcome.is_ok(),
        })
    })
}

#[test]
fn cache_revision_bound_tool_reads_and_stop_repeated_no_progress_search() {
    let measured = exercise(
        json!({"same_query_repeats":8,"max_repeated_queries":3,"content_change_control":true,"explicit_retrieval":true}),
    );
    assert_eq!(measured["unchanged_results_use_bounded_refs"], json!(true));
    assert_eq!(measured["changed_content_returns_fresh"], json!(true));
    assert_eq!(measured["full_content_retrieval_works"], json!(true));
    assert_eq!(measured["repeat_limit_exhausts"], json!(true));
    assert_eq!(measured["unbounded_paid_loop"], json!(false));

    assert_eq!(
        measured["read_outcome_accepted"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["bounded_model_calls"], json!(4), "{measured:#}");
    assert_eq!(
        measured["uncached_model_calls"],
        json!(9),
        "without the cache the same script pays for every repeat: {measured:#}"
    );
    assert_eq!(measured["uncached_outcome_accepted"], json!(true));
    assert_eq!(
        measured["reset_exhausted"],
        json!(false),
        "searches that each find new evidence never spend the allowance: {measured:#}"
    );
    assert!(
        measured["reset_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("turn budget of 4 was exhausted")),
        "new evidence resets the no-progress tracker and leaves the turn budget whole: \
         {measured:#}"
    );
    assert!(
        measured["reset_model_calls"].as_u64().unwrap() <= 4,
        "{measured:#}"
    );
}

async fn read_through(host: &ToolHost, cache: &ToolCache) -> String {
    let mut ctx = ToolContext::new();
    ctx.insert(host.clone());
    ctx.insert(cache.clone());
    ReadFile
        .call(
            &mut ctx,
            ReadFileArgs {
                path: BIG.to_string(),
                offset: None,
                limit: None,
            },
        )
        .await
        .expect("the read succeeds")
}

#[tokio::test]
async fn one_cache_never_answers_one_grant_with_another_grants_reference() {
    let shared = cache(3);
    let (left, _left_dir) = host();
    let (right, _right_dir) = host();
    let first = big("first");
    seeded(&left, BIG, &first);
    seeded(&right, BIG, &first);

    let left_first = read_through(&left, &shared).await;
    let right_first = read_through(&right, &shared).await;
    let left_again = read_through(&left, &shared).await;

    assert_eq!(left_first, first);
    assert_eq!(
        right_first, first,
        "the same arguments and the same bytes under another workspace grant are read fresh"
    );
    assert!(
        bounded_ref(&left_again, &first),
        "the same grant still gets its bounded reference: {left_again}"
    );
}

#[tokio::test]
async fn a_cache_whose_references_cannot_be_retrieved_is_refused_before_any_request() {
    let (plain, _plain_dir) = host();
    let refused = ran(&plain, vec![read_big()], Some(&cache(3)), false, 4).await;
    assert!(
        matches!(&refused.outcome, Err(AgentError::Unrunnable { reason }) if reason.contains("retrieve_result")),
        "a reference the model has no tool to expand is withheld evidence"
    );
    assert_eq!(refused.requests.len(), 0);

    let orphan = ran(&plain, vec![read_big()], None, true, 4).await;
    assert!(
        matches!(&orphan.outcome, Err(AgentError::Unrunnable { reason }) if reason.contains("retrieve_result")),
        "a retrieval tool without a cache holds nothing to retrieve"
    );
    assert_eq!(orphan.requests.len(), 0);
}

#[tokio::test]
async fn a_retrieval_is_refused_for_an_unknown_digest_or_a_range_past_the_answer() {
    let (reader, _reader_dir) = host();
    let first = big("first");
    seeded(&reader, BIG, &first);
    let held = cache(3);
    let unknown = "0".repeat(64);
    let read = ran(
        &reader,
        vec![
            read_big(),
            read_big(),
            Step::Call("retrieve_result", json!({"digest": unknown})),
            Step::Answer,
        ],
        Some(&held),
        true,
        8,
    )
    .await;
    let digest = digest_in(&read.results[1]).expect("the repeat is a bounded reference");
    let past = ran(
        &reader,
        vec![
            Step::Call(
                "retrieve_result",
                json!({"digest": digest, "start": 0, "end": first.len() + 1}),
            ),
            Step::Call(
                "retrieve_result",
                json!({"digest": digest, "start": 10, "end": 20}),
            ),
            Step::Answer,
        ],
        Some(&held),
        true,
        8,
    )
    .await;

    assert!(
        read.results[2].contains("holds no source"),
        "{:?}",
        read.results[2]
    );
    assert!(
        past.results[0].contains("is outside the"),
        "{:?}",
        past.results[0]
    );
    assert_eq!(past.results[1], first[10..20]);
}

#[test]
fn the_debug_form_of_a_cache_quotes_no_answer() {
    let held = cache(3);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (reader, _reader_dir) = host();
    let first = big("first");
    seeded(&reader, BIG, &first);
    runtime.block_on(read_through(&reader, &held));
    let reference = runtime.block_on(read_through(&reader, &held));
    let digest = digest_in(&reference).expect("the repeat is a bounded reference");
    let source = SourceRef {
        name: format!("read_file [\"{BIG}\",null,null]"),
        revision: digest.clone(),
        digest: Digest::parse(&digest).unwrap(),
        bytes: first.len() as u64,
    };
    let shown = format!(
        "{held:?} {source:?} {:?}",
        Lookup::Unchanged(source.clone())
    );
    assert!(!shown.contains("first_000"), "{shown}");
    assert!(!shown.contains(BIG), "{shown}");
    assert!(
        !shown.contains(&reader.workspace.root().display().to_string()),
        "{shown}"
    );
}

#[tokio::test]
async fn a_reference_retrieved_after_a_write_without_a_fresh_read_is_refused_as_stale() {
    let (reader, _reader_dir) = host();
    let first = big("first");
    seeded(&reader, BIG, &first);
    let held = cache(8);
    let read = ran(
        &reader,
        vec![
            read_big(),
            read_big(),
            Step::Call(
                "write_file",
                json!({"path": BIG, "contents": big("second")}),
            ),
            Step::RetrieveLatestRef,
            Step::Answer,
        ],
        Some(&held),
        true,
        8,
    )
    .await;
    assert_eq!(read.results.len(), 4, "{:#?}", read.results);
    assert!(
        read.results[3].contains("another revision") && !read.results[3].contains("first_000"),
        "a write after the reference makes its digest stale before any read sees the change: {:?}",
        read.results[3]
    );
}

#[tokio::test]
async fn ranged_and_search_references_that_cover_a_changed_file_are_refused_as_stale() {
    let (reader, _reader_dir) = host();
    let first = big("first");
    seeded(&reader, BIG, &first);
    let held = cache(8);
    let ranged = Step::Call("read_file", json!({"path": BIG, "offset": 1, "limit": 10}));
    let searched = search("pub fn first_00");
    let read = ran(
        &reader,
        vec![
            ranged.clone(),
            ranged,
            searched.clone(),
            searched,
            Step::Call(
                "write_file",
                json!({"path": BIG, "contents": big("second")}),
            ),
            read_big(),
            Step::RetrieveRef(0),
            Step::RetrieveRef(1),
            Step::Answer,
        ],
        Some(&held),
        true,
        12,
    )
    .await;
    assert_eq!(read.results.len(), 8, "{:#?}", read.results);
    assert!(
        digest_in(&read.results[1]).is_some(),
        "{:?}",
        read.results[1]
    );
    assert!(
        digest_in(&read.results[3]).is_some(),
        "{:?}",
        read.results[3]
    );
    assert!(
        read.results[5].contains("second_000"),
        "the full read is done again and is fresh: {:?}",
        read.results[5]
    );
    let served: Vec<&str> = [(6, "a ranged read"), (7, "a search")]
        .into_iter()
        .filter(|(at, _)| {
            !read.results[*at].contains("another revision")
                || read.results[*at].contains("first_00")
        })
        .map(|(_, what)| what)
        .collect();
    assert!(
        served.is_empty(),
        "each reference that covers the changed file is refused as stale, and these were served: \
         {served:?}"
    );
}

async fn retrieve_through(
    host: &ToolHost,
    cache: &ToolCache,
    digest: &str,
) -> Result<String, String> {
    let mut ctx = ToolContext::new();
    ctx.insert(host.clone());
    ctx.insert(cache.clone());
    RetrieveResult
        .call(
            &mut ctx,
            RetrieveResultArgs {
                digest: digest.to_string(),
                start: None,
                end: None,
            },
        )
        .await
        .map_err(|refused| refused.to_string())
}

#[tokio::test]
async fn a_retrieval_under_another_grant_is_refused_as_unknown() {
    let shared = cache(3);
    let (left, _left_dir) = host();
    let (right, _right_dir) = host();
    let first = big("first");
    seeded(&left, BIG, &first);
    seeded(&right, BIG, &big("other"));

    read_through(&left, &shared).await;
    let reference = read_through(&left, &shared).await;
    let digest = digest_in(&reference).expect("the repeat is a bounded reference");

    let across = retrieve_through(&right, &shared, &digest).await;
    let own = retrieve_through(&left, &shared, &digest).await;

    assert!(
        across
            .as_ref()
            .is_err_and(|refused| refused.contains("holds no source")),
        "another workspace cannot read this workspace's answer by its digest: {across:?}"
    );
    assert_eq!(own, Ok(first));
}

#[tokio::test]
async fn an_unchanged_search_is_not_recorded_as_a_search_that_found_nothing() {
    let held = cache(8);
    let (searcher, _searcher_dir) = host();
    for _ in 0..2 {
        let mut ctx = ToolContext::new();
        ctx.insert(searcher.clone());
        ctx.insert(held.clone());
        SearchFiles
            .call(
                &mut ctx,
                SearchFilesArgs {
                    text: "no line holds this".to_string(),
                    path: None,
                },
            )
            .await
            .expect("the search runs");
    }
    let flags: Vec<bool> = searcher
        .receipts()
        .calls
        .iter()
        .map(|call| call.found_nothing)
        .collect();
    assert_eq!(
        flags,
        vec![true, false],
        "the first search found nothing, and the repeat answered with a reference"
    );
}

#[tokio::test]
async fn an_edit_a_check_and_a_command_each_make_an_earlier_reference_stale() {
    let mutations = [
        (
            "edit_file",
            Step::Call(
                "edit_file",
                json!({"path": BIG, "find": "first_000", "replace": "edited_000"}),
            ),
        ),
        ("run_check", Step::Call("run_check", json!({}))),
        (
            "run_command",
            Step::Call("run_command", json!({"program": "git", "args": ["status"]})),
        ),
    ];
    let mut served = Vec::new();
    for (name, mutation) in mutations {
        let (mut reader, _reader_dir) = host();
        reader.commands = Arc::new(vec![DeclaredCommand {
            program: "git".to_string(),
            args: vec!["status".to_string()],
            extend: Extend::None,
        }]);
        let first = big("first");
        seeded(&reader, BIG, &first);
        let held = cache(8);
        let read = ran(
            &reader,
            vec![
                read_big(),
                read_big(),
                mutation,
                Step::RetrieveLatestRef,
                Step::Answer,
            ],
            Some(&held),
            true,
            8,
        )
        .await;
        assert_eq!(read.results.len(), 4, "{name}: {:#?}", read.results);
        assert!(
            digest_in(&read.results[1]).is_some(),
            "{name}: {:?}",
            read.results[1]
        );
        if !read.results[3].contains("another revision") || read.results[3].contains("first_001") {
            served.push(name);
        }
    }
    assert!(
        served.is_empty(),
        "a tool that can change the project makes every earlier reference stale, and these \
         served one: {served:?}"
    );
}
