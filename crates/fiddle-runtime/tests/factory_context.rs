mod fixture;

use fiddle_core::{AttemptId, Digest};
use fiddle_runtime::agent::ProjectRules;
use fiddle_runtime::factory::context::{
    ByteRange, ContextBound, ContextInputs, ContextPack, ContextRefused, DeclaredCommands, Excerpt,
    ProviderBody, RequestShape, RetrievalRefused, Section, SourceText, TokenEstimator,
    ATTEMPT_LABEL,
};
use fiddle_runtime::workspace::{DeclaredCommand, Extend, Workspace};
use fiddle_runtime::{completion_model, GatewayModel, Protocol, Thinking};
use rig_core::completion::{CompletionModel, CompletionRequest, Message, ToolDefinition};
use serde_json::{json, Value};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const RULES: &str = "Never change an assertion in a test.\nKeep every change inside src/.\n";

const ACCEPTANCE: &str =
    "ACCEPTANCE: the change is accepted only when `cargo test` passes on the final tree.";

const AUTHORITY: &str =
    "AUTHORITY: change files under src/ only, and do not push, publish or open a pull request.";

const FAULT: &str = "error[E0308]: mismatched types in src/lib.rs at line 3\n";

fn committed(repo: &Path) -> String {
    fixture::git(repo, &["add", "-A"]);
    fixture::git(
        repo,
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "rules",
        ],
    );
    fixture::git_says(repo, &["rev-parse", "HEAD"])
}

struct Project {
    _dir: tempfile::TempDir,
    rules: ProjectRules,
    base: String,
}

fn project() -> Project {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = fixture::trivial_repo(dir.path());
    std::fs::write(repo.join("CLAUDE.md"), RULES).unwrap();
    let base = committed(&repo);
    let workspace = Workspace::create(
        &repo,
        &dir.path().join("ws"),
        &AttemptId("01JQZX0000000000000000001".to_string()),
        CancellationToken::new(),
    )
    .expect("a workspace cut from the fixture's HEAD");
    let rules = ProjectRules::at(&workspace, workspace.cut_from()).expect("the rules are quoted");
    Project {
        _dir: dir,
        rules,
        base,
    }
}

fn diagnostic(bytes: usize, fault: &str) -> String {
    let mut text = String::new();
    let mut line = 0;
    while text.len() + fault.len() < bytes {
        let next = format!("warning: unused variable `v{line:05}` in src/lib.rs\n");
        if text.len() + next.len() + fault.len() > bytes {
            break;
        }
        text.push_str(&next);
        line += 1;
    }
    while text.len() + fault.len() < bytes {
        text.push('.');
    }
    text.push_str(fault);
    text
}

fn repository_map() -> String {
    (0..400)
        .map(|n| format!("src/module_{n:03}.rs\n"))
        .collect()
}

fn declared() -> Vec<DeclaredCommand> {
    vec![DeclaredCommand {
        program: "cargo".to_string(),
        args: vec!["test".to_string()],
        extend: Extend::None,
    }]
}

fn request_text() -> String {
    format!("Repair the project so that its check passes.\n{ACCEPTANCE}\n{AUTHORITY}\n")
}

fn source(name: &str, revision: &str, text: String) -> SourceText {
    SourceText {
        name: name.to_string(),
        revision: revision.to_string(),
        text,
    }
}

const MODEL: &str = "a-model-whose-name-the-deployment-chose-and-the-context-pack-counts";

fn a_second_tool() -> ToolDefinition {
    ToolDefinition {
        name: "search_files".to_string(),
        description: "search the project".to_string(),
        parameters: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
    }
}

fn a_tool() -> ToolDefinition {
    ToolDefinition {
        name: "read_file".to_string(),
        description: "read one file".to_string(),
        parameters: json!({"type": "object", "properties": {}}),
    }
}

fn assembled(
    project: &Project,
    diagnostic: String,
    revision: &str,
    bound: ContextBound,
) -> Result<ContextPack, ContextRefused> {
    assembled_with(project, request_text(), diagnostic, revision, bound)
}

fn assembled_with(
    project: &Project,
    request: String,
    diagnostic: String,
    revision: &str,
    bound: ContextBound,
) -> Result<ContextPack, ContextRefused> {
    let commands = declared();
    ContextPack::assemble(
        ContextInputs {
            rules: &project.rules,
            request: source("ticket", "ticket-rev-7", request),
            commands: DeclaredCommands {
                revision: &project.base,
                declared: &commands,
            },
            repository_map: source("repository map", &project.base, repository_map()),
            diagnostics: vec![source("check output", revision, diagnostic)],
        },
        shape(),
        bound,
        TokenEstimator::ConservativeBytes,
    )
}

