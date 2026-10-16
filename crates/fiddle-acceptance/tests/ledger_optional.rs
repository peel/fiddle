mod support;

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};
use support::{accepted, Reply, Scenario, StubGateway};

const WORK_ID: &str = "fiddle-l1-demo";
const INVOCATION_REF: &str = "beans:fiddle-l1-demo";
const MODEL: &str = "a-model";
const MODEL_CREDENTIAL: &str = "LITELLM_API_KEY";
const MODEL_KEY: &str = "sk-model-key-for-the-ledger-lane-3c1e";
const LEDGER_TOKEN: &str = "fl-factory-token-must-never-leave-the-controller-8d2a";
const TOKEN_VARIABLE: &str = "FIDDLE_LEDGER_TOKEN_UNDER_TEST";
const FACTORY: &str = "fiddle-lane";
const ACTOR: &str = "fiddle-lane-agent";
const LEDGER_VARIABLES: [&str; 3] = [
    "FACTORY_LEDGER_URL",
    "FACTORY_LEDGER_TOKEN",
    "FACTORY_LEDGER_SPOOL",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Answers {
    Factory,
    Person,
    RefusingTheToken,
    RefusingTheSchema,
    IdentityUnavailable,
}

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    authorization: String,
    body: Vec<u8>,
}

struct Ledger {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Ledger {
    fn answering(answers: Answers) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let recorder = Arc::clone(&recorder);
                std::thread::spawn(move || serve(stream, answers, &recorder));
            }
        });
        Ledger { url, seen }
    }

    fn offline() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        drop(listener);
        Ledger {
            url,
            seen: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn posted(&self) -> Vec<Vec<u8>> {
        self.seen()
            .into_iter()
            .filter(|seen| seen.method == "POST" && seen.path == "/v1/records")
            .map(|seen| seen.body)
            .collect()
    }
}

fn serve(mut stream: TcpStream, answers: Answers, seen: &Arc<Mutex<Vec<Seen>>>) {
    let mut request = Vec::new();
    let mut chunk = [0u8; 8192];
    let head = loop {
        if let Some(at) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    };
    let head_text = String::from_utf8_lossy(&request[..head]).to_string();
    let header = |name: &str| {
        head_text
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_string())
            .unwrap_or_default()
    };
    let length: usize = header("content-length").parse().unwrap_or(0);
    while request.len() < head + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
    let mut first = head_text.lines().next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let body = request[head..].to_vec();
    seen.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(Seen {
            method: method.clone(),
            path: path.clone(),
            authorization: header("authorization"),
            body: body.clone(),
        });
    let (status, answer) = match (method.as_str(), path.as_str(), answers) {
        ("GET", "/v1/whoami", Answers::Person) => (
            200,
            json!({"kind": "person", "subject": "someone@example.com"}),
        ),
        ("GET", "/v1/whoami", Answers::IdentityUnavailable) => {
            (503, json!({"error": "unavailable"}))
        }
        ("POST", "/v1/records", Answers::IdentityUnavailable) => {
            let records = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|batch| batch["records"].as_array().map(Vec::len))
                .unwrap_or(0);
            (200, json!({"accepted": records, "duplicates": 0}))
        }
        ("GET", "/v1/whoami", Answers::RefusingTheToken) => {
            (401, json!({"error": "the token is revoked"}))
        }
        ("GET", "/v1/whoami", _) => (200, json!({"kind": "factory", "subject": FACTORY})),
        ("POST", "/v1/records", Answers::Factory) => {
            let records = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|batch| batch["records"].as_array().map(Vec::len))
                .unwrap_or(0);
            (200, json!({"accepted": records, "duplicates": 0}))
        }
        ("POST", "/v1/records", Answers::RefusingTheSchema) => (
            400,
            json!({"error": "records[0]: the schema refuses this record", "record_index": 0}),
        ),
        ("POST", "/v1/records", Answers::RefusingTheToken) => {
            (401, json!({"error": "the token is revoked"}))
        }
        ("POST", "/v1/records", Answers::Person) => {
            (403, json!({"error": "a person token writes no run"}))
        }
        _ => (404, json!({"error": "no such route"})),
    };
    let text = answer.to_string();
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 {status} Answer\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
            text.len()
        )
        .as_bytes(),
    );
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

fn reported(mut reply: Reply, usage: Value) -> Reply {
    reply.body["usage"] = usage;
    reply
}

fn counted(prompt: u64, completion: u64, cached: u64) -> Value {
    json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": prompt + completion,
        "prompt_tokens_details": {"cached_tokens": cached},
    })
}

fn a_repair_that_reports_its_usage() -> Vec<Reply> {
    let mut script = support::a_real_repair().into_iter();
    vec![
        reported(script.next().unwrap(), counted(100, 20, 30)),
        reported(script.next().unwrap(), counted(150, 40, 60)),
    ]
}

fn a_repair_that_reports_only_totals() -> Vec<Reply> {
    support::a_real_repair()
        .into_iter()
        .map(|reply| {
            reported(
                reply,
                json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 42}),
            )
        })
        .collect()
}

struct Lane {
    scenario: Scenario,
    gateway: StubGateway,
    env_dump: PathBuf,
}

struct LedgerSection<'a> {
    endpoint: &'a str,
    spool: PathBuf,
    policy: Option<&'a str>,
}

fn ledger_toml(section: &LedgerSection) -> String {
    let policy = section
        .policy
        .map(|rule| format!("policy = \"{rule}\"\n"))
        .unwrap_or_default();
    format!(
        "[ledger]\n\
         endpoint = \"{}\"\n\
         token = {{ env = \"{TOKEN_VARIABLE}\" }}\n\
         actor = \"{ACTOR}\"\n\
         spool = {}\n\
         {policy}\
         \n\
         [ledger.outcomes]\n\
         finished = {{ outcome = \"done\" }}\n\
         broken = {{ outcome = \"failed\" }}\n",
        section.endpoint,
        support::toml_string(&section.spool),
    )
}

fn lane(script: Vec<Reply>) -> Lane {
    let gateway = StubGateway::serving(script);
    let scenario = Scenario::new();
    scenario.write_work_item(WORK_ID, "open");
    let fixture = scenario.write_fixture_repo();
    let env_dump = scenario.dir().join("check-environment.txt");
    let check = format!(
        "env > '{}' && grep -q 'len - 1' src/lib.rs",
        env_dump.display()
    );
    scenario.append_config(&format!(
        "[agent]\n\
         model = \"{MODEL}\"\n\
         base_url = \"{}\"\n\
         api_key = {{ env = \"{MODEL_CREDENTIAL}\" }}\n\
         max_turns = 4\n\
         max_tokens = 512\n\
         max_changed_files = 4\n\
         deadline = \"300s\"\n\
         tool_timeout = \"300s\"\n\
         \n\
         [workspace]\n\
         root = {}\n\
         fixture = {}\n\
         check = {{ program = \"sh\", args = [\"-c\", {check:?}] }}\n\
         command_timeout = \"300s\"\n",
        gateway.base_url(),
        support::toml_string(&scenario.dir().join("workspaces")),
        support::toml_string(&fixture),
    ));
    Lane {
        scenario,
        gateway,
        env_dump,
    }
}

