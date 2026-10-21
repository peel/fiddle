mod fixture;

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fiddle_runtime::agent::account::Metering;
use fiddle_runtime::agent::{
    conclude, Ability, AgentBudget, AgentError, Brief, Offer, ToolHost, ToolReceipts, RETURNS,
};
use fiddle_runtime::core::{
    CapabilityId, DefinitionContract, DefinitionDigest, DeploymentRule, Digest, EffectName,
    GenerationId, InvocationRef, NodeId, NodeKey, ProducerDigest, ProducerProfile, RequestKey,
    WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::agent_profile::{
    preflight, Cancellation, OutputProtocol, ProfileError, Terminal, TerminalAttempt, TerminalKind,
    TerminalPayloads, ToolChoiceMode, TransportProfile,
};
use fiddle_runtime::factory::artifact::{
    ArtifactKind, ObjectReader, ObjectWriter, ResolvedArtifact,
};
use fiddle_runtime::factory::record::OutputBinding;
use fiddle_runtime::factory::record_authority::{RecordAuthority, RecordScope};
use fiddle_runtime::factory::retain::{retain, Retention};
use fiddle_runtime::gateway::Transport;
use fiddle_runtime::workspace::{Workspace, WorkspaceCommand};
use fiddle_runtime::{completion_model, GitCli, Protocol, Thinking};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const NAMESPACE: &str = "fiddle/meta";
const INVOCATION: &str = "jira:ISP-6";
const PATIENT: Duration = Duration::from_secs(60);
const CREDENTIAL: &str = "sk-terminal-loopback-only-7c2e";
const SENTINEL: &str = "model-wrote-this-0b9f";
const PREAMBLE: &str = "Read the project and answer with one terminal value.";
const TASK: &str = "Decide whether the project needs a change.";

#[test]
fn permit_typed_terminal_results_across_supported_transports() {
    let measured = exercise(
        json!({"first_response":["finished","no_change","needs_input","rejected"],"mutation_required":false,"unsupported_profile":true}),
    );
    assert_eq!(measured["all_legal_terminals_accepted"], json!(true));
    assert_eq!(measured["forced_dummy_tool_calls"], json!(0));
    assert_eq!(measured["invalid_payload_refused"], json!(true));
    assert_eq!(measured["unsupported_profile_paid_calls"], json!(0));

    assert_eq!(
        measured["legal_terminals"],
        json!({
            "chat-completions-native": ["finished", "no_change", "needs_input", "rejected"],
            "chat-completions-prompted": ["finished", "no_change", "needs_input", "rejected"],
            "messages-native": ["finished", "no_change", "needs_input", "rejected"],
            "messages-prompted": ["finished", "no_change", "needs_input", "rejected"],
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["workspace_tools_offered_on_every_request"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["unsupported_refusals"],
        json!({
            "cache": "cache",
            "cache_unreported": "cache_unreported",
            "cancellation": "cancellation",
            "forced_tool_call": "forced_tool_call",
            "metering": "metering",
            "native_with_tools": "native_with_tools",
            "output": "output",
            "protocol": "protocol",
            "tool_choice": "tool_choice",
            "tools": "tools",
            "widened": "widened",
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["corrected_twins_accepted"],
        json!({
            "cache": true,
            "cache_unreported": true,
            "cancellation": true,
            "forced_tool_call": true,
            "metering": true,
            "native_with_tools": true,
            "output": true,
            "protocol": true,
            "tool_choice": true,
            "tools": true,
            "widened": true,
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["native_schema_terminals"],
        json!(["finished", "needs_input", "no_change", "rejected"]),
        "{measured:#}"
    );
    assert_eq!(
        measured["malformed"],
        json!({
            "extra_field": {"refused": "protocol", "requests": RETURNS + 1, "returned": RETURNS, "quotes_response": false},
            "not_json": {"refused": "protocol", "requests": RETURNS + 1, "returned": RETURNS, "quotes_response": false},
            "pairing": {"refused": "protocol", "requests": RETURNS + 1, "returned": RETURNS, "quotes_response": false},
            "unknown_terminal": {"refused": "protocol", "requests": RETURNS + 1, "returned": RETURNS, "quotes_response": false},
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["returned_then_accepted"],
        json!({"terminal": "no_change", "requests": 2}),
        "{measured:#}"
    );
    assert_eq!(
        measured["bounds"],
        json!({
            "changes_then_finishes": {"outcome": {"terminal": "finished", "changed_files": 1}, "requests": 2, "forced": 0},
            "over_cap": {"outcome": {"refused": "bounded", "changed_files": 1}, "requests": 2, "forced": 0},
            "unrunnable_check": {"refused": "unrunnable", "requests": 0},
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["model_bound"],
        json!({
            "messages_model": {"outcome": "unrunnable", "requests": 0},
            "chat_model": {"outcome": "no_change", "requests": 1},
        }),
        "{measured:#}"
    );
    for protocol in ["chat-completions", "messages"] {
        assert_eq!(
            measured["first_requests"][protocol]["without_schema"],
            json!(0),
            "every {protocol} attempt that sent a request carried the terminal schema on its first one: \
             {measured:#}"
        );
    }
    assert_eq!(
        measured["first_requests"],
        json!({
            "chat-completions": {"seen": 25, "without_schema": 0},
            "messages": {"seen": 10, "without_schema": 0},
        }),
        "the schema check read the first request of every attempt that sent one: {measured:#}"
    );
    assert_eq!(
        measured["reported_changes_agree"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["record_nodes"],
        json!([
            "terminal/chat-completions-native-finished",
            "terminal/chat-completions-native-needs_input",
            "terminal/chat-completions-native-no_change",
            "terminal/chat-completions-native-rejected",
            "terminal/chat-completions-prompted-finished",
            "terminal/chat-completions-prompted-needs_input",
            "terminal/chat-completions-prompted-no_change",
            "terminal/chat-completions-prompted-rejected",
            "terminal/messages-native-finished",
            "terminal/messages-native-needs_input",
            "terminal/messages-native-no_change",
            "terminal/messages-native-rejected",
            "terminal/messages-prompted-finished",
            "terminal/messages-prompted-needs_input",
            "terminal/messages-prompted-no_change",
            "terminal/messages-prompted-rejected",
            "terminal/returned-then-accepted",
        ]),
        "{measured:#}"
    );
    assert_eq!(
        measured["record_holds_the_accepted_terminals"],
        json!(true),
        "{measured:#}"
    );
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Finished {
    summary: String,
    changed_files: Vec<String>,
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

struct Toil;

impl TerminalPayloads for Toil {
    type Finished = Finished;
    type NoChange = NoChange;
    type NeedsInput = NeedsInput;
    type Rejected = Rejected;
}

fn exercise(input: Value) -> Value {
    assert_eq!(
        input["mutation_required"],
        json!(false),
        "this driver answers before any workspace change"
    );
    assert_eq!(
        input["unsupported_profile"],
        json!(true),
        "this driver runs the unsupported profiles"
    );
    let kinds: Vec<TerminalKind> = serde_json::from_value(input["first_response"].clone())
        .expect("first_response names terminal kinds");
    assert_eq!(kinds.len(), 4, "the four terminal kinds are exercised");
    block(measure(kinds))
}

async fn measure(kinds: Vec<TerminalKind>) -> Value {
    let mut tally = Tally::default();
    let world = World::new();
    let mut retained: Vec<(String, Value)> = Vec::new();
    let mut forced = 0;
    let mut offered_everywhere = true;

    let mut legal = serde_json::Map::new();
    let mut all_legal = true;
    for (name, profile, attempt) in [
        (
            "chat-completions-prompted",
            chat_profile(),
            tooled(OutputProtocol::Prompted),
        ),
        (
            "chat-completions-native",
            chat_profile(),
            toolless(OutputProtocol::Native),
        ),
        (
            "messages-native",
            messages_profile(),
            tooled(OutputProtocol::Native),
        ),
        (
            "messages-prompted",
            messages_profile(),
            tooled(OutputProtocol::Prompted),
        ),
    ] {
        let mut accepted = Vec::new();
        for kind in &kinds {
            let sent = legal_terminal(*kind);
            let strict = Strict::serve(profile.clone(), vec![Reply::Text(sent.to_string())]).await;
            let attempted = run(&strict, &profile, attempt.clone(), None).await;
            tally.note(&attempted);
            let log = strict.log();
            forced += log.forced;
            if !attempt.tools.is_empty() {
                offered_everywhere &= log.all_offered_workspace_tools();
            }
            let held = match attempted {
                Ok(Attempted {
                    outcome: Ok(terminal),
                    changed_files,
                    ..
                }) => {
                    let value = terminal
                        .to_value()
                        .expect("an accepted terminal serializes");
                    let held = terminal.kind() == *kind
                        && value == sent
                        && changed_files == 0
                        && log.requests.len() == 1
                        && log.refused == 0;
                    retained.push((format!("terminal/{name}-{}", kind.as_str()), value));
                    held
                }
                _ => false,
            };
            all_legal &= held;
            if held {
                accepted.push(json!(kind.as_str()));
            }
        }
        legal.insert(name.to_string(), Value::Array(accepted));
    }

    let mut unsupported_paid = 0;
    let mut refusals = serde_json::Map::new();
    let mut twins = serde_json::Map::new();
    let mut native_schema_terminals = Value::Null;
    for case in unsupported_cases() {
        let strict = Strict::serve(
            case.wire.clone(),
            vec![Reply::Text(no_change().to_string())],
        )
        .await;
        let refused = run(
            &strict,
            &case.declared,
            case.attempt.clone(),
            case.metering.as_ref(),
        )
        .await;
        tally.note(&refused);
        unsupported_paid += strict.log().requests.len();
        forced += strict.log().forced;
        refusals.insert(
            case.name.to_string(),
            json!(match &refused {
                Err(refusal) => profile_error_name(refusal),
                Ok(_) => "admitted",
            }),
        );

        let corrected = case.corrected;
        let strict = Strict::serve(
            corrected.wire.clone(),
            vec![Reply::Text(no_change().to_string())],
        )
        .await;
        let admitted = run(
            &strict,
            &corrected.declared,
            corrected.attempt.clone(),
            corrected.metering.as_ref(),
        )
        .await;
        tally.note(&admitted);
        let log = strict.log();
        forced += log.forced;
        if case.name == "output" {
            native_schema_terminals = log
                .requests
                .first()
                .map(|logged| terminals_in(&logged.body["output_config"]["format"]["schema"]))
                .unwrap_or_default();
        }
        twins.insert(
            case.name.to_string(),
            json!(
                matches!(
                    admitted,
                    Ok(Attempted {
                        outcome: Ok(Terminal::NoChange(_)),
                        changed_files: 0,
                        ..
                    })
                ) && log.requests.len() == 1
                    && log.refused == 0
            ),
        );
    }

    let mut malformed = serde_json::Map::new();
    for (name, answer) in malformed_answers() {
        let strict = Strict::serve(chat_profile(), vec![Reply::Text(answer.clone())]).await;
        let attempted = run(&strict, &chat_profile(), chat_attempt(), None).await;
        tally.note(&attempted);
        let log = strict.log();
        forced += log.forced;
        let (refused, quotes) = match &attempted {
            Ok(Attempted {
                outcome: Err(error),
                ..
            }) => {
                let rendered = format!("{error}\n{error:?}");
                (agent_error_name(error), rendered.contains(SENTINEL))
            }
            Ok(Attempted {
                outcome: Ok(terminal),
                ..
            }) => {
                retained.push((
                    format!("terminal/malformed-{name}"),
                    terminal
                        .to_value()
                        .expect("an accepted terminal serializes"),
                ));
                ("accepted", false)
            }
            Err(refusal) => (profile_error_name(refusal), false),
        };
        malformed.insert(
            name.to_string(),
            json!({
                "refused": refused,
                "requests": log.requests.len(),
                "returned": log.returned(),
                "quotes_response": quotes,
            }),
        );
    }

    let strict = Strict::serve(
        chat_profile(),
        vec![
            Reply::Text(malformed_answers()[1].1.clone()),
            Reply::Text(no_change().to_string()),
        ],
    )
    .await;
    let attempted = run(&strict, &chat_profile(), chat_attempt(), None).await;
    tally.note(&attempted);
    let log = strict.log();
    forced += log.forced;
    let returned_then_accepted = match attempted {
        Ok(Attempted {
            outcome: Ok(terminal),
            ..
        }) => {
            let kind = terminal.kind();
            retained.push((
                "terminal/returned-then-accepted".to_string(),
                terminal
                    .to_value()
                    .expect("an accepted terminal serializes"),
            ));
            json!({"terminal": kind.as_str(), "requests": log.requests.len()})
        }
        other => json!({"outcome": format!("{:?}", other.map(|c| c.outcome.map(|t| t.kind())))}),
    };

    let bounds = json!({
        "changes_then_finishes": changes_then_finishes(16, &mut tally).await,
        "over_cap": changes_then_finishes(0, &mut tally).await,
        "unrunnable_check": unrunnable_check(&mut tally).await,
    });

    let model_bound = json!({
        "messages_model": model_mismatch(Protocol::Messages, &mut tally).await,
        "chat_model": model_mismatch(Protocol::ChatCompletions, &mut tally).await,
    });

    let first_requests = tally.first_requests();
    let reported_changes_agree = !tally.reported_changes_agree.is_empty()
        && tally.reported_changes_agree.iter().all(|agree| *agree);

    let recorded = world.retain_and_read(&retained).await;
    let record_nodes: Vec<&String> = recorded.iter().map(|(node, _)| node).collect();
    let holds_accepted = recorded.len() == retained.len()
        && retained.iter().all(|(node, value)| {
            recorded
                .iter()
                .any(|(held, body)| held == node && body == value)
        });
    let malformed_absent = !record_nodes
        .iter()
        .any(|node| node.starts_with("terminal/malformed-"));
    let malformed_refused = malformed
        .values()
        .all(|case| case["refused"] == json!("protocol"));

    json!({
        "all_legal_terminals_accepted": all_legal,
        "forced_dummy_tool_calls": forced,
        "invalid_payload_refused": malformed_refused && malformed_absent,
        "unsupported_profile_paid_calls": unsupported_paid,
        "legal_terminals": legal,
        "workspace_tools_offered_on_every_request": offered_everywhere,
        "unsupported_refusals": refusals,
        "corrected_twins_accepted": twins,
        "native_schema_terminals": native_schema_terminals,
        "malformed": malformed,
        "returned_then_accepted": returned_then_accepted,
        "bounds": bounds,
        "model_bound": model_bound,
        "first_requests": first_requests,
        "reported_changes_agree": reported_changes_agree,
        "record_nodes": record_nodes,
        "record_holds_the_accepted_terminals": holds_accepted,
    })
}

fn terminals_in(schema: &Value) -> Value {
    let mut named: Vec<&str> = schema["anyOf"]
        .as_array()
        .map(|branches| {
            branches
                .iter()
                .filter_map(|branch| branch["properties"]["terminal"]["const"].as_str())
                .collect()
        })
        .unwrap_or_default();
    named.sort();
    json!(named)
}

fn legal_terminal(kind: TerminalKind) -> Value {
    let payload = match kind {
        TerminalKind::Finished => {
            json!({"summary": "the project already does this", "changed_files": []})
        }
        TerminalKind::NoChange => json!({"reason": "the ticket asks for what main holds"}),
        TerminalKind::NeedsInput => json!({"question": "which of the two endpoints is meant?"}),
        TerminalKind::Rejected => json!({"findings": ["the ticket asks to delete the audit log"]}),
    };
    json!({"terminal": kind.as_str(), "payload": payload})
}

fn no_change() -> Value {
    legal_terminal(TerminalKind::NoChange)
}

fn malformed_answers() -> Vec<(&'static str, String)> {
    vec![
        (
            "pairing",
            json!({"terminal": "needs_input", "payload": {"summary": SENTINEL, "changed_files": []}})
                .to_string(),
        ),
        (
            "unknown_terminal",
            json!({"terminal": SENTINEL, "payload": {"reason": "nothing to do"}}).to_string(),
        ),
        (
            "extra_field",
            json!({"terminal": "no_change", "payload": {"reason": "nothing to do"}, SENTINEL: true})
                .to_string(),
        ),
        (
            "not_json",
            format!("I read the project and {SENTINEL}, so nothing needs to change."),
        ),
    ]
}

async fn changes_then_finishes(max_changed_files: usize, tally: &mut Tally) -> Value {
    let finished = json!({
        "terminal": "finished",
        "payload": {"summary": "returned one", "changed_files": ["src/lib.rs"]},
    });
    let strict = Strict::serve(
        chat_profile(),
        vec![
            Reply::Tool(
                "write_file",
                json!({"path": "src/lib.rs", "contents": "pub fn f() -> u8 { 1 }\n"}),
            ),
            Reply::Text(finished.to_string()),
        ],
    )
    .await;
    let attempted = run_with(
        &strict,
        &chat_profile(),
        chat_attempt(),
        None,
        AgentBudget {
            max_changed_files,
            ..budget()
        },
        "git",
        None,
    )
    .await;
    tally.note(&attempted);
    let log = strict.log();
    let outcome = match attempted {
        Ok(Attempted {
            outcome: Ok(terminal),
            changed_files,
            ..
        }) => json!({"terminal": terminal.kind().as_str(), "changed_files": changed_files}),
        Ok(Attempted {
            outcome: Err(error),
            changed_files,
            ..
        }) => json!({"refused": agent_error_name(&error), "changed_files": changed_files}),
        Err(refusal) => json!({"refused": profile_error_name(&refusal)}),
    };
    json!({"outcome": outcome, "requests": log.requests.len(), "forced": log.forced})
}

async fn unrunnable_check(tally: &mut Tally) -> Value {
    let strict = Strict::serve(chat_profile(), vec![Reply::Text(no_change().to_string())]).await;
    let attempted = run_with(
        &strict,
        &chat_profile(),
        chat_attempt(),
        None,
        budget(),
        "fiddle-no-such-check-program",
        None,
    )
    .await;
    tally.note(&attempted);
    let refused = match attempted {
        Ok(Attempted {
            outcome: Err(error),
            ..
        }) => agent_error_name(&error),
        Ok(Attempted { outcome: Ok(_), .. }) => "accepted",
        Err(refusal) => profile_error_name(&refusal),
    };
    json!({"refused": refused, "requests": strict.log().requests.len()})
}

fn carries_terminal_schema(body: &Value) -> bool {
    let mut carriers = vec![
        body["response_format"]["json_schema"]["schema"].to_string(),
        body["output_config"]["format"]["schema"].to_string(),
    ];
    let texts = |content: &Value| -> Vec<String> {
        match content {
            Value::String(text) => vec![text.clone()],
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| part["text"].as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    };
    carriers.extend(texts(&body["system"]));
    for message in body["messages"].as_array().into_iter().flatten() {
        if message["role"] == "system" {
            carriers.extend(texts(&message["content"]));
        }
    }
    carriers.iter().any(|carrier| {
        TerminalKind::ALL
            .iter()
            .all(|kind| carrier.contains(&format!("\"const\":\"{}\"", kind.as_str())))
    })
}

async fn model_mismatch(model_protocol: Protocol, tally: &mut Tally) -> Value {
    let strict = Strict::serve(
        TransportProfile::supported(model_protocol),
        vec![Reply::Text(no_change().to_string())],
    )
    .await;
    let attempted = run_with(
        &strict,
        &chat_profile(),
        chat_attempt(),
        None,
        budget(),
        "git",
        Some(Protocol::ChatCompletions),
    )
    .await;
    tally.note(&attempted);
    let outcome = match attempted {
        Ok(Attempted {
            outcome: Ok(terminal),
            ..
        }) => terminal.kind().as_str(),
        Ok(Attempted {
            outcome: Err(error),
            ..
        }) => agent_error_name(&error),
        Err(refusal) => profile_error_name(&refusal),
    };
    json!({"outcome": outcome, "requests": strict.log().requests.len()})
}

struct Attempted {
    outcome: Result<Terminal<Toil>, AgentError>,
    changed_files: usize,
    first_request: Option<(&'static str, bool)>,
    reported_changes_agree: bool,
}

#[derive(Default)]
struct Tally {
    first_requests: Vec<(&'static str, bool)>,
    reported_changes_agree: Vec<bool>,
}

impl Tally {
    fn note(&mut self, attempted: &Result<Attempted, ProfileError>) {
        let Ok(attempted) = attempted else {
            return;
        };
        self.first_requests.extend(attempted.first_request);
        self.reported_changes_agree
            .push(attempted.reported_changes_agree);
    }

    fn first_requests(&self) -> Value {
        let mut first_requests = serde_json::Map::new();
        for (protocol, carrying) in &self.first_requests {
            let tally = first_requests
                .entry(protocol.to_string())
                .or_insert_with(|| json!({"seen": 0, "without_schema": 0}));
            tally["seen"] = json!(tally["seen"].as_u64().unwrap() + 1);
            if !carrying {
                tally["without_schema"] = json!(tally["without_schema"].as_u64().unwrap() + 1);
            }
        }
        Value::Object(first_requests)
    }
}

async fn run(
    strict: &Strict,
    declared: &TransportProfile,
    attempt: TerminalAttempt,
    metering: Option<&Metering>,
) -> Result<Attempted, ProfileError> {
    run_with(strict, declared, attempt, metering, budget(), "git", None).await
}

async fn run_with(
    strict: &Strict,
    declared: &TransportProfile,
    attempt: TerminalAttempt,
    metering: Option<&Metering>,
    budget: AgentBudget,
    check: &str,
    admit_as: Option<Protocol>,
) -> Result<Attempted, ProfileError> {
    let gateway = completion_model(
        strict.profile.protocol,
        Thinking::Default,
        &strict.base_url,
        CREDENTIAL.to_string(),
        "LITELLM_API_KEY",
        "a-model",
    )
    .expect("a loopback model builds");
    let transport = admit_as.unwrap_or(gateway.model.protocol());
    let admitted = preflight(declared, transport, attempt, metering)?;
    let (host, guard) = test_host(check);
    let outcome = conclude::<_, Toil>(
        gateway.model,
        &admitted,
        &gateway.redaction,
        host.clone(),
        budget,
        Brief {
            preamble: PREAMBLE,
            task: TASK,
        },
        None,
        None,
    )
    .await;
    let changed_files = host
        .workspace
        .changed_files()
        .expect("the changed-file set is readable")
        .len();
    drop(host);
    drop(guard);
    let first_request = strict.log().requests.first().map(|logged| {
        (
            strict.profile.protocol.name(),
            carries_terminal_schema(&logged.body),
        )
    });
    let reported_changes_agree = outcome
        .as_ref()
        .map_or(true, |concluded| concluded.changed.len() == changed_files);
    Ok(Attempted {
        outcome: outcome.map(|concluded| concluded.terminal),
        changed_files,
        first_request,
        reported_changes_agree,
    })
}

struct Unsupported {
    name: &'static str,
    wire: TransportProfile,
    declared: TransportProfile,
    attempt: TerminalAttempt,
    metering: Option<Metering>,
    corrected: Corrected,
}

struct Corrected {
    wire: TransportProfile,
    declared: TransportProfile,
    attempt: TerminalAttempt,
    metering: Option<Metering>,
}

fn same(
    name: &'static str,
    profile: TransportProfile,
    attempt: TerminalAttempt,
    corrected_profile: TransportProfile,
    corrected_attempt: TerminalAttempt,
) -> Unsupported {
    Unsupported {
        name,
        wire: profile.clone(),
        declared: profile,
        attempt,
        metering: None,
        corrected: Corrected {
            wire: corrected_profile.clone(),
            declared: corrected_profile,
            attempt: corrected_attempt,
            metering: None,
        },
    }
}

fn declaring(
    name: &'static str,
    declared: TransportProfile,
    attempt: TerminalAttempt,
    metering: Option<Metering>,
    corrected_declared: TransportProfile,
    corrected_metering: Option<Metering>,
) -> Unsupported {
    Unsupported {
        name,
        wire: chat_profile(),
        declared,
        attempt: attempt.clone(),
        metering,
        corrected: Corrected {
            wire: chat_profile(),
            declared: corrected_declared,
            attempt,
            metering: corrected_metering,
        },
    }
}

fn unsupported_cases() -> Vec<Unsupported> {
    let mut prompted_only = messages_profile();
    prompted_only.outputs = BTreeSet::from([OutputProtocol::Prompted]);
    let mut forcing_only = chat_profile();
    forcing_only.tool_choices = BTreeSet::from([ToolChoiceMode::Required]);
    let mut toolless = chat_profile();
    toolless.tools = false;
    let mut caching_chat = chat_profile();
    caching_chat.caches = true;
    let mut uncancellable = chat_profile();
    uncancellable.cancellation = Cancellation::Unsupported;
    let mut caching_unreported = messages_profile();
    caching_unreported.usage.reports_usage = false;
    let mut widened = chat_profile();
    widened.native_output_with_tools = true;
    vec![
        Unsupported {
            name: "widened",
            wire: chat_profile(),
            declared: widened,
            attempt: tooled(OutputProtocol::Native),
            metering: None,
            corrected: Corrected {
                wire: chat_profile(),
                declared: chat_profile(),
                attempt: tooled(OutputProtocol::Prompted),
                metering: None,
            },
        },
        same(
            "output",
            prompted_only,
            tooled(OutputProtocol::Native),
            messages_profile(),
            tooled(OutputProtocol::Native),
        ),
        same(
            "native_with_tools",
            chat_profile(),
            tooled(OutputProtocol::Native),
            chat_profile(),
            tooled(OutputProtocol::Prompted),
        ),
        same(
            "tool_choice",
            forcing_only,
            chat_attempt(),
            chat_profile(),
            chat_attempt(),
        ),
        same(
            "forced_tool_call",
            chat_profile(),
            TerminalAttempt {
                tool_choice: ToolChoiceMode::Required,
                ..chat_attempt()
            },
            chat_profile(),
            chat_attempt(),
        ),
        same(
            "tools",
            toolless,
            chat_attempt(),
            chat_profile(),
            chat_attempt(),
        ),
        declaring(
            "protocol",
            messages_profile(),
            chat_attempt(),
            None,
            chat_profile(),
            None,
        ),
        declaring(
            "cache",
            caching_chat,
            chat_attempt(),
            None,
            chat_profile(),
            None,
        ),
        declaring(
            "cancellation",
            uncancellable,
            chat_attempt(),
            None,
            chat_profile(),
            None,
        ),
        declaring(
            "metering",
            chat_profile(),
            chat_attempt(),
            Some(Metering::Tokens(messages_profile().usage)),
            chat_profile(),
            Some(Metering::Tokens(chat_profile().usage)),
        ),
        Unsupported {
            name: "cache_unreported",
            wire: messages_profile(),
            declared: caching_unreported,
            attempt: messages_attempt(),
            metering: None,
            corrected: Corrected {
                wire: messages_profile(),
                declared: messages_profile(),
                attempt: messages_attempt(),
                metering: None,
            },
        },
    ]
}

fn chat_profile() -> TransportProfile {
    TransportProfile::supported(Protocol::ChatCompletions)
}

fn messages_profile() -> TransportProfile {
    TransportProfile::supported(Protocol::Messages)
}

fn workspace_tools() -> Vec<Ability> {
    Offer::Repair.abilities(false)
}

fn tooled(output: OutputProtocol) -> TerminalAttempt {
    TerminalAttempt {
        output,
        tool_choice: ToolChoiceMode::Auto,
        tools: workspace_tools(),
        cancellable: true,
    }
}

fn toolless(output: OutputProtocol) -> TerminalAttempt {
    TerminalAttempt {
        tools: Vec::new(),
        ..tooled(output)
    }
}

fn chat_attempt() -> TerminalAttempt {
    tooled(OutputProtocol::Prompted)
}

fn messages_attempt() -> TerminalAttempt {
    tooled(OutputProtocol::Native)
}

fn profile_error_name(error: &ProfileError) -> &'static str {
    match error {
        ProfileError::Protocol { .. } => "protocol",
        ProfileError::ForcedToolCall(_) => "forced_tool_call",
        ProfileError::ToolChoice(_) => "tool_choice",
        ProfileError::Tools(_) => "tools",
        ProfileError::Output(_) => "output",
        ProfileError::NativeWithTools => "native_with_tools",
        ProfileError::Cancellation => "cancellation",
        ProfileError::Cache(_) => "cache",
        ProfileError::CacheUnreported => "cache_unreported",
        ProfileError::Metering => "metering",
        ProfileError::Widened(..) => "widened",
    }
}

fn agent_error_name(error: &AgentError) -> &'static str {
    match error {
        AgentError::Bounded { .. } => "bounded",
        AgentError::Cancelled => "cancelled",
        AgentError::Protocol { .. } => "protocol",
        AgentError::Provider { .. } => "provider",
        AgentError::Unanswered { .. } => "unanswered",
        AgentError::Unrunnable { .. } => "unrunnable",
    }
}

fn budget() -> AgentBudget {
    AgentBudget {
        max_turns: 8,
        max_tokens: 1024,
        max_tokens_total: None,
        deadline: PATIENT,
        max_changed_files: 16,
        tool_timeout: PATIENT,
    }
}

fn test_host(check: &str) -> (ToolHost, tempfile::TempDir) {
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
            program: check.to_string(),
            args: vec!["rev-parse".to_string(), "--is-inside-work-tree".to_string()],
            timeout: PATIENT,
        },
        commands: Arc::new(Vec::new()),
        command_timeout: PATIENT,
        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
    };
    (host, dir)
}

#[derive(Clone, Debug)]
enum Reply {
    Text(String),
    Tool(&'static str, Value),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Asked {
    Choice(ToolChoiceMode),
    Specific,
}

#[derive(Clone, Debug)]
struct Logged {
    tools: Vec<String>,
    body: Value,
}

#[derive(Clone, Debug, Default)]
struct Log {
    requests: Vec<Logged>,
    refused: usize,
    forced: usize,
}

impl Log {
    fn all_offered_workspace_tools(&self) -> bool {
        let wanted: BTreeSet<String> = workspace_tools()
            .iter()
            .map(|ability| ability.name().to_string())
            .collect();
        !self.requests.is_empty()
            && self.requests.iter().all(|logged| {
                wanted.is_subset(&logged.tools.iter().cloned().collect::<BTreeSet<_>>())
            })
    }

    fn returned(&self) -> usize {
        self.requests
            .iter()
            .filter(|logged| {
                logged
                    .body
                    .to_string()
                    .contains("fiddle refused that answer")
            })
            .count()
    }
}

struct Strict {
    profile: TransportProfile,
    base_url: String,
    log: Arc<Mutex<Log>>,
    served: tokio::task::JoinHandle<()>,
}

impl Drop for Strict {
    fn drop(&mut self) {
        self.served.abort();
    }
}

impl Strict {
    async fn serve(profile: TransportProfile, script: Vec<Reply>) -> Strict {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port is free");
        let address = listener.local_addr().expect("the port has an address");
        let log = Arc::new(Mutex::new(Log::default()));
        let state = Arc::clone(&log);
        let enforced = profile.clone();
        let served = tokio::spawn(async move {
            let mut answered = 0usize;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let Some((head, body)) = read_request(&mut socket).await else {
                    continue;
                };
                let (status, reply) =
                    answer(&enforced, &head, &body, &script, &mut answered, &state);
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        Strict {
            profile,
            base_url: format!("http://{address}"),
            log,
            served,
        }
    }

    fn log(&self) -> Log {
        self.log.lock().unwrap().clone()
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<(String, Value)> {
    let mut read = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        read.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&read).to_string();
        let Some(end) = text.find("\r\n\r\n") else {
            continue;
        };
        let head = text[..end].to_string();
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        if read.len() >= end + 4 + length {
            let body = serde_json::from_slice(&read[end + 4..end + 4 + length]).ok()?;
            return Some((head, body));
        }
    }
}

fn path_of(head: &str) -> &str {
    head.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("")
}

fn answer(
    profile: &TransportProfile,
    head: &str,
    body: &Value,
    script: &[Reply],
    answered: &mut usize,
    log: &Mutex<Log>,
) -> (&'static str, String) {
    let tools: Vec<String> = body["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| {
                    tool["name"]
                        .as_str()
                        .or_else(|| tool["function"]["name"].as_str())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    let mut log = log.lock().unwrap();
    log.requests.push(Logged {
        tools: tools.clone(),
        body: body.clone(),
    });
    let (route, native, asked) = match profile.protocol {
        Protocol::ChatCompletions => (
            path_of(head).ends_with("/chat/completions"),
            body.get("response_format").is_some(),
            match body.get("tool_choice") {
                None => Some(Asked::Choice(ToolChoiceMode::Auto)),
                Some(Value::String(choice)) => match choice.as_str() {
                    "auto" => Some(Asked::Choice(ToolChoiceMode::Auto)),
                    "none" => Some(Asked::Choice(ToolChoiceMode::None)),
                    "required" => Some(Asked::Choice(ToolChoiceMode::Required)),
                    _ => None,
                },
                Some(Value::Object(_)) => Some(Asked::Specific),
                Some(_) => None,
            },
        ),
        Protocol::Messages => (
            path_of(head) == "/v1/messages",
            body.get("output_config").is_some(),
            match body["tool_choice"]["type"].as_str() {
                None | Some("auto") => Some(Asked::Choice(ToolChoiceMode::Auto)),
                Some("none") => Some(Asked::Choice(ToolChoiceMode::None)),
                Some("any") => Some(Asked::Choice(ToolChoiceMode::Required)),
                Some("tool") => Some(Asked::Specific),
                Some(_) => None,
            },
        ),
    };
    let advertised = match asked {
        Some(Asked::Choice(mode)) => profile.tool_choices.contains(&mode),
        Some(Asked::Specific) | None => false,
    };
    let strict_refusal = !route
        || (!tools.is_empty() && !profile.tools)
        || (!tools.is_empty() && !advertised)
        || (native && !profile.outputs.contains(&OutputProtocol::Native))
        || (native && !tools.is_empty() && !profile.native_output_with_tools);
    if strict_refusal {
        log.refused += 1;
        return (
            "400 Bad Request",
            json!({"error": {"message": "this endpoint does not support that request", "type": "invalid_request_error"}})
                .to_string(),
        );
    }
    let forces = matches!(
        asked,
        Some(Asked::Choice(ToolChoiceMode::Required)) | Some(Asked::Specific)
    );
    if forces && !tools.is_empty() {
        log.forced += 1;
        return (
            "200 OK",
            tool_call(profile.protocol, "list_files", &json!({})),
        );
    }
    let reply = script
        .get(*answered)
        .or_else(|| script.last())
        .cloned()
        .unwrap_or(Reply::Text(String::new()));
    *answered += 1;
    match reply {
        Reply::Text(text) => ("200 OK", text_answer(profile.protocol, &text)),
        Reply::Tool(tool, args) => ("200 OK", tool_call(profile.protocol, tool, &args)),
    }
}

fn text_answer(protocol: Protocol, text: &str) -> String {
    match protocol {
        Protocol::ChatCompletions => json!({
            "id": "chatcmpl-strict",
            "object": "chat.completion",
            "created": 0,
            "model": "a-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": text},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15},
        }),
        Protocol::Messages => json!({
            "id": "msg_strict",
            "type": "message",
            "role": "assistant",
            "model": "a-model",
            "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {
                "input_tokens": 12,
                "output_tokens": 3,
                "cache_read_input_tokens": 0,
                "cache_creation_input_tokens": 0,
            },
        }),
    }
    .to_string()
}

fn tool_call(protocol: Protocol, tool: &str, args: &Value) -> String {
    match protocol {
        Protocol::ChatCompletions => json!({
            "id": "chatcmpl-forced",
            "object": "chat.completion",
            "created": 0,
            "model": "a-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_forced",
                        "type": "function",
                        "function": {"name": tool, "arguments": args.to_string()},
                    }],
                },
                "finish_reason": "tool_calls",
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15},
        }),
        Protocol::Messages => json!({
            "id": "msg_forced",
            "type": "message",
            "role": "assistant",
            "model": "a-model",
            "content": [{"type": "tool_use", "id": "toolu_forced", "name": tool, "input": args}],
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "usage": {
                "input_tokens": 12,
                "output_tokens": 3,
                "cache_read_input_tokens": 0,
                "cache_creation_input_tokens": 0,
            },
        }),
    }
    .to_string()
}

struct World {
    _dir: tempfile::TempDir,
    remote: PathBuf,
    clone: PathBuf,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&remote)],
        );
        let clone = dir.path().join("clone");
        git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "base"]);
        World {
            _dir: dir,
            remote,
            clone,
        }
    }

    async fn retain_and_read(&self, terminals: &[(String, Value)]) -> Vec<(String, Value)> {
        if terminals.is_empty() {
            return Vec::new();
        }
        let cancel = CancellationToken::new();
        let git = GitCli::new(
            PathBuf::from("git"),
            String::new(),
            "FIDDLE_GITHUB_TOKEN",
            PATIENT,
        );
        let store = RecordAuthority::open(
            &self.clone,
            path(&self.remote),
            NAMESPACE,
            work_key(),
            git,
            &cancel,
        )
        .await
        .expect("the record store opens");
        let writer = ObjectWriter::new(&self.clone).expect("the clone is a repository");
        let outputs: Vec<OutputBinding> = terminals
            .iter()
            .map(|(node, value)| output_for(&writer, node, value))
            .collect();
        let scope = RecordScope {
            capability: CapabilityId("record.retain"),
            project: "fiddle",
            invocation_ref: INVOCATION,
            deployment: &Allowed,
            cancel: &cancel,
        };
        match retain(&store, &scope, None, &outputs)
            .await
            .expect("the accepted terminals are retained")
        {
            Retention::Retained(_) => {}
            Retention::Conflict { .. } => panic!("a fresh record has no conflict"),
        }

        let head = store
            .read(&cancel)
            .await
            .expect("the record is readable")
            .expect("the record exists");
        let reader = ObjectReader::new(&self.clone).expect("the clone is a repository");
        let mut held: Vec<(String, Value)> = head
            .record()
            .outputs
            .iter()
            .map(|output| {
                let evidence = output
                    .artifacts
                    .iter()
                    .find(|artifact| artifact.kind == ArtifactKind::Evidence)
                    .expect("a retained output names its evidence");
                let body = match reader.resolve(evidence).expect("the evidence resolves") {
                    ResolvedArtifact::Evidence(bytes) => {
                        serde_json::from_slice(&bytes).expect("the evidence is the terminal")
                    }
                    other => panic!("the evidence resolved as {other:?}"),
                };
                (output.key.node.as_str().to_string(), body)
            })
            .collect();
        held.sort_by(|left, right| left.0.cmp(&right.0));
        held
    }
}

fn output_for(writer: &ObjectWriter, node: &str, value: &Value) -> OutputBinding {
    let bytes = serde_json::to_vec(value).unwrap();
    let evidence = writer
        .blob(ArtifactKind::Evidence, &bytes)
        .expect("the evidence is written");
    let candidate = writer
        .candidate(&[("terminal.json", &evidence)], "the accepted terminal")
        .expect("the candidate is written");
    let request = RequestKey::derive(&work_key(), "answer the brief", &[], &[]).unwrap();
    OutputBinding {
        key: NodeKey {
            generation: GenerationId::of(&request),
            node: NodeId::parse(node).unwrap(),
            definition: definition(),
            input: Digest::of_fields("test.input", &[b"brief"]),
        },
        producer: producer(),
        facts: vec![],
        artifacts: vec![candidate, evidence],
        evidence: vec![],
    }
}

fn definition() -> DefinitionDigest {
    DefinitionDigest::derive(&DefinitionContract {
        step_kind: "conclude".into(),
        input_schema: "brief.v1".into(),
        output_schema: "terminal.v1".into(),
        required_facts: vec![],
        minimum_authority: "Automatic".into(),
        acceptance: "the terminal matches its schema".into(),
    })
    .unwrap()
}

fn producer() -> ProducerDigest {
    ProducerDigest::derive(&ProducerProfile {
        model: "a-model".into(),
        reasoning: "medium".into(),
        prompt: "conclude".into(),
        tools: vec![],
        guides: vec![],
        context_policy: "bounded".into(),
        feedback: "none".into(),
    })
    .unwrap()
}

struct Allowed;

impl DeploymentPolicy for Allowed {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        DeploymentRule::Allow
    }
}

fn work_key() -> WorkKey {
    let invocation = INVOCATION.parse::<InvocationRef>().unwrap();
    WorkKey::derive("fiddle", &invocation).unwrap()
}

fn block<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let mut child = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fiddle test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "fiddle test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}