fn content_digest(text: &str) -> Digest {
    Digest::of_fields("context_source", &[text.as_bytes()])
}

struct Wire {
    bytes: usize,
    model: String,
    tools: Value,
    system: String,
    user: String,
}

impl Wire {
    fn text(&self) -> String {
        format!("{}\n{}", self.system, self.user)
    }
}

fn texts(blocks: &Value) -> String {
    match blocks {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut read = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        let n = socket
            .read(&mut chunk)
            .await
            .expect("the request is readable");
        assert!(n > 0, "the client closed before sending a whole request");
        read.extend_from_slice(&chunk[..n]);
        let Some(end) = read.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&read[..end]).to_string();
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        if read.len() >= end + 4 + length {
            return read[end + 4..end + 4 + length].to_vec();
        }
    }
}

fn answer(protocol: Protocol) -> String {
    match protocol {
        Protocol::Messages => json!({
            "id": "msg_stub",
            "type": "message",
            "role": "assistant",
            "model": "a-model",
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {"input_tokens": 12, "output_tokens": 3,
                      "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
        }),
        Protocol::ChatCompletions => json!({
            "id": "chatcmpl-stub",
            "object": "chat.completion",
            "created": 0,
            "model": "a-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "done"},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15},
        }),
    }
    .to_string()
}

fn wire_of(body: &[u8]) -> Wire {
    let parsed: Value = serde_json::from_slice(body).expect("the request body is JSON");
    let messages: Vec<Value> = parsed["messages"].as_array().cloned().unwrap_or_default();
    let (system, rest): (Vec<&Value>, Vec<&Value>) = messages
        .iter()
        .partition(|message| message["role"] == "system");
    let system = match parsed.get("system") {
        Some(blocks) => texts(blocks),
        None => system
            .iter()
            .map(|message| texts(&message["content"]))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    Wire {
        bytes: body.len(),
        model: parsed["model"].as_str().unwrap_or_default().to_string(),
        tools: parsed["tools"].clone(),
        system,
        user: rest
            .iter()
            .map(|message| texts(&message["content"]))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

async fn sent_through(
    protocol: Protocol,
    thinking: Thinking,
    requests: Vec<CompletionRequest>,
) -> Vec<Wire> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback port is free");
    let address = listener.local_addr().expect("the port has an address");
    let count = requests.len();
    let reply = answer(protocol);
    let served = tokio::spawn(async move {
        let mut bodies = Vec::new();
        for _ in 0..count {
            let (mut socket, _) = listener.accept().await.expect("the client connects");
            bodies.push(read_request(&mut socket).await);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{reply}",
                reply.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("the answer is writable");
        }
        bodies
    });
    let model = completion_model(
        protocol,
        thinking,
        &format!("http://{address}"),
        "sk-loopback-only".to_string(),
        "LITELLM_API_KEY",
        MODEL,
    )
    .expect("a well-formed endpoint and credential build a model")
    .model;
    for request in requests {
        model
            .completion(request)
            .await
            .expect("the loopback answers");
    }
    served
        .await
        .expect("the loopback served every request")
        .iter()
        .map(|body| wire_of(body))
        .collect()
}

async fn sent_through_the_gateway(requests: Vec<CompletionRequest>) -> Vec<Wire> {
    sent_through(Protocol::Messages, Thinking::Default, requests).await
}

fn on_the_wire(
    protocol: Protocol,
    thinking: Thinking,
    requests: Vec<CompletionRequest>,
) -> Vec<Wire> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(sent_through(protocol, thinking, requests))
}

fn common_prefix(left: &str, right: &str) -> usize {
    left.bytes()
        .zip(right.bytes())
        .take_while(|(a, b)| a == b)
        .count()
}

fn of_section(pack: &ContextPack, section: Section) -> Vec<&Excerpt> {
    pack.excerpts()
        .iter()
        .filter(|excerpt| excerpt.section == section)
        .collect()
}

fn partitions(excerpt: &Excerpt) -> bool {
    let mut ranges: Vec<ByteRange> = excerpt
        .kept
        .iter()
        .chain(excerpt.omitted.iter())
        .copied()
        .collect();
    ranges.sort_by_key(|range| range.start);
    let mut at = 0;
    for range in &ranges {
        if range.start != at || range.end <= range.start {
            return false;
        }
        at = range.end;
    }
    at == excerpt.source.bytes
}

fn bound_on_the_wire(wire: &Wire, excerpt: &Excerpt) -> bool {
    let digest = excerpt.source.digest.to_string();
    let text = wire.text();
    text.lines().any(|line| {
        line.contains(&digest)
            && line.contains(&format!("`{}`", excerpt.source.revision))
            && excerpt
                .omitted
                .iter()
                .all(|range| line.contains(&format!("{}..{}", range.start, range.end)))
    })
}

fn kept_text<'a>(full: &'a str, excerpt: &Excerpt) -> Vec<&'a str> {
    excerpt
        .kept
        .iter()
        .map(|range| &full[range.start as usize..range.end as usize])
        .collect()
}