fn spool_of(lane: &Lane) -> PathBuf {
    lane.scenario.dir().join("host-spool").join("fiddle.ndjson")
}

fn run(lane: &Lane) -> Output {
    let mut command = lane.scenario.run_command(INVOCATION_REF);
    command
        .args(["--capability", "fixture_repair", "--json"])
        .env(MODEL_CREDENTIAL, MODEL_KEY)
        .env(TOKEN_VARIABLE, LEDGER_TOKEN);
    for variable in LEDGER_VARIABLES {
        command.env_remove(variable);
    }
    command.output().unwrap()
}

fn config_check(lane: &Lane, extra_env: &[(&str, String)]) -> Output {
    let mut command = lane.scenario.command();
    command
        .args([
            "config",
            "check",
            "--json",
            "--config",
            lane.scenario.config_path().to_str().unwrap(),
        ])
        .env(TOKEN_VARIABLE, LEDGER_TOKEN);
    for variable in LEDGER_VARIABLES {
        command.env_remove(variable);
    }
    for (name, value) in extra_env {
        command.env(name, value);
    }
    command.output().unwrap()
}

fn payload_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not JSON ({error}): {}\nstderr = {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn files_under(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = support::walkdir_files(root)
        .into_iter()
        .map(|path| {
            let relative = path.strip_prefix(root).unwrap().display().to_string();
            (relative, std::fs::read(&path).unwrap_or_default())
        })
        .collect();
    files.sort();
    files
}

struct Scrub {
    from: Vec<String>,
}

impl Scrub {
    fn of(lane: &Lane, payload: &Value, ledger: Option<&Ledger>) -> Scrub {
        let mut from = vec![lane.scenario.dir().display().to_string()];
        if let Ok(canonical) = lane.scenario.dir().canonicalize() {
            from.push(canonical.display().to_string());
        }
        from.push(lane.gateway.base_url());
        if let Some(ledger) = ledger {
            from.push(ledger.url.clone());
        }
        for key in ["attempt_id", "run_id"] {
            if let Some(id) = payload["activation"][key].as_str() {
                from.push(id.to_string());
            }
        }
        if let Some(report) = payload["report"].as_str() {
            for part in report.split('/') {
                if part.len() == 26 && part.chars().all(|c| c.is_ascii_alphanumeric()) {
                    from.push(part.to_string());
                }
            }
        }
        if let Some(records) = payload["export"]["records"].as_array() {
            from.extend(records.iter().filter_map(Value::as_str).map(str::to_string));
        }
        from.sort_by_key(|text| std::cmp::Reverse(text.len()));
        from.dedup();
        Scrub { from }
    }

    fn text(&self, text: &str) -> String {
        let mut scrubbed = text.to_string();
        for from in &self.from {
            scrubbed = scrubbed.replace(from.as_str(), "<scrubbed>");
        }
        scrubbed
    }

    fn value(&self, value: &Value) -> String {
        self.text(&value.to_string())
    }

    fn files(&self, files: &[(String, Vec<u8>)]) -> String {
        files
            .iter()
            .map(|(path, bytes)| {
                format!(
                    "{}\n{}\n",
                    self.text(path),
                    self.text(&String::from_utf8_lossy(bytes))
                )
            })
            .collect()
    }
}

struct Measured {
    status: Option<i32>,
    domain: String,
    evidence: String,
    effects: String,
    export: String,
    export_status: Value,
    outcome: Value,
    token_found: bool,
    bearer_sent: bool,
}

fn measure(lane: &Lane, ledger: Option<&Ledger>, out: &Output) -> Measured {
    let payload = payload_of(out);
    let scrub = Scrub::of(lane, &payload, ledger);
    let mut domain = payload.clone();
    let export = domain
        .as_object_mut()
        .and_then(|object| object.remove("export"))
        .unwrap_or(Value::Null);
    let bundle = lane.scenario.read_bundle(&payload);
    let mut effects = files_under(&lane.scenario.stub_root());
    effects.extend(
        files_under(&lane.scenario.report_dir().join(".attempts"))
            .into_iter()
            .map(|(path, bytes)| (format!("journal/{path}"), bytes)),
    );
    effects.extend(
        support::walkdir_dirs(lane.scenario.dir().join("workspaces"))
            .into_iter()
            .map(|path| (format!("workspace/{}", path.display()), Vec::new())),
    );
    let mut searched = files_under(lane.scenario.dir());
    searched.push(("stdout".to_string(), out.stdout.clone()));
    searched.push(("stderr".to_string(), out.stderr.clone()));
    for (index, body) in lane.gateway.request_bodies().into_iter().enumerate() {
        searched.push((format!("model request {index}"), body.into_bytes()));
    }
    if let Some(ledger) = ledger {
        for (index, seen) in ledger.seen().into_iter().enumerate() {
            searched.push((format!("ledger body {index}"), seen.body));
        }
    }
    let token_found = searched
        .iter()
        .any(|(_, bytes)| String::from_utf8_lossy(bytes).contains(LEDGER_TOKEN));
    let bearer_sent = ledger.is_some_and(|ledger| {
        ledger
            .seen()
            .iter()
            .any(|seen| seen.authorization == format!("Bearer {LEDGER_TOKEN}"))
    });
    assert!(
        lane.env_dump.exists(),
        "the check ran and wrote its environment, so the token search covers what a workspace \
         command is given: stdout = {payload}"
    );
    Measured {
        status: out.status.code(),
        domain: scrub.value(&domain),
        evidence: scrub.value(&bundle),
        effects: scrub.files(&effects),
        export: scrub.value(&export),
        export_status: export["status"].clone(),
        outcome: payload["outcome"].clone(),
        token_found,
        bearer_sent,
    }
}

fn under_mode(mode: &str) -> (Lane, Option<Ledger>, Output) {
    let lane = lane(a_repair_that_reports_its_usage());
    let spool = spool_of(&lane);
    let ledger = match mode {
        "absent" => None,
        "ok" | "policy-denied" => Some(Ledger::answering(Answers::Factory)),
        "offline" => Some(Ledger::offline()),
        "unauthorized" => Some(Ledger::answering(Answers::RefusingTheToken)),
        "schema-refused" => Some(Ledger::answering(Answers::RefusingTheSchema)),
        other => panic!("no ledger mode {other}"),
    };
    if let Some(ledger) = &ledger {
        lane.scenario.append_config(&ledger_toml(&LedgerSection {
            endpoint: &ledger.url,
            spool,
            policy: (mode == "policy-denied").then_some("deny"),
        }));
    }
    let out = run(&lane);
    (lane, ledger, out)
}

fn all_equal(values: &[String]) -> bool {
    values.windows(2).all(|pair| pair[0] == pair[1])
}

fn exercise(input: Value) -> Value {
    let modes: Vec<String> = input["ledger_modes"]
        .as_array()
        .expect("the input names its ledger modes")
        .iter()
        .map(|mode| mode.as_str().unwrap().to_string())
        .collect();
    let mut measured = Vec::new();
    let mut requests = Vec::new();
    let mut spooled = Vec::new();
    for mode in &modes {
        let (lane, ledger, out) = under_mode(mode);
        measured.push(measure(&lane, ledger.as_ref(), &out));
        requests.push(
            ledger
                .as_ref()
                .map(|ledger| ledger.seen().len())
                .unwrap_or(0),
        );
        spooled.push(
            std::fs::read(spool_of(&lane))
                .map(|bytes| {
                    bytes
                        .split(|byte| *byte == b'\n')
                        .filter(|line| !line.is_empty())
                        .count()
                })
                .unwrap_or(0),
        );
    }
    let domains: Vec<String> = measured.iter().map(|m| m.domain.clone()).collect();
    let evidence: Vec<String> = measured.iter().map(|m| m.evidence.clone()).collect();
    let effects: Vec<String> = measured.iter().map(|m| m.effects.clone()).collect();
    let statuses: Vec<String> = measured.iter().map(|m| format!("{:?}", m.status)).collect();
    let exports: BTreeSet<String> = measured.iter().map(|m| m.export.clone()).collect();
    for (mode, m) in modes.iter().zip(&measured) {
        eprintln!("{mode}: exit {:?} export {}", m.status, m.export);
    }
    json!({
        "domain_results_equal": all_equal(&domains),
        "domain_evidence_equal": all_equal(&evidence),
        "domain_effects_equal": all_equal(&effects),
        "exit_codes_equal": all_equal(&statuses),
        "export_diagnostics_distinct": exports.len() == modes.len(),
        "token_in_workspace": measured.iter().any(|m| m.token_found),
        "exit_codes": measured.iter().map(|m| json!(m.status)).collect::<Vec<_>>(),
        "outcomes": measured.iter().map(|m| m.outcome.clone()).collect::<Vec<_>>(),
        "export_statuses": measured.iter().map(|m| m.export_status.clone()).collect::<Vec<_>>(),
        "bearer_sent": measured.iter().map(|m| m.bearer_sent).collect::<Vec<_>>(),
        "ledger_requests": requests,
        "spooled_lines": spooled,
    })
}

#[test]
fn add_optional_ledger_configuration_and_preserve_domain_results() {
    let measured = exercise(
        json!({"ledger_modes":["absent","ok","offline","unauthorized","schema-refused","policy-denied"]}),
    );
    assert_eq!(measured["domain_results_equal"], json!(true), "{measured}");
    assert_eq!(measured["domain_evidence_equal"], json!(true), "{measured}");
    assert_eq!(measured["domain_effects_equal"], json!(true), "{measured}");
    assert_eq!(measured["exit_codes_equal"], json!(true), "{measured}");
    assert_eq!(
        measured["export_diagnostics_distinct"],
        json!(true),
        "{measured}"
    );
    assert_eq!(measured["token_in_workspace"], json!(false), "{measured}");
    assert_eq!(
        measured["exit_codes"],
        json!([0, 0, 0, 0, 0, 0]),
        "{measured}"
    );
    assert_eq!(
        measured["outcomes"],
        json!([
            "completed",
            "completed",
            "completed",
            "completed",
            "completed",
            "completed"
        ]),
        "{measured}"
    );
    assert_eq!(
        measured["export_statuses"],
        json!([
            "unconfigured",
            "delivered",
            "spooled",
            "refused",
            "refused",
            "denied"
        ]),
        "{measured}"
    );
    assert_eq!(
        measured["bearer_sent"],
        json!([false, true, false, true, true, false]),
        "the token reached the ledger, and only the ledger, so a search that finds it nowhere \
         else is a search for a value the run held: {measured}"
    );
    assert_eq!(
        measured["ledger_requests"][5],
        json!(0),
        "a denied export sends nothing: {measured}"
    );
    assert_eq!(
        measured["spooled_lines"],
        json!([0, 0, 1, 0, 0, 0]),
        "only the unreachable ledger spools, and it spools one batch: {measured}"
    );
}

#[test]
fn a_public_run_that_asks_a_model_exports_one_usage_line_per_model_it_called() {
    let (lane, ledger, out) = under_mode("ok");
    let ledger = ledger.expect("the ok mode configures a ledger");
    let payload = payload_of(&out);
    assert_eq!(out.status.code(), Some(0), "{payload}");
    assert_eq!(lane.gateway.served(), 2, "the run asked the model twice");
    let posted = ledger.posted();
    assert_eq!(
        posted.len(),
        1,
        "one batch at the activation boundary: {payload}"
    );
    let batch: Value = serde_json::from_slice(&posted[0]).unwrap();
    let finished: Vec<&Value> = batch["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|record| record["type"] == "run.finished")
        .collect();
    assert_eq!(finished.len(), 1, "{batch}");
    assert_eq!(
        finished[0]["usage"],
        json!([{
            "model": MODEL,
            "input_tokens": 250,
            "output_tokens": 60,
            "cache_read_tokens": 90,
            "cache_write_tokens": 0,
            "calls": 2,
        }]),
        "{batch}"
    );
    assert_eq!(
        payload["activation"]["usage"][0]["calls"],
        json!(2),
        "the report reads the same projection: {payload}"
    );
}

#[test]
fn a_model_that_reports_only_a_total_is_unreported_and_the_export_refuses() {
    let lane = lane(a_repair_that_reports_only_totals());
    let ledger = Ledger::answering(Answers::Factory);
    lane.scenario.append_config(&ledger_toml(&LedgerSection {
        endpoint: &ledger.url,
        spool: spool_of(&lane),
        policy: None,
    }));
    let out = run(&lane);
    let payload = payload_of(&out);
    assert_eq!(out.status.code(), Some(0), "{payload}");
    assert_eq!(payload["outcome"], json!("completed"), "{payload}");
    assert_eq!(
        payload["export"]["status"],
        json!("unexported"),
        "{payload}"
    );
    let diagnostics = payload["export"]["diagnostics"].to_string();
    assert!(
        diagnostics.contains("usage_unreported"),
        "a total with no parts is no usage the ledger can hold: {payload}"
    );
    assert!(
        ledger.posted().is_empty(),
        "zero counts are never sent as complete usage: {payload}"
    );
}

#[test]
fn an_export_flushes_the_spool_before_it_writes_its_own_batch() {
    let shared = tempfile::tempdir().unwrap();
    let spool = shared.path().join("fiddle.ndjson");

    let first = lane(a_repair_that_reports_its_usage());
    let offline = Ledger::offline();
    first.scenario.append_config(&ledger_toml(&LedgerSection {
        endpoint: &offline.url,
        spool: spool.clone(),
        policy: None,
    }));
    let out = run(&first);
    assert_eq!(payload_of(&out)["export"]["status"], json!("spooled"));
    let held = std::fs::read(&spool).expect("the unreachable ledger left a spooled batch");
    let held_line = held.strip_suffix(b"\n").unwrap_or(&held).to_vec();

    let second = lane(a_repair_that_reports_its_usage());
    let ledger = Ledger::answering(Answers::Factory);
    second.scenario.append_config(&ledger_toml(&LedgerSection {
        endpoint: &ledger.url,
        spool: spool.clone(),
        policy: None,
    }));
    let out = run(&second);
    let payload = payload_of(&out);
    assert_eq!(payload["export"]["status"], json!("delivered"), "{payload}");
    let posted = ledger.posted();
    assert_eq!(
        posted.len(),
        2,
        "the spooled batch and the new one: {payload}"
    );
    assert_eq!(
        posted[0], held_line,
        "the older spooled batch goes first, byte for byte"
    );
    assert_ne!(posted[1], held_line, "and the new batch after it");
    assert_eq!(
        std::fs::read(&spool).unwrap_or_default(),
        Vec::<u8>::new(),
        "an acknowledged spooled batch leaves the spool"
    );
}

#[test]
fn a_spool_inside_the_agent_workspace_is_refused_explicit_or_resolved() {
    let lane = lane(a_repair_that_reports_its_usage());
    let ledger = Ledger::answering(Answers::Factory);
    let inside = lane.scenario.dir().join("workspaces").join("spool.ndjson");
    lane.scenario.append_config(&ledger_toml(&LedgerSection {
        endpoint: &ledger.url,
        spool: inside.clone(),
        policy: None,
    }));
    let explicit = config_check(&lane, &[]);
    let stderr = String::from_utf8_lossy(&explicit.stderr).to_string();
    assert_eq!(explicit.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("inside the agent workspace"), "{stderr}");

    let refused = run(&lane);
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        lane.gateway.served(),
        0,
        "a refused configuration asks no model"
    );

    let resolved = lane_without_spool(&ledger);
    let inside_env = resolved
        .scenario
        .dir()
        .join("workspaces")
        .join("env-spool.ndjson");
    let by_env = config_check(
        &resolved,
        &[("FACTORY_LEDGER_SPOOL", inside_env.display().to_string())],
    );
    let stderr = String::from_utf8_lossy(&by_env.stderr).to_string();
    assert_eq!(by_env.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("inside the agent workspace"), "{stderr}");
    assert!(stderr.contains("(FACTORY_LEDGER_SPOOL)"), "{stderr}");

    let outside = resolved
        .scenario
        .dir()
        .join("host-spool")
        .join("env-spool.ndjson");
    let accepted_out = config_check(
        &resolved,
        &[("FACTORY_LEDGER_SPOOL", outside.display().to_string())],
    );
    assert_eq!(
        accepted_out.status.code(),
        Some(0),
        "the same configuration with the spool outside the workspace is accepted: {}",
        String::from_utf8_lossy(&accepted_out.stderr)
    );
}

fn lane_without_spool(ledger: &Ledger) -> Lane {
    let lane = lane(a_repair_that_reports_its_usage());
    lane.scenario.append_config(&format!(
        "[ledger]\n\
         endpoint = \"{}\"\n\
         token = {{ env = \"{TOKEN_VARIABLE}\" }}\n\
         actor = \"{ACTOR}\"\n",
        ledger.url
    ));
    lane
}

#[test]
fn config_check_reports_the_factory_identity_and_refuses_what_it_cannot_trust() {
    let factory = Ledger::answering(Answers::Factory);
    let lane_ok = lane(vec![accepted(json!({}))]);
    lane_ok.scenario.append_config(&ledger_toml(&LedgerSection {
        endpoint: &factory.url,
        spool: spool_of(&lane_ok),
        policy: None,
    }));
    let out = config_check(&lane_ok, &[]);
    let payload = payload_of(&out);
    assert_eq!(out.status.code(), Some(0), "{payload}");
    assert_eq!(
        payload["ledger"]["identity"]["kind"],
        json!("factory"),
        "{payload}"
    );
    assert_eq!(
        payload["ledger"]["identity"]["factory"],
        json!(FACTORY),
        "{payload}"
    );
    assert_eq!(
        payload["ledger"]["token"],
        json!({"env": TOKEN_VARIABLE}),
        "{payload}"
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains(LEDGER_TOKEN));
    assert!(!String::from_utf8_lossy(&out.stderr).contains(LEDGER_TOKEN));
    assert!(
        factory.seen().iter().any(|seen| seen.path == "/v1/whoami"
            && seen.authorization == format!("Bearer {LEDGER_TOKEN}")),
        "config check asked whoami with the configured token"
    );

    for (answers, said) in [
        (Answers::Person, "person"),
        (Answers::RefusingTheToken, "401"),
    ] {
        let ledger = Ledger::answering(answers);
        let lane = lane(vec![accepted(json!({}))]);
        lane.scenario.append_config(&ledger_toml(&LedgerSection {
            endpoint: &ledger.url,
            spool: spool_of(&lane),
            policy: None,
        }));
        let out = config_check(&lane, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains(said), "{stderr}");
        assert!(!stderr.contains(LEDGER_TOKEN), "{stderr}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains(LEDGER_TOKEN));
    }

    let unknown = lane(vec![accepted(json!({}))]);
    unknown.scenario.append_config(&format!(
        "[ledger]\nendpoint = \"{}\"\ntoken = {{ env = \"{TOKEN_VARIABLE}\" }}\nactor = \"{ACTOR}\"\ncolour = \"red\"\n",
        factory.url
    ));
    let out = config_check(&unknown, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("unknown field in `ledger`") && !stderr.contains("colour"),
        "{stderr}"
    );

    let written = lane(vec![accepted(json!({}))]);
    written.scenario.append_config(&format!(
        "[ledger]\nendpoint = \"{}\"\ntoken = \"{LEDGER_TOKEN}\"\nactor = \"{ACTOR}\"\n",
        factory.url
    ));
    let out = config_check(&written, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(!stderr.contains(LEDGER_TOKEN), "{stderr}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains(LEDGER_TOKEN));

    let absent = lane(vec![accepted(json!({}))]);
    let before = factory.seen().len();
    let out = config_check(&absent, &[]);
    let payload = payload_of(&out);
    assert_eq!(out.status.code(), Some(0), "{payload}");
    assert_eq!(payload["ledger"], Value::Null, "{payload}");
    assert_eq!(
        factory.seen().len(),
        before,
        "no ledger is asked when none is configured"
    );
}

#[test]
fn an_endpoint_that_carries_a_user_or_a_password_is_refused_and_never_echoed() {
    for endpoint in [
        "https://user:secret@ledger.example",
        "https://user@ledger.example",
        "https://:secret@ledger.example",
    ] {
        let lane = lane(vec![accepted(json!({}))]);
        lane.scenario.append_config(&ledger_toml(&LedgerSection {
            endpoint,
            spool: spool_of(&lane),
            policy: None,
        }));
        let out = config_check(&lane, &[]);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{endpoint}: {stdout} {stderr}");
        assert!(
            stderr.contains("user name or a password"),
            "{endpoint}: the refusal names its reason: {stderr}"
        );
        for said in [&stdout, &stderr] {
            assert!(!said.contains("secret"), "{endpoint}: {said}");
            assert!(!said.contains("user:"), "{endpoint}: {said}");
            assert!(!said.contains("user@"), "{endpoint}: {said}");
        }
        let refused = run(&lane);
        assert_eq!(refused.status.code(), Some(2), "{endpoint}");
        for said in [
            String::from_utf8_lossy(&refused.stdout),
            String::from_utf8_lossy(&refused.stderr),
        ] {
            assert!(!said.contains("secret"), "{endpoint}, run: {said}");
            assert!(!said.contains("user:"), "{endpoint}, run: {said}");
            assert!(!said.contains("user@"), "{endpoint}, run: {said}");
        }
        assert_eq!(
            lane.gateway.served(),
            0,
            "a refused configuration asks no model"
        );
    }
}

#[test]
fn a_ledger_with_no_spool_location_is_refused_before_any_run() {
    let ledger = Ledger::answering(Answers::Factory);
    let lane = lane_without_spool(&ledger);
    let out = config_check(&lane, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("names no spool"), "{stderr}");
    assert!(
        stderr.contains("`spool`"),
        "the remedy names the key: {stderr}"
    );
    assert!(
        stderr.contains("FACTORY_LEDGER_SPOOL"),
        "the remedy names the variable: {stderr}"
    );
    assert!(
        ledger.seen().is_empty(),
        "the refusal comes before the identity check"
    );
    let refused = run(&lane);
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        lane.gateway.served(),
        0,
        "a refused configuration asks no model"
    );

    let by_env = config_check(
        &lane,
        &[(
            "FACTORY_LEDGER_SPOOL",
            lane.scenario
                .dir()
                .join("host-spool")
                .join("env.ndjson")
                .display()
                .to_string(),
        )],
    );
    assert_eq!(
        by_env.status.code(),
        Some(0),
        "the variable alone is a location: {}",
        String::from_utf8_lossy(&by_env.stderr)
    );
}

#[test]
fn an_identity_check_the_ledger_cannot_answer_spools_the_batch_and_posts_nothing() {
    let lane = lane(a_repair_that_reports_its_usage());
    let ledger = Ledger::answering(Answers::IdentityUnavailable);
    lane.scenario.append_config(&ledger_toml(&LedgerSection {
        endpoint: &ledger.url,
        spool: spool_of(&lane),
        policy: None,
    }));
    let out = run(&lane);
    let payload = payload_of(&out);
    assert_eq!(out.status.code(), Some(0), "{payload}");
    assert_eq!(payload["outcome"], json!("completed"), "{payload}");
    assert_eq!(payload["export"]["status"], json!("spooled"), "{payload}");
    assert!(
        ledger.posted().is_empty(),
        "an unverified token posts no batch: {payload}"
    );
    let held = std::fs::read(spool_of(&lane)).unwrap_or_default();
    assert_eq!(
        held.split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .count(),
        1,
        "one spooled batch: {payload}"
    );
    let cause = payload["export"]["landed"]["cause"].as_str().unwrap_or("");
    assert!(
        cause.contains("identity check") && cause.contains("/v1/whoami"),
        "the cause names the identity check that was not answered: {payload}"
    );
}

#[test]
fn an_endpoint_from_the_variable_that_carries_a_user_or_a_password_is_refused_and_never_echoed() {
    let ledger = Ledger::answering(Answers::Factory);
    let endpoint = ledger.url.replace("http://", "https://user:secret@");
    let lane = lane(a_repair_that_reports_its_usage());
    lane.scenario.append_config(&format!(
        "[ledger]\n\
         token = {{ env = \"{TOKEN_VARIABLE}\" }}\n\
         actor = \"{ACTOR}\"\n\
         spool = {}\n\
         \n\
         [ledger.outcomes]\n\
         finished = {{ outcome = \"done\" }}\n",
        support::toml_string(&spool_of(&lane)),
    ));
    let unechoed = |label: &str, out: &Output| {
        for said in [
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        ] {
            assert!(!said.contains("secret"), "{label}: {said}");
            assert!(!said.contains("user:"), "{label}: {said}");
            assert!(!said.contains("user@"), "{label}: {said}");
        }
    };

    let checked = config_check(&lane, &[("FACTORY_LEDGER_URL", endpoint.clone())]);
    let stderr = String::from_utf8_lossy(&checked.stderr).to_string();
    assert_eq!(checked.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("the URL in FACTORY_LEDGER_URL"),
        "config check names the endpoint by its variable: {stderr}"
    );
    assert!(
        stderr
            .replace(['\n', '│'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("the ledger URL names a user name or a password"),
        "the refusal is the client's: {stderr}"
    );
    unechoed("config check", &checked);

    let mut command = lane.scenario.run_command(INVOCATION_REF);
    command
        .args(["--capability", "fixture_repair", "--json"])
        .env(MODEL_CREDENTIAL, MODEL_KEY)
        .env(TOKEN_VARIABLE, LEDGER_TOKEN);
    for variable in LEDGER_VARIABLES {
        command.env_remove(variable);
    }
    let ran = command
        .env("FACTORY_LEDGER_URL", &endpoint)
        .output()
        .unwrap();
    unechoed("run", &ran);
    let payload = payload_of(&ran);
    assert_eq!(
        ran.status.code(),
        Some(0),
        "the domain run is unchanged: {payload}"
    );
    assert_eq!(payload["outcome"], json!("completed"), "{payload}");
    assert_eq!(payload["export"]["status"], json!("refused"), "{payload}");
    assert_eq!(payload["export"]["refusal"], json!("unusable"), "{payload}");
    assert!(
        ledger.seen().is_empty(),
        "no request reaches the ledger: {payload}"
    );
}

const WRITTEN_TOKEN: &str = "fl-written-secret-token-must-not-print-4b7c";
const WRITTEN_KEY: &str = "sk-written-model-key-must-not-print-5e2f";

fn refused_without_echo(label: &str, table: &str, never: &[&str]) {
    let scenario = Scenario::new();
    scenario.append_config(table);
    let checked = scenario
        .command()
        .args([
            "config",
            "check",
            "--json",
            "--config",
            scenario.config_path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let ran = scenario
        .run_command(INVOCATION_REF)
        .arg("--json")
        .output()
        .unwrap();
    for (command, out) in [("config check", &checked), ("run", &ran)] {
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{label}, {command}: {stdout} {stderr}"
        );
        assert!(
            stderr.contains("invalid configuration"),
            "{label}, {command}: the refusal is the configuration's: {stderr}"
        );
        assert!(
            !stderr.contains(EXCERPT),
            "{label}, {command}: no configuration error shows an excerpt: {stderr}"
        );
        for value in never {
            assert!(
                !stdout.contains(value) && !stderr.contains(value),
                "{label}, {command} printed {value:?}: {stdout} {stderr}"
            );
        }
    }
}

const SPOOLED: &str = "spool = \"/var/tmp/fiddle-ledger-lane.ndjson\"\n";

#[test]
fn a_userinfo_endpoint_beside_an_unknown_key_is_never_echoed() {
    for (label, table) in [
        (
            "unknown key below",
            format!("[ledger]\nendpoint = \"https://user:secret@ledger.example\"\ncolour = \"x\"\ntoken = {{ env = \"T\" }}\nactor = \"a\"\n{SPOOLED}"),
        ),
        (
            "unknown key above",
            format!("[ledger]\ncolour = \"x\"\nendpoint = \"https://user:secret@ledger.example\"\ntoken = {{ env = \"T\" }}\nactor = \"a\"\n{SPOOLED}"),
        ),
    ] {
        refused_without_echo(label, &table, &["secret", "user:", "user@"]);
    }
}

#[test]
fn a_userinfo_endpoint_beside_a_bad_type_is_never_echoed() {
    for (label, table) in [
        (
            "bad type below",
            format!("[ledger]\nendpoint = \"https://user:secret@ledger.example\"\ntimeout = 5\ntoken = {{ env = \"T\" }}\nactor = \"a\"\n{SPOOLED}"),
        ),
        (
            "bad type above",
            format!("[ledger]\ntimeout = 5\nendpoint = \"https://user:secret@ledger.example\"\ntoken = {{ env = \"T\" }}\nactor = \"a\"\n{SPOOLED}"),
        ),
    ] {
        refused_without_echo(label, &table, &["secret", "user:", "user@"]);
    }
}

#[test]
fn a_written_ledger_token_after_an_unknown_key_is_never_echoed() {
    for (label, table) in [
        (
            "token after the unknown key",
            format!("[ledger]\nendpoint = \"https://ledger.example\"\ncolour = \"x\"\ntoken = \"{WRITTEN_TOKEN}\"\nactor = \"a\"\n{SPOOLED}"),
        ),
        (
            "token before the unknown key",
            format!("[ledger]\nendpoint = \"https://ledger.example\"\ntoken = \"{WRITTEN_TOKEN}\"\ncolour = \"x\"\nactor = \"a\"\n{SPOOLED}"),
        ),
    ] {
        refused_without_echo(label, &table, &[WRITTEN_TOKEN]);
    }
}

#[test]
fn a_written_agent_api_key_beside_an_unknown_key_is_never_echoed() {
    for (label, table) in [
        (
            "unknown key above the key",
            format!("[agent]\nmodel = \"m\"\nbase_url = \"https://x\"\ncolour = 1\napi_key = \"{WRITTEN_KEY}\"\nmax_turns = 3\n"),
        ),
        (
            "unknown key below the key",
            format!("[agent]\nmodel = \"m\"\nbase_url = \"https://x\"\napi_key = '{WRITTEN_KEY}'\ncolour = 1\nmax_turns = 3\n"),
        ),
    ] {
        refused_without_echo(label, &table, &[WRITTEN_KEY]);
    }
}

fn leaked(label: &str, table: &str, never: &[&str]) -> Option<String> {
    let outcome = std::panic::catch_unwind(|| refused_without_echo(label, table, never));
    outcome.err().map(|cause| {
        cause
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_else(|| label.to_string())
    })
}

fn none_leaked(cases: Vec<(&str, String, Vec<&str>)>) {
    let leaks: Vec<String> = cases
        .iter()
        .filter_map(|(label, table, never)| leaked(label, table, never))
        .collect();
    assert!(
        leaks.is_empty(),
        "{} of {} cases failed:\n{}",
        leaks.len(),
        cases.len(),
        leaks.join("\n----\n")
    );
}

#[test]
fn a_userinfo_endpoint_without_a_scheme_separator_is_never_echoed() {
    none_leaked(
        [
            ("no scheme", "user:secret@ledger.example"),
            ("no slashes", "https:user:secret@ledger.example"),
        ]
        .into_iter()
        .map(|(label, endpoint)| {
            (
                label,
                format!("[ledger]\nendpoint = \"{endpoint}\"\ntoken = {{ env = \"T\" }}\nactor = \"a\"\n{SPOOLED}"),
                vec!["secret", "user:", "user@"],
            )
        })
        .collect(),
    );
}

#[test]
fn a_credential_of_any_shape_under_a_credential_key_is_never_echoed() {
    none_leaked(vec![
        (
            "inline table",
            format!("[ledger]\nendpoint = \"https://ledger.example\"\ntoken = {{ value = \"secret\" }}\nactor = \"a\"\n{SPOOLED}"),
            vec!["secret"],
        ),
        (
            "array",
            format!("[ledger]\nendpoint = \"https://ledger.example\"\ntoken = [\"secret\"]\nactor = \"a\"\n{SPOOLED}"),
            vec!["secret"],
        ),
        (
            "sub-table",
            format!("[ledger]\nendpoint = \"https://ledger.example\"\nactor = \"a\"\n{SPOOLED}\n[ledger.token]\nvalue = \"secret\"\n"),
            vec!["secret"],
        ),
        (
            "integer beside an unknown key",
            format!("[ledger]\nendpoint = \"https://ledger.example\"\ncolour = \"x\"\ntoken = 123456789\nactor = \"a\"\n{SPOOLED}"),
            vec!["123456789"],
        ),
    ]);
}

#[test]
fn a_syntax_error_beside_a_written_token_is_never_echoed() {
    none_leaked(vec![
        (
            "broken line after the token",
            format!("[ledger]\nendpoint = \"https://ledger.example\"\ntoken = \"secret-written-token\"\ncolour = = 1\nactor = \"a\"\n{SPOOLED}"),
            vec!["secret"],
        ),
        (
            "broken line before the token",
            format!("[ledger]\nendpoint = \"https://ledger.example\"\ncolour = = 1\ntoken = \"secret-written-token\"\nactor = \"a\"\n{SPOOLED}"),
            vec!["secret"],
        ),
        (
            "an unterminated multi-line string above the token",
            format!("[ledger]\nendpoint = \"https://ledger.example\"\nactor = \"a\"\n{SPOOLED}colour = \"\"\"unterminated\ntoken = \"secret-written-token\"\n"),
            vec!["secret"],
        ),
    ]);
}

fn spool_refusal(label: &str, workspace_root: &str, spool: Option<&str>, env: Option<&str>) {
    spool_refused_under(label, true, workspace_root, spool, env, None);
    spool_refused_under(
        &format!("{label}, relative"),
        false,
        workspace_root,
        spool,
        env,
        None,
    );
}

fn spool_refused_under(
    label: &str,
    absolute: bool,
    workspace_root: &str,
    spool: Option<&str>,
    env: Option<&str>,
    link: Option<&str>,
) {
    let scenario = Scenario::new();
    if let Some(link) = link {
        let root = scenario.dir().join(workspace_root);
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&root, scenario.dir().join(link)).unwrap();
    }
    let placed = |path: &str| match absolute {
        true => format!("{}/{path}", scenario.dir().display()),
        false => path.to_string(),
    };
    let spool_line = spool
        .map(|spool| format!("spool = \"{}\"\n", placed(spool)))
        .unwrap_or_default();
    let root = placed(workspace_root);
    scenario.append_config(&format!(
        "[workspace]\nroot = \"{root}\"\n\n[ledger]\nendpoint = \"http://127.0.0.1:9\"\ntoken = {{ env = \"T\" }}\nactor = \"a\"\n{spool_line}"
    ));
    let environment: Vec<(&str, String)> = env
        .map(|path| vec![("FACTORY_LEDGER_SPOOL", placed(path))])
        .unwrap_or_default();
    let mut check = scenario.command();
    check.args([
        "config",
        "check",
        "--json",
        "--config",
        scenario.config_path().to_str().unwrap(),
    ]);
    let mut run = scenario.run_command(INVOCATION_REF);
    run.arg("--json");
    for command in [&mut check, &mut run] {
        if link.is_some() {
            command.current_dir(scenario.dir());
        }
        for variable in LEDGER_VARIABLES {
            command.env_remove(variable);
        }
        command.env("T", "a-ledger-token");
        for (name, value) in &environment {
            command.env(name, value);
        }
    }
    for (command, out) in [
        ("config check", check.output().unwrap()),
        ("run", run.output().unwrap()),
    ] {
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{label}, {command}: {stdout} {stderr}"
        );
        assert!(
            stderr.contains("inside the agent workspace"),
            "{label}, {command}: the spool refusal: {stderr}"
        );
        assert!(
            !stdout.contains('@') && !stderr.contains('@'),
            "{label}, {command} printed a path with an @: {stdout} {stderr}"
        );
    }
}

#[test]
fn a_spool_inside_a_workspace_root_that_holds_an_at_is_refused() {
    spool_refusal("root with an @", "w@x", Some("w@x/spool.ndjson"), None);
    spool_refusal("control", "wx", Some("wx/spool.ndjson"), None);
    spool_refused_under(
        "a spool with no @ that links into a root with an @",
        false,
        "w@x",
        Some("link/spool.ndjson"),
        None,
        Some("link"),
    );
    spool_refused_under(
        "control link",
        false,
        "wx",
        Some("link/spool.ndjson"),
        None,
        Some("link"),
    );
}

#[test]
fn a_spool_whose_path_climbs_out_of_an_at_segment_into_the_workspace_is_refused() {
    spool_refusal("segment with an @", "ws", Some("x@y/../ws/s.ndjson"), None);
    spool_refusal("control", "ws", Some("xy/../ws/s.ndjson"), None);
}

#[test]
fn a_spool_from_the_variable_inside_a_workspace_root_that_holds_an_at_is_refused() {
    spool_refusal("root with an @", "w@z", None, Some("w@z/env.ndjson"));
    spool_refusal("control", "wz", None, Some("wz/env.ndjson"));
}

const EXCERPT: &str = "╭─[";

fn excerpt_of(table: &str) -> Vec<String> {
    let scenario = Scenario::new();
    scenario.append_config(table);
    let checked = scenario
        .command()
        .args([
            "config",
            "check",
            "--config",
            scenario.config_path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let ran = scenario.run_command(INVOCATION_REF).output().unwrap();
    [checked, ran]
        .iter()
        .map(|out| String::from_utf8_lossy(&out.stderr).to_string())
        .collect()
}

#[test]
fn a_commented_credential_in_a_file_that_holds_credentials_is_never_shown() {
    let commented = "[agent]\nmodel = \"m\"\nbase_url = \"https://x\"\napi_key = { env = \"K\" }\n# api_key = \"sk-ant-OLDSECRET\"\ncolour = 1\n";
    let trailing = format!("[ledger]\nendpoint = \"https://h\"\ntoken = {{ env = \"T\" }} # old: sk-SECRET8\ncolour = 1\nactor = \"a\"\n{SPOOLED}");
    none_leaked(vec![
        ("commented key", commented.to_string(), vec!["OLDSECRET"]),
        ("trailing comment", trailing.clone(), vec!["SECRET8"]),
    ]);
    let located = regex::Regex::new(r"fiddle\.toml:\d+:\d+: ").unwrap();
    for (label, table) in [
        ("commented key", commented.to_string()),
        ("trailing comment", trailing),
    ] {
        for stderr in excerpt_of(&table) {
            assert!(
                !stderr.contains(EXCERPT),
                "{label}: a file that holds credentials shows no excerpt: {stderr}"
            );
            assert!(
                located.is_match(&stderr),
                "{label}: the refusal still names the line and the column: {stderr}"
            );
        }
    }
}

#[test]
fn a_file_with_no_credential_shows_no_excerpt_either() {
    let located = regex::Regex::new(r"fiddle\.toml:13:1: unknown field in `ledger`: the table holds a key the schema does not name").unwrap();
    for stderr in excerpt_of("[ledger]\nendpoint = \"https://h\"\nactor = \"a\"\ncolour = 1\n") {
        assert!(!stderr.contains(EXCERPT), "{stderr}");
        assert!(!stderr.contains("colour = 1"), "{stderr}");
        assert!(
            located.is_match(&stderr),
            "the refusal names the line, the column and the table: {stderr}"
        );
    }
}

#[test]
fn a_variable_name_that_is_not_a_name_is_refused_and_never_echoed() {
    none_leaked(vec![(
        "userinfo as a variable name",
        format!("[ledger]\nendpoint = \"https://ledger.example\"\ntoken = {{ env = \"u:secret@h\" }}\nactor = \"a\"\n{SPOOLED}"),
        vec!["secret"],
    )]);
}

#[test]
fn a_key_that_names_a_user_or_a_password_is_never_printed() {
    let long = "k".repeat(65);
    none_leaked(vec![
        (
            "an unknown key that holds userinfo",
            "[ledger]\nactor = \"a\"\n\"https://u:SECRET02@h\" = 1\n".to_string(),
            vec!["SECRET02", "u:"],
        ),
        (
            "a duplicate key that holds userinfo",
            "[ledger]\nactor = \"a\"\n\"u:SECRET03@h\" = 1\n\"u:SECRET03@h\" = 2\n".to_string(),
            vec!["SECRET03", "u:"],
        ),
        (
            "an unknown key longer than 64 characters",
            format!("[ledger]\nactor = \"a\"\n{long} = 1\n"),
            vec![long.as_str()],
        ),
    ]);
    for table in [
        "[ledger]\nactor = \"a\"\n\"https://u:SECRET02@h\" = 1\n".to_string(),
        format!("[ledger]\nactor = \"a\"\n{long} = 1\n"),
    ] {
        for stderr in excerpt_of(&table) {
            assert!(
                stderr.contains(
                    "unknown field in `ledger`: the table holds a key the schema does not name"
                ),
                "the refusal names the table and not the key: {stderr}"
            );
        }
    }
    for stderr in
        excerpt_of("[ledger]\nactor = \"a\"\n\"u:SECRET03@h\" = 1\n\"u:SECRET03@h\" = 2\n")
    {
        assert!(
            stderr.contains("fiddle.toml:13:1: the TOML defines a key twice"),
            "the duplicate is located and named by its kind: {stderr}"
        );
    }
}

#[test]
fn every_url_field_that_names_a_user_or_a_password_is_refused_at_load() {
    let cases = [
        (
            "agent.base_url",
            "[agent]\nmodel = \"m\"\nbase_url = \"https://u:SECRET30@gw.example\"\napi_key = { env = \"K\" }\n",
        ),
        (
            "jira.site",
            "[jira]\nsite = \"https://u:SECRET31@x.atlassian.net\"\nproject = \"ISP\"\nuser = { env = \"U\" }\ntoken = { env = \"T\" }\n",
        ),
        (
            "jira.base_url",
            "[jira]\nsite = \"https://x.atlassian.net\"\nbase_url = \"https://u:SECRET32@127.0.0.1:9\"\nproject = \"ISP\"\nuser = { env = \"U\" }\ntoken = { env = \"T\" }\n",
        ),
        (
            "ledger.endpoint",
            "[ledger]\nendpoint = \"u:SECRET33@ledger.example\"\ntoken = { env = \"T\" }\nactor = \"a\"\nspool = \"/var/tmp/fiddle-ledger-lane.ndjson\"\n",
        ),
    ];
    none_leaked(
        cases
            .iter()
            .map(|(field, table)| (*field, table.to_string(), vec!["SECRET3", "u:"]))
            .collect(),
    );
    for (field, table) in cases {
        for stderr in excerpt_of(table) {
            assert!(
                stderr.contains(&format!("`{field}` names a user name or a password")),
                "{field}: the refusal names the field: {stderr}"
            );
        }
    }
}

#[test]
fn a_commented_secret_in_a_file_with_no_credential_key_is_never_shown() {
    let table = "[ledger]\nendpoint = \"https://ledger.example\"\nactor = \"a\"\n# token = \"SECRET01\"\ncolour = 1\n";
    none_leaked(vec![(
        "commented token",
        table.to_string(),
        vec!["SECRET01"],
    )]);
}

#[test]
fn a_misspelled_credential_key_is_never_shown() {
    let agent = |line: &str| format!("[agent]\nmodel = \"m\"\nbase_url = \"https://x\"\n{line}\n");
    none_leaked(vec![
        (
            "hyphen",
            agent("api-key = \"sk-ant-SECRET23\""),
            vec!["SECRET23", "sk-ant"],
        ),
        (
            "transposed",
            agent("api_kye = \"SECRET04\""),
            vec!["SECRET04"],
        ),
        (
            "capital",
            "[ledger]\nactor = \"a\"\nToken = \"SECRET16\"\n".to_string(),
            vec!["SECRET16"],
        ),
    ]);
}

#[test]
fn a_refusal_with_no_span_names_the_path_only() {
    let scenario = Scenario::new();
    scenario.append_config(
        "[ledger]\nendpoint = \"http://127.0.0.1:9\"\ntoken = { env = \"T\" }\nactor = \"a\"\n",
    );
    let path = scenario.config_path().display().to_string();
    let mut check = scenario.command();
    check.args(["config", "check", "--config", &path]);
    let mut run = scenario.run_command(INVOCATION_REF);
    for command in [&mut check, &mut run] {
        for variable in LEDGER_VARIABLES {
            command.env_remove(variable);
        }
    }
    let located = regex::Regex::new(&format!("{}:\\d", regex::escape(&path))).unwrap();
    for (label, out) in [
        ("config check", check.output().unwrap()),
        ("run", run.output().unwrap()),
    ] {
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{label}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "invalid configuration in {path}: the [ledger] table names no spool"
            )),
            "{label}: the refusal names the path: {stderr}"
        );
        assert!(
            !located.is_match(&stderr),
            "{label}: a refusal with no span names no line: {stderr}"
        );
        assert!(!stderr.contains(EXCERPT), "{label}: {stderr}");
    }
}

#[test]
fn a_value_the_schema_refuses_is_never_echoed() {
    let agent = |line: &str| {
        format!("[agent]\nmodel = \"m\"\nbase_url = \"https://x\"\napi_key = {{ env = \"K\" }}\n{line}\n")
    };
    none_leaked(vec![
        (
            "wrong type",
            agent("max_turns = \"SECRET19\""),
            vec!["SECRET19"],
        ),
        (
            "refused duration",
            agent("deadline = \"SECRET20\""),
            vec!["SECRET20"],
        ),
        (
            "unknown rule",
            "[ledger]\nactor = \"a\"\npolicy = \"SECRET21\"\n".to_string(),
            vec!["SECRET21"],
        ),
        (
            "unknown trigger",
            "[ledger]\nactor = \"a\"\ntrigger = \"SECRET08\"\n".to_string(),
            vec!["SECRET08"],
        ),
        (
            "refused name",
            "[ledger]\nactor = \"sk_SECRET11\"\n".to_string(),
            vec!["SECRET11"],
        ),
    ]);
}

#[test]
fn a_key_the_schema_does_not_define_is_never_echoed() {
    none_leaked(vec![
        (
            "a variant written as a table key",
            "[ledger]\nactor = \"a\"\ntrigger = { SECRETB = 1 }\n".to_string(),
            vec!["SECRETB"],
        ),
        (
            "a policy key that names no effect",
            "[github]\nrepo = \"a/b\"\nbase = \"main\"\ntoken = { env = \"T\" }\npolicy = { \"sk-ant-SECRETD\" = \"allow\" }\n".to_string(),
            vec!["SECRETD", "sk-ant"],
        ),
    ]);
    for stderr in excerpt_of("[ledger]\nactor = \"a\"\ntrigger = { SECRETB = 1 }\n") {
        assert!(
            stderr.contains("unknown variant at `ledger.trigger.<key>`"),
            "the schema names `ledger.trigger` and not the key under it: {stderr}"
        );
    }
}

#[test]
fn an_unknown_key_in_a_known_table_is_refused_without_its_name() {
    let table = "[ledger]\nactor = \"a\"\ncolour_SECRETK = 1\n";
    none_leaked(vec![(
        "unknown key",
        table.to_string(),
        vec!["SECRETK", "colour"],
    )]);
    for stderr in excerpt_of(table) {
        assert!(
            stderr.contains("unknown field in `ledger`: the table holds a key the schema does not name, expected one of `endpoint`"),
            "the refusal names the table and what it takes: {stderr}"
        );
    }
}

#[test]
fn a_field_the_schema_defines_is_still_named() {
    for (table, named) in [
        (
            "[agent]\nmodel = \"m\"\nbase_url = \"https://x\"\napi_key = { env = \"K\" }\nmax_tokens_total = \"many\"\n",
            "wrong type at `agent.max_tokens_total`, expected u64",
        ),
        (
            "[ledger]\nactor = \"a\"\n[ledger.outcomes]\nnothing_selected = 1\n",
            "wrong type at `ledger.outcomes.nothing_selected`",
        ),
        (
            "[github]\nrepo = \"a/b\"\nbase = \"main\"\ntoken = { env = \"T\" }\n[github.policy]\n\"ledger.records_appended\" = \"maybe\"\n",
            "unknown variant at `github.policy.ledger.records_appended`",
        ),
    ] {
        for stderr in excerpt_of(table) {
            assert!(stderr.contains(named), "{named}: {stderr}");
        }
    }
}