fn reassembled(pack: &ContextPack, excerpt: &Excerpt, full: &str, page: u64) -> Option<String> {
    let mut ranges: Vec<(ByteRange, bool)> = excerpt
        .kept
        .iter()
        .map(|range| (*range, true))
        .chain(excerpt.omitted.iter().map(|range| (*range, false)))
        .collect();
    ranges.sort_by_key(|(range, _)| range.start);
    let mut text = String::new();
    for (range, kept) in ranges {
        if kept {
            text.push_str(&full[range.start as usize..range.end as usize]);
            continue;
        }
        let mut at = range.start;
        while at < range.end {
            let end = (at + page).min(range.end);
            let read = pack
                .retrieve(&excerpt.source, ByteRange { start: at, end })
                .ok()?;
            text.push_str(read);
            at = end;
        }
    }
    Some(text)
}

fn exercise(input: Value) -> Value {
    let max_prompt_tokens = input["max_prompt_tokens"].as_u64().unwrap();
    let max_result_bytes = input["max_result_bytes"].as_u64().unwrap();
    let large = input["large_diagnostic_bytes"].as_u64().unwrap() as usize;
    let change_attempt_only = input["change_attempt_only"].as_bool().unwrap();
    let bound = ContextBound {
        max_prompt_tokens,
        max_result_bytes,
    };
    let project = project();
    let first = diagnostic(large, FAULT);
    let second = diagnostic(large, "error[E0599]: no method named `len` in src/lib.rs\n");
    assert_eq!(first.len(), large);
    assert_eq!(second.len(), large);

    let pack = assembled(&project, first.clone(), "check-rev-1", bound).expect("the pack fits");
    let changed =
        assembled(&project, second.clone(), "check-rev-2", bound).expect("the changed pack fits");

    let attempt_two = match change_attempt_only {
        true => "attempt-0002",
        false => "attempt-0001",
    };
    let requests = vec![
        attempted(&pack, "attempt-0001").expect("the first attempt fits"),
        attempted(&pack, attempt_two).expect("the second attempt fits"),
        attempted(&changed, "attempt-0001").expect("the changed attempt fits"),
    ];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let wires = runtime.block_on(sent_through_the_gateway(requests));
    let (one, two, three) = (&wires[0], &wires[1], &wires[2]);

    let diagnostics = of_section(&pack, Section::Diagnostic);
    let diagnostic_excerpt = diagnostics[0];
    let kept_bytes: u64 = diagnostic_excerpt
        .kept
        .iter()
        .map(|range| range.end - range.start)
        .sum();
    let within_prompt_bound = wires
        .iter()
        .all(|wire| (wire.bytes as u64) <= max_prompt_tokens)
        && pack.estimated_tokens() <= max_prompt_tokens
        && kept_bytes <= max_result_bytes
        && kept_bytes > 0
        && one.user.len() < large;

    let attempt_at = one.user.find(ATTEMPT_LABEL);
    let shared = common_prefix(&one.user, &two.user);
    let last_binding = pack
        .excerpts()
        .iter()
        .filter_map(|excerpt| {
            one.user
                .find(&excerpt.source.digest.to_string())
                .or_else(|| {
                    one.system
                        .find(&excerpt.source.digest.to_string())
                        .map(|_| 0)
                })
        })
        .max();
    let prefix_stable = one.tools == two.tools
        && one.system == two.system
        && one.user != two.user
        && one.user.contains("attempt-0001")
        && two.user.contains("attempt-0002")
        && attempt_at.is_some_and(|at| shared >= at && last_binding.is_some_and(|last| last < at))
        && one.system == three.system
        && one.tools == three.tools;

    let sections = [
        Section::Rules,
        Section::Request,
        Section::Commands,
        Section::RepositoryMap,
        Section::Diagnostic,
    ];
    let rules = of_section(&pack, Section::Rules);
    let request = of_section(&pack, Section::Request);
    let sources_and_omissions_present = sections
        .iter()
        .all(|section| of_section(&pack, *section).len() == 1)
        && pack
            .excerpts()
            .iter()
            .all(|excerpt| partitions(excerpt) && bound_on_the_wire(one, excerpt))
        && diagnostic_excerpt.source.digest == content_digest(&first)
        && diagnostic_excerpt.source.revision == "check-rev-1"
        && diagnostic_excerpt.source.bytes == large as u64
        && !diagnostic_excerpt.omitted.is_empty()
        && kept_text(&first, diagnostic_excerpt)
            .iter()
            .all(|kept| one.user.contains(kept))
        && one.user.contains(FAULT)
        && rules[0].source.revision == project.base
        && rules[0].omitted.is_empty()
        && one.system.contains(RULES)
        && request[0].omitted.is_empty()
        && request[0].source.digest == content_digest(&request_text())
        && one.system.contains(ACCEPTANCE)
        && one.system.contains(AUTHORITY);

    let full_evidence_retrievable =
        reassembled(&pack, diagnostic_excerpt, &first, max_result_bytes).is_some_and(|text| {
            text == first && content_digest(&text) == diagnostic_excerpt.source.digest
        }) && matches!(
            pack.retrieve(
                &diagnostic_excerpt.source,
                ByteRange {
                    start: 0,
                    end: large as u64
                }
            ),
            Err(RetrievalRefused::OverResultBound { .. })
        );

    let renewed = of_section(&changed, Section::Diagnostic)[0];
    let old_digest = diagnostic_excerpt.source.digest.to_string();
    let changed_revision_invalidates_excerpt = renewed.source.revision == "check-rev-2"
        && renewed.source.digest == content_digest(&second)
        && renewed.source.digest != diagnostic_excerpt.source.digest
        && three.user.contains(&renewed.source.digest.to_string())
        && !three.user.contains(&old_digest)
        && !three.user.contains("check-rev-1")
        && three.user.contains("error[E0599]")
        && !three.user.contains(FAULT)
        && matches!(
            changed.retrieve(&diagnostic_excerpt.source, ByteRange { start: 0, end: 16 }),
            Err(RetrievalRefused::Stale { .. })
        )
        && pack
            .retrieve(&diagnostic_excerpt.source, ByteRange { start: 0, end: 16 })
            .is_ok_and(|read| read == &first[..16]);

    json!({
        "within_prompt_bound": within_prompt_bound,
        "prefix_stable": prefix_stable,
        "sources_and_omissions_present": sources_and_omissions_present,
        "full_evidence_retrievable": full_evidence_retrievable,
        "changed_revision_invalidates_excerpt": changed_revision_invalidates_excerpt,
    })
}

#[test]
fn build_bounded_context_with_stable_prefixes_and_source_bindings() {
    let measured = exercise(
        json!({"max_prompt_tokens":32000,"max_result_bytes":16384,"large_diagnostic_bytes":65536,"change_attempt_only":true}),
    );
    assert_eq!(measured["within_prompt_bound"], json!(true));
    assert_eq!(measured["prefix_stable"], json!(true));
    assert_eq!(measured["sources_and_omissions_present"], json!(true));
    assert_eq!(measured["full_evidence_retrievable"], json!(true));
    assert_eq!(
        measured["changed_revision_invalidates_excerpt"],
        json!(true)
    );
}

fn required_tokens(project: &Project) -> u64 {
    let roomy = ContextBound {
        max_prompt_tokens: 1_000_000,
        max_result_bytes: 1,
    };
    assembled(project, diagnostic(4096, FAULT), "check-rev-1", roomy)
        .expect("a roomy bound admits the brief")
        .estimated_tokens()
}

#[test]
fn a_brief_whose_required_part_cannot_fit_is_refused_and_names_no_content() {
    let project = project();
    let required = required_tokens(&project);
    let bound = ContextBound {
        max_prompt_tokens: required / 2,
        max_result_bytes: 16384,
    };
    let refused = match assembled(&project, diagnostic(65536, FAULT), "check-rev-1", bound) {
        Err(refused) => refused,
        Ok(pack) => panic!(
            "a bound of half the required brief admitted a pack of {} tokens",
            pack.estimated_tokens()
        ),
    };
    let ContextRefused::BriefOverBound {
        required_tokens,
        max_prompt_tokens,
    } = refused
    else {
        panic!("the refusal is not BriefOverBound: {refused:?}");
    };
    assert_eq!(max_prompt_tokens, required / 2);
    assert!(required_tokens > max_prompt_tokens, "{required_tokens}");
    let told = format!("{refused}\n{refused:?}");
    for content in [
        RULES.trim(),
        ACCEPTANCE,
        AUTHORITY,
        project.base.as_str(),
        "src/",
    ] {
        assert!(
            !told.contains(content),
            "the refusal quoted content: {told}"
        );
    }
}

#[test]
fn a_tight_bound_shrinks_the_evidence_and_keeps_the_required_brief_whole() {
    let project = project();
    let required = required_tokens(&project);
    let bound = ContextBound {
        max_prompt_tokens: required + 2048,
        max_result_bytes: 16384,
    };
    let full = diagnostic(65536, FAULT);
    let pack = assembled(&project, full.clone(), "check-rev-1", bound).expect("the pack fits");
    let request = attempted(&pack, "attempt-0001").expect("the attempt fits");
    let sent = serde_json::to_vec(&request).unwrap();
    let text = String::from_utf8_lossy(&sent).to_string();
    let excerpt = of_section(&pack, Section::Diagnostic)[0];
    let kept: u64 = excerpt
        .kept
        .iter()
        .map(|range| range.end - range.start)
        .sum();
    assert!(
        (sent.len() as u64) <= bound.max_prompt_tokens,
        "{} > {}",
        sent.len(),
        bound.max_prompt_tokens
    );
    assert_eq!(
        TokenEstimator::ConservativeBytes.provider_body_tokens(&request, MODEL),
        sent.len() as u64
            + ProviderBody::FRAMING_BYTES
            + 2 * ProviderBody::FRAMING_BYTES_PER_TOOL
            + MODEL.len() as u64
            + 2
    );
    assert!(kept < 2048, "the evidence kept {kept} bytes");
    assert!(
        text.contains(ACCEPTANCE) && text.contains(AUTHORITY),
        "{text}"
    );
    assert!(partitions(excerpt));
    assert_eq!(
        reassembled(&pack, excerpt, &full, 16384).as_deref(),
        Some(full.as_str())
    );
}

#[test]
fn a_request_longer_than_the_result_bound_is_kept_whole_or_refused_never_cut() {
    let project = project();
    let filler = "The ticket describes the fault at length. ".repeat(150);
    let long = format!("{filler}\n{ACCEPTANCE}\n{AUTHORITY}\n{filler}");
    let bound = ContextBound {
        max_prompt_tokens: 32000,
        max_result_bytes: 4096,
    };
    let pack = assembled_with(
        &project,
        long.clone(),
        diagnostic(65536, FAULT),
        "check-rev-1",
        bound,
    )
    .expect("the pack fits");
    let request = of_section(&pack, Section::Request)[0];
    assert!(request.source.bytes > 4096, "{}", request.source.bytes);
    assert!(
        request.omitted.is_empty(),
        "the request was cut: {request:?}"
    );
    let sent = serde_json::to_string(&attempted(&pack, "attempt-0001").unwrap()).unwrap();
    assert!(sent.contains(ACCEPTANCE) && sent.contains(AUTHORITY));
    let tight = ContextBound {
        max_prompt_tokens: long.len() as u64,
        max_result_bytes: 4096,
    };
    assert!(matches!(
        assembled_with(
            &project,
            long,
            diagnostic(65536, FAULT),
            "check-rev-1",
            tight
        ),
        Err(ContextRefused::BriefOverBound { .. })
    ));
}

#[test]
fn a_declared_token_ratio_bounds_the_request_in_its_own_tokens() {
    let project = project();
    let per = std::num::NonZeroU64::new(4).unwrap();
    let estimator = TokenEstimator::BytesPerToken { bytes: per };
    assert_eq!(estimator.tokens(9), 3);
    assert_eq!(TokenEstimator::ConservativeBytes.tokens(9), 9);
    let commands = declared();
    let bound = ContextBound {
        max_prompt_tokens: 6000,
        max_result_bytes: 16384,
    };
    let pack = ContextPack::assemble(
        ContextInputs {
            rules: &project.rules,
            request: source("ticket", "ticket-rev-7", request_text()),
            commands: DeclaredCommands {
                revision: &project.base,
                declared: &commands,
            },
            repository_map: source("repository map", &project.base, repository_map()),
            diagnostics: vec![source(
                "check output",
                "check-rev-1",
                diagnostic(65536, FAULT),
            )],
        },
        shape(),
        bound,
        estimator,
    )
    .expect("the pack fits in its declared ratio");
    let sent = serde_json::to_vec(&attempted(&pack, "attempt-0001").unwrap()).unwrap();
    assert!((sent.len() as u64).div_ceil(4) <= 6000, "{}", sent.len());
    assert!(
        sent.len() as u64 > 6000,
        "the ratio admitted no more than bytes would"
    );
}

#[test]
fn the_debug_form_of_a_pack_quotes_no_source() {
    let project = project();
    let bound = ContextBound {
        max_prompt_tokens: 32000,
        max_result_bytes: 16384,
    };
    let pack = assembled(&project, diagnostic(65536, FAULT), "check-rev-1", bound).unwrap();
    let told = format!("{pack:?}");
    for content in [
        RULES.trim(),
        ACCEPTANCE,
        AUTHORITY,
        FAULT.trim(),
        "src/module_000.rs",
    ] {
        assert!(
            !told.contains(content),
            "the debug form quoted a source: {told}"
        );
    }
    assert!(told.contains("fiddle.context.v1"), "{told}");
}

#[test]
fn a_retrieval_is_refused_for_a_foreign_source_or_a_range_outside_it() {
    let project = project();
    let bound = ContextBound {
        max_prompt_tokens: 32000,
        max_result_bytes: 16384,
    };
    let full = diagnostic(65536, FAULT);
    let pack = assembled(&project, full, "check-rev-1", bound).expect("the pack fits");
    let excerpt = of_section(&pack, Section::Diagnostic)[0];
    let mut foreign = excerpt.source.clone();
    foreign.revision = "check-rev-9".to_string();
    assert!(matches!(
        pack.retrieve(&foreign, ByteRange { start: 0, end: 8 }),
        Err(RetrievalRefused::Stale { .. })
    ));
    let mut altered = excerpt.source.clone();
    altered.digest = content_digest("not held");
    assert!(matches!(
        pack.retrieve(&altered, ByteRange { start: 0, end: 8 }),
        Err(RetrievalRefused::Stale { .. })
    ));
    assert_eq!(
        pack.retrieve(&excerpt.source, ByteRange { start: 0, end: 8 }),
        Ok("warning:")
    );
    let mut unknown = excerpt.source.clone();
    unknown.name = "no such source".to_string();
    assert!(matches!(
        pack.retrieve(&unknown, ByteRange { start: 0, end: 8 }),
        Err(RetrievalRefused::Unknown { .. })
    ));
    let bytes = excerpt.source.bytes;
    assert!(matches!(
        pack.retrieve(
            &excerpt.source,
            ByteRange {
                start: bytes - 4,
                end: bytes + 4
            }
        ),
        Err(RetrievalRefused::OutOfRange { .. })
    ));
}

#[test]
fn an_attempt_identifier_over_its_cap_is_refused() {
    let project = project();
    let bound = ContextBound {
        max_prompt_tokens: 32000,
        max_result_bytes: 16384,
    };
    let pack = assembled(&project, diagnostic(4096, FAULT), "check-rev-1", bound).unwrap();
    let long = "a".repeat(65);
    assert!(matches!(
        attempted(&pack, &long),
        Err(ContextRefused::AttemptTooLong { .. })
    ));
}

fn gateway_named(model: &str) -> GatewayModel {
    completion_model(
        Protocol::Messages,
        Thinking::Default,
        "http://127.0.0.1:9",
        "sk-never-sent".to_string(),
        "LITELLM_API_KEY",
        model,
    )
    .expect("a well-formed endpoint and credential build a model")
    .model
}

fn shape() -> RequestShape {
    RequestShape::for_gateway(&gateway_named(MODEL), vec![a_tool(), a_second_tool()], 1024)
}

fn attempted(pack: &ContextPack, attempt: &str) -> Result<CompletionRequest, ContextRefused> {
    pack.request(&gateway_named(MODEL), attempt)
}

#[test]
fn the_gateway_sends_its_configured_model_and_the_pack_never_overrides_it() {
    let project = project();
    let pack = assembled(
        &project,
        diagnostic(4096, FAULT),
        "check-rev-1",
        binding(&project, 3000, 16384),
    )
    .unwrap();
    let request = attempted(&pack, "attempt-0001").unwrap();
    assert_eq!(
        request.model, None,
        "the pack named a model for the request"
    );
    let wire = on_the_wire(Protocol::Messages, Thinking::Default, vec![request]);
    assert_eq!(wire[0].model, MODEL);
    assert!(matches!(
        pack.request(&gateway_named("another-configured-model"), "attempt-0001"),
        Err(ContextRefused::ModelMismatch)
    ));
}

fn binding(project: &Project, slack: u64, max_result_bytes: u64) -> ContextBound {
    ContextBound {
        max_prompt_tokens: required_tokens(project) + slack,
        max_result_bytes,
    }
}

#[test]
fn the_stable_prefix_does_not_move_with_the_length_of_a_diagnostic() {
    let project = project();
    let bound = binding(&project, 8192 + 3000, 8192);
    let long = assembled(&project, diagnostic(65536, FAULT), "check-rev-1", bound).unwrap();
    let short = assembled(&project, diagnostic(9000, FAULT), "check-rev-2", bound).unwrap();
    let unbound = ContextBound {
        max_prompt_tokens: 1_000_000,
        max_result_bytes: 16384,
    };
    let roomy = assembled(&project, diagnostic(65536, FAULT), "check-rev-1", unbound).unwrap();
    let map = |pack: &ContextPack| of_section(pack, Section::RepositoryMap)[0].clone();
    let kept = |pack: &ContextPack| -> u64 {
        of_section(pack, Section::Diagnostic)[0]
            .kept
            .iter()
            .map(|range| range.end - range.start)
            .sum()
    };
    assert!(
        kept(&long) < kept(&roomy),
        "the bound does not bind: {} kept under it, {} without it",
        kept(&long),
        kept(&roomy)
    );
    assert!(
        !map(&long).kept.is_empty() && !map(&long).omitted.is_empty(),
        "the map is not cut in part: {:?}",
        map(&long)
    );
    assert_eq!(map(&long), map(&short));
    let wires = on_the_wire(
        Protocol::Messages,
        Thinking::Default,
        vec![
            attempted(&long, "attempt-0001").unwrap(),
            attempted(&short, "attempt-0001").unwrap(),
        ],
    );
    assert_ne!(wires[0].user, wires[1].user);
    assert_eq!(wires[0].tools, wires[1].tools);
    assert!(
        wires[0].system == wires[1].system,
        "the system prompt moved with the diagnostic: common prefix {} of {} and {} bytes",
        common_prefix(&wires[0].system, &wires[1].system),
        wires[0].system.len(),
        wires[1].system.len()
    );
}

#[test]
fn the_body_the_gateway_sends_stays_within_a_bound_that_binds() {
    let project = project();
    let bound = binding(&project, 3000, 16384);
    let pack = assembled(&project, diagnostic(65536, FAULT), "check-rev-1", bound).unwrap();
    let excerpt = of_section(&pack, Section::Diagnostic)[0];
    assert!(!excerpt.omitted.is_empty(), "the bound does not bind");
    assert!(
        pack.estimated_tokens() + 512 > bound.max_prompt_tokens,
        "the pack stopped {} tokens short of the bound, so the bound does not bind",
        bound.max_prompt_tokens - pack.estimated_tokens()
    );
    for (protocol, thinking) in [
        (Protocol::Messages, Thinking::Default),
        (Protocol::Messages, Thinking::Disabled),
        (Protocol::ChatCompletions, Thinking::Default),
    ] {
        let request = attempted(&pack, &"z".repeat(64)).unwrap();
        let serialized = ProviderBody::serialized_bytes(&request);
        let bounded = ProviderBody::bound_bytes(&request, MODEL);
        let wire = on_the_wire(protocol, thinking, vec![request]);
        assert_eq!(wire[0].model, MODEL);
        println!(
            "{} {}: wire {} serialized {} bound {} max {}",
            protocol.name(),
            thinking.name(),
            wire[0].bytes,
            serialized,
            bounded,
            bound.max_prompt_tokens
        );
        assert!(
            (wire[0].bytes as u64) <= bounded,
            "{} {}: the gateway sent {} bytes, over the {} the provider body bound states",
            protocol.name(),
            thinking.name(),
            wire[0].bytes,
            bounded
        );
        assert!(
            (wire[0].bytes as u64) <= bound.max_prompt_tokens,
            "{} {}: the gateway sent {} bytes against a bound of {}",
            protocol.name(),
            thinking.name(),
            wire[0].bytes,
            bound.max_prompt_tokens
        );
    }
}

fn assembled_with_diagnostics(
    project: &Project,
    diagnostics: Vec<SourceText>,
    bound: ContextBound,
) -> Result<ContextPack, ContextRefused> {
    let commands = declared();
    ContextPack::assemble(
        ContextInputs {
            rules: &project.rules,
            request: source("ticket", "ticket-rev-7", request_text()),
            commands: DeclaredCommands {
                revision: &project.base,
                declared: &commands,
            },
            repository_map: source("repository map", &project.base, repository_map()),
            diagnostics,
        },
        shape(),
        bound,
        TokenEstimator::ConservativeBytes,
    )
}

fn many_diagnostics(count: usize) -> Vec<SourceText> {
    (0..count)
        .map(|n| {
            source(
                &format!(
                    "check output of the lane named {}",
                    "l".repeat(120) + &n.to_string()
                ),
                &format!("check-rev-{n}"),
                diagnostic(2048, FAULT),
            )
        })
        .collect()
}

#[test]
fn a_refusal_over_the_diagnostics_reserve_reports_a_true_requirement() {
    let project = project();
    let stable = assembled_with_diagnostics(
        &project,
        Vec::new(),
        ContextBound {
            max_prompt_tokens: 1_000_000,
            max_result_bytes: 1,
        },
    )
    .unwrap()
    .estimated_tokens();
    let bound = ContextBound {
        max_prompt_tokens: stable + 4096 + 1000,
        max_result_bytes: 4096,
    };
    let (diagnostics, refused) = (1..60)
        .find_map(|count| {
            let diagnostics = many_diagnostics(count);
            assembled_with_diagnostics(&project, diagnostics.clone(), bound)
                .err()
                .map(|refused| (diagnostics, refused))
        })
        .expect("some count of diagnostics is refused");
    let told = refused.to_string();
    let at = |max_prompt_tokens, max_result_bytes| {
        assembled_with_diagnostics(
            &project,
            diagnostics.clone(),
            ContextBound {
                max_prompt_tokens,
                max_result_bytes,
            },
        )
    };
    assert!(
        !told.contains("check output of the lane"),
        "the refusal quoted a source name: {told}"
    );
    let ContextRefused::DiagnosticsOverReserve {
        needed_tokens,
        max_prompt_tokens,
        reserve_bytes,
    } = refused
    else {
        panic!("the first refused count is not refused over the reserve: {refused:?}: {told}");
    };
    assert_eq!(max_prompt_tokens, bound.max_prompt_tokens);
    assert_eq!(reserve_bytes, 4096);
    assert!(needed_tokens > max_prompt_tokens, "{told}");
    assert!(!told.contains("cut to nothing"), "{told}");
    assert!(
        at(bound.max_prompt_tokens, bound.max_prompt_tokens).is_ok(),
        "a reserve as large as the bound still refuses {} diagnostics: {told}",
        diagnostics.len()
    );
    let (more, required_tokens) = (diagnostics.len()..200)
        .find_map(|count| {
            let diagnostics = many_diagnostics(count);
            match assembled_with_diagnostics(&project, diagnostics.clone(), bound) {
                Err(ContextRefused::BriefOverBound {
                    required_tokens, ..
                }) => Some((diagnostics, required_tokens)),
                _ => None,
            }
        })
        .expect("some count of diagnostics cannot fit even with every excerpt cut");
    let over = |max_prompt_tokens| {
        assembled_with_diagnostics(
            &project,
            more.clone(),
            ContextBound {
                max_prompt_tokens,
                max_result_bytes: 4096,
            },
        )
    };
    assert!(
        !matches!(
            over(required_tokens),
            Err(ContextRefused::BriefOverBound { .. })
        ),
        "a bound of the {required_tokens} tokens the refusal requires is refused as over it"
    );
    assert!(
        matches!(
            over(required_tokens - 1),
            Err(ContextRefused::BriefOverBound { .. })
        ),
        "a bound one under the {required_tokens} tokens the refusal requires is not refused"
    );
}

#[test]
fn every_legal_attempt_identifier_fits_a_pack_that_was_admitted() {
    let project = project();
    let required = required_tokens(&project);
    let worst = "\"".repeat(64);
    let mut admitted = 0;
    for slack in 2000..2300 {
        let bound = ContextBound {
            max_prompt_tokens: required + slack,
            max_result_bytes: 16384,
        };
        let flat = format!("{}{FAULT}", ".".repeat(65536 - FAULT.len()));
        let Ok(pack) = assembled(&project, flat, "check-rev-1", bound) else {
            continue;
        };
        admitted += 1;
        let request = attempted(&pack, &worst);
        assert!(
            request.is_ok(),
            "a pack admitted at {} tokens refused the attempt {worst}: {request:?}",
            bound.max_prompt_tokens
        );
    }
    assert!(admitted > 0, "no bound admitted a pack");
}

#[test]
fn the_turns_of_an_attempt_count_against_the_bound_and_a_request_past_it_is_not_built() {
    let project = project();
    let bound = ContextBound {
        max_prompt_tokens: required_tokens(&project) + 8192 + 40_000,
        max_result_bytes: 8192,
    };
    let pack = assembled(&project, diagnostic(4096, FAULT), "check-rev-1", bound).unwrap();
    let gateway = gateway_named(MODEL);
    let read = Message::assistant("read src/lib.rs");
    let short = vec![read.clone(), Message::user("pub fn last_index() {}")];
    let continued = pack
        .continued(&gateway, "attempt-0001", &short)
        .expect("a short turn fits the bound");
    let opening = attempted(&pack, "attempt-0001").unwrap();
    assert_eq!(
        continued.chat_history.len(),
        opening.chat_history.len() + 2,
        "the turns follow the two messages of the pack"
    );
    let long = vec![read, Message::user("x".repeat(60_000))];
    match pack.continued(&gateway, "attempt-0001", &long) {
        Err(ContextRefused::TurnsOverBound {
            required_tokens,
            max_prompt_tokens,
        }) => {
            assert_eq!(max_prompt_tokens, bound.max_prompt_tokens);
            assert!(required_tokens > bound.max_prompt_tokens);
        }
        other => panic!("a turn past the bound was not refused: {other:?}"),
    }
    assert!(matches!(
        pack.continued(
            &gateway_named("another-configured-model"),
            "attempt-0001",
            &short
        ),
        Err(ContextRefused::ModelMismatch)
    ));
}
