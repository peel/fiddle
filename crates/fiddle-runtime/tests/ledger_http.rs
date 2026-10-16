use fiddle_runtime::ledger::{LedgerClient, LedgerClientError, WriteBatch};
use fiddle_runtime::REDACTED;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN: &str = "sentinel-factory-token-5b0c2f3e9a7d41c8b6e2";
const FACTORY: &str = "reference";
const PATIENT: Duration = Duration::from_secs(10);
const UNSEEN_ID: &str = "00000000-0000-4000-8000-000000000001";

#[derive(Clone, Debug)]
struct Captured {
    method: String,
    path: String,
    authorization: Option<String>,
    content_type: Option<String>,
    body: Vec<u8>,
}

struct State {
    whoami: (u16, String),
    forced: Option<(u16, String)>,
    silent: bool,
    stored: BTreeMap<String, Value>,
    captured: Vec<Captured>,
    replies: Vec<String>,
}

struct Ledger {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

impl Ledger {
    fn start(kind: &str, subject: &str) -> Ledger {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port binds");
        let addr = listener.local_addr().expect("the port has an address");
        let state = Arc::new(Mutex::new(State {
            whoami: (200, json!({"kind": kind, "subject": subject}).to_string()),
            forced: None,
            silent: false,
            stored: BTreeMap::new(),
            captured: Vec::new(),
            replies: Vec::new(),
        }));
        let serving = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                serve(stream, &serving);
            }
        });
        Ledger { addr, state }
    }

    fn factory() -> Ledger {
        Ledger::start("factory", FACTORY)
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn client(&self) -> LedgerClient {
        LedgerClient::new(&self.base_url(), TOKEN, PATIENT).expect("the client builds")
    }

    fn force(&self, status: u16, body: &str) {
        self.state.lock().unwrap().forced = Some((status, body.to_string()));
    }

    fn whoami_answers(&self, status: u16, body: &str) {
        self.state.lock().unwrap().whoami = (status, body.to_string());
    }

    fn go_silent(&self) {
        self.state.lock().unwrap().silent = true;
    }

    fn captured(&self) -> Vec<Captured> {
        self.state.lock().unwrap().captured.clone()
    }

    fn posts(&self) -> Vec<Captured> {
        self.captured()
            .into_iter()
            .filter(|seen| seen.method == "POST")
            .collect()
    }

    fn holds(&self, id: &str) -> bool {
        self.state.lock().unwrap().stored.contains_key(id)
    }

    fn replies(&self) -> Vec<String> {
        self.state.lock().unwrap().replies.clone()
    }
}

fn serve(mut stream: TcpStream, state: &Arc<Mutex<State>>) {
    let Some(request) = read_request(&mut stream) else {
        return;
    };
    let silent = {
        let mut held = state.lock().unwrap();
        held.captured.push(request.clone());
        held.silent
    };
    if silent {
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    let (status, body) = answer(&request, &mut state.lock().unwrap());
    state.lock().unwrap().replies.push(body.clone());
    let reply = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes());
}

fn read_request(stream: &mut TcpStream) -> Option<Captured> {
    let mut held = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = held.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        held.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&held[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.split(' ');
    let method = start.next()?.to_string();
    let path = start.next()?.to_string();
    let headers: BTreeMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body = held[head_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(Captured {
        method,
        path,
        authorization: headers.get("authorization").cloned(),
        content_type: headers.get("content-type").cloned(),
        body,
    })
}

fn answer(request: &Captured, state: &mut State) -> (u16, String) {
    let presented = request.authorization.clone().unwrap_or_default();
    if presented != format!("Bearer {TOKEN}") {
        return (401, json!({"error": "unknown token"}).to_string());
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/v1/whoami") => state.whoami.clone(),
        ("POST", "/v1/records") => {
            if let Some(forced) = state.forced.clone() {
                return forced;
            }
            append(&request.body, &presented, state)
        }
        _ => (404, json!({"error": "no such route"}).to_string()),
    }
}

fn append(body: &[u8], presented: &str, state: &mut State) -> (u16, String) {
    let Ok(batch) = serde_json::from_slice::<Value>(body) else {
        return (400, json!({"error": "body is not json"}).to_string());
    };
    let Some(records) = batch["records"].as_array() else {
        return (400, json!({"error": "no records array"}).to_string());
    };
    let mut accepted = Vec::new();
    let mut duplicates = 0;
    for (index, record) in records.iter().enumerate() {
        let id = record["id"].as_str().unwrap_or_default().to_string();
        if record.get("factory").is_some() {
            return (
                400,
                json!({"error": "a factory token forbids a factory field", "record_index": index, "record_id": id})
                    .to_string(),
            );
        }
        match state.stored.get(&id) {
            Some(held) if held == record => duplicates += 1,
            Some(_) => {
                return (
                    409,
                    json!({
                        "error": format!("record {id} reuses an id with different content; request carried {presented}"),
                        "record_index": index,
                        "record_id": id,
                    })
                    .to_string(),
                )
            }
            None => accepted.push((id, record.clone())),
        }
    }
    let count = accepted.len();
    state.stored.extend(accepted);
    (
        200,
        json!({"accepted": count, "duplicates": duplicates}).to_string(),
    )
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/ledger/fixtures")
}

fn fixture(relative: &str) -> Value {
    let text = std::fs::read_to_string(fixtures().join(relative)).expect("the fixture reads");
    serde_json::from_str(&text).expect("the fixture is json")
}

fn batch_of(document: Value) -> WriteBatch {
    serde_json::from_value(document).expect("the document is a factory write batch")
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime builds")
        .block_on(future)
}

fn conflicting(document: &Value) -> Value {
    let records = document["records"].as_array().expect("records");
    let started = records
        .iter()
        .find(|record| record["type"] == "run.started")
        .expect("the batch starts a run")
        .clone();
    let mut changed = started;
    changed["harness"] = json!("n8n");
    let mut unseen = records
        .iter()
        .find(|record| record["type"] == "state.changed")
        .expect("the batch changes state")
        .clone();
    unseen["id"] = json!(UNSEEN_ID);
    json!({"records": [unseen, changed]})
}

fn exercise(input: Value) -> Value {
    let ledger = match input["identity"].as_str() {
        Some("factory") => Ledger::factory(),
        Some("person") => Ledger::start("person", "someone@example.com"),
        other => panic!("no identity {other:?}"),
    };
    let document = fixture(input["batch"].as_str().expect("a batch fixture"));
    let records = document["records"].as_array().expect("records").len() as u64;
    let batch = batch_of(document.clone());
    let mut diagnostics = Vec::new();
    let mut measured = serde_json::Map::new();

    let first_client = ledger.client();
    let first = block_on(first_client.append(&batch));
    diagnostics.push(format!("{first_client:?} {first:?}"));
    measured.insert(
        "accepted_first".into(),
        json!(matches!(&first, Ok(done) if done.accepted == records && done.duplicates == 0)),
    );

    if input["replay"] == json!(true) {
        let fresh = ledger.client();
        let second = block_on(fresh.append(&batch));
        diagnostics.push(format!("{fresh:?} {second:?}"));
        let posts = ledger.posts();
        let identical_bodies = posts.len() == 2 && posts[0].body == posts[1].body;
        measured.insert(
            "duplicates_second".into(),
            json!(
                identical_bodies
                    && matches!(&second, Ok(done) if done.accepted == 0 && done.duplicates == records)
            ),
        );
    }

    if input["same_id_changed_content"] == json!(true) {
        let fresh = ledger.client();
        let changed = batch_of(conflicting(&document));
        let third = block_on(fresh.append(&changed));
        if let Err(error) = &third {
            diagnostics.push(format!("{error} {error:?}"));
            measured.insert("changed_content_status".into(), json!(error.status()));
            measured.insert("changed_content_retryable".into(), json!(error.retryable()));
            if let LedgerClientError::Conflict(rejection) = error {
                measured.insert("conflict_index".into(), json!(rejection.record_index));
                measured.insert("conflict_id".into(), json!(rejection.record_id));
            }
        }
        diagnostics.push(format!("{fresh:?} {third:?}"));
        measured.insert(
            "partial_insert_on_conflict".into(),
            json!(ledger.holds(UNSEEN_ID)),
        );
    }

    let captured = ledger.captured();
    measured.insert(
        "requests".into(),
        json!(captured
            .iter()
            .map(|seen| format!("{} {}", seen.method, seen.path))
            .collect::<Vec<_>>()),
    );
    measured.insert(
        "bearer_on_every_request".into(),
        json!(captured
            .iter()
            .all(|seen| seen.authorization.as_deref() == Some(&format!("Bearer {TOKEN}")))),
    );
    measured.insert(
        "body_factory_field".into(),
        json!(ledger.posts().iter().any(|post| {
            serde_json::from_slice::<Value>(&post.body)
                .ok()
                .and_then(|body| body["records"].as_array().cloned())
                .unwrap_or_default()
                .iter()
                .any(|record| record.get("factory").is_some() || record.get("via").is_some())
        })),
    );
    measured.insert(
        "secret_offered".into(),
        json!(ledger.replies().iter().any(|reply| reply.contains(TOKEN))),
    );
    measured.insert(
        "secret_leaked".into(),
        json!(diagnostics.iter().any(|said| said.contains(TOKEN))),
    );
    measured.insert("diagnostics".into(), json!(diagnostics));
    Value::Object(measured)
}

#[test]
fn write_atomic_batches_through_the_direct_http_adapter() {
    let measured = exercise(
        json!({"identity":"factory","batch":"replay/batch.json","replay":true,"same_id_changed_content":true}),
    );
    assert_eq!(measured["accepted_first"], json!(true));
    assert_eq!(measured["duplicates_second"], json!(true));
    assert_eq!(measured["changed_content_status"], json!(409));
    assert_eq!(measured["partial_insert_on_conflict"], json!(false));
    assert_eq!(measured["secret_leaked"], json!(false));
}

#[test]
fn the_replay_run_reaches_the_ledger_over_the_two_direct_routes_with_its_bearer() {
    let measured = exercise(
        json!({"identity":"factory","batch":"replay/batch.json","replay":true,"same_id_changed_content":true}),
    );
    assert_eq!(
        measured["requests"],
        json!([
            "GET /v1/whoami",
            "POST /v1/records",
            "GET /v1/whoami",
            "POST /v1/records",
            "GET /v1/whoami",
            "POST /v1/records",
        ]),
        "each fresh client verifies its token before it writes one batch"
    );
    assert_eq!(measured["bearer_on_every_request"], json!(true));
    assert_eq!(measured["body_factory_field"], json!(false));
    assert_eq!(measured["conflict_index"], json!(1));
    assert_eq!(
        measured["conflict_id"],
        json!("b658b8b6-fae7-5a5c-a69c-d468f98a28e6")
    );
    assert_eq!(measured["changed_content_retryable"], json!(false));
    assert_eq!(
        measured["secret_offered"],
        json!(true),
        "the ledger echoed the token in its conflict reply, so the absence of a leak is redaction"
    );
    let diagnostics = measured["diagnostics"].to_string();
    assert!(
        diagnostics.contains("reuses an id with different content")
            && diagnostics.contains(&format!("request carried Bearer {REDACTED}")),
        "the conflict message reached the diagnostics with the token replaced: {diagnostics}"
    );
}

#[test]
fn a_conflict_inside_a_batch_inserts_none_of_its_records() {
    let measured = exercise(
        json!({"identity":"factory","batch":"replay/batch.json","replay":false,"same_id_changed_content":true}),
    );
    assert_eq!(measured["accepted_first"], json!(true));
    assert_eq!(measured["changed_content_status"], json!(409));
    assert_eq!(
        measured["partial_insert_on_conflict"],
        json!(false),
        "the unseen record shares a batch with the conflict, so it must not land"
    );
}

#[test]
fn the_posted_body_is_the_typed_batch_encoding_with_a_json_content_type() {
    let ledger = Ledger::factory();
    let batch = batch_of(fixture("replay/batch.json"));
    block_on(ledger.client().append(&batch)).expect("the ledger accepts the batch");
    let posts = ledger.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].body, batch.encode().expect("the batch encodes"));
    assert_eq!(posts[0].content_type.as_deref(), Some("application/json"));
}

#[test]
fn whoami_derives_the_factory_identity_from_the_subject() {
    let ledger = Ledger::factory();
    let identity = block_on(ledger.client().whoami()).expect("a factory token verifies");
    assert_eq!(identity.factory().as_str(), FACTORY);
    let captured = ledger.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].method, "GET");
    assert_eq!(captured[0].path, "/v1/whoami");
    assert_eq!(
        captured[0].authorization.as_deref(),
        Some(format!("Bearer {TOKEN}").as_str())
    );
}

#[test]
fn a_person_token_is_refused_before_any_record_is_posted() {
    let ledger = Ledger::start("person", "someone@example.com");
    let client = ledger.client();
    let refused = block_on(client.whoami()).expect_err("a person token is refused");
    assert!(
        matches!(&refused, LedgerClientError::PersonToken { subject } if subject == "someone@example.com"),
        "{refused:?}"
    );
    assert!(!refused.retryable());

    let batch = batch_of(fixture("replay/batch.json"));
    let append = block_on(client.append(&batch)).expect_err("a person token cannot write");
    assert!(
        matches!(append, LedgerClientError::PersonToken { .. }),
        "{append:?}"
    );
    assert!(
        ledger.posts().is_empty(),
        "no batch reached the ledger: {:?}",
        ledger.captured()
    );
    assert_eq!(ledger.captured().len(), 2, "each call asked whoami");
}

#[test]
fn a_whoami_kind_or_subject_outside_the_contract_is_refused() {
    let ledger = Ledger::factory();
    ledger.whoami_answers(200, r#"{"kind":"robot","subject":"reference"}"#);
    let unknown = block_on(ledger.client().whoami()).expect_err("an unknown kind is refused");
    assert!(
        matches!(&unknown, LedgerClientError::UnknownTokenKind { kind } if kind == "robot"),
        "{unknown:?}"
    );

    ledger.whoami_answers(200, r#"{"kind":"factory","subject":"Not A Name"}"#);
    let unnamed = block_on(ledger.client().whoami()).expect_err("a bad subject is refused");
    assert!(
        matches!(unnamed, LedgerClientError::FactorySubject(_)),
        "{unnamed:?}"
    );

    ledger.whoami_answers(200, r#"{"kind":"factory"}"#);
    let partial = block_on(ledger.client().whoami()).expect_err("a missing subject is refused");
    assert!(
        matches!(partial, LedgerClientError::Malformed { status: 200, .. }),
        "{partial:?}"
    );
    assert!(ledger.posts().is_empty());
}

#[test]
fn each_contract_refusal_keeps_its_status_and_is_not_retryable() {
    let batch = batch_of(fixture("replay/batch.json"));
    for status in [400u16, 401, 403, 409] {
        let ledger = Ledger::factory();
        ledger.force(
            status,
            &json!({"error": format!("refused {status} for {TOKEN}"), "record_index": 2, "record_id": "2bafba51-a310-5943-a247-65ff76d0bc42"})
                .to_string(),
        );
        let error = block_on(ledger.client().append(&batch)).expect_err("the ledger refused");
        let rejection = match (&error, status) {
            (LedgerClientError::Invalid(held), 400)
            | (LedgerClientError::Unauthorized(held), 401)
            | (LedgerClientError::Forbidden(held), 403)
            | (LedgerClientError::Conflict(held), 409) => held,
            _ => panic!("HTTP {status} became {error:?}"),
        };
        assert_eq!(error.status(), Some(status));
        assert!(!error.retryable(), "HTTP {status} is loud, never spooled");
        assert_eq!(rejection.record_index, Some(2));
        assert_eq!(
            rejection.record_id.as_deref(),
            Some("2bafba51-a310-5943-a247-65ff76d0bc42")
        );
        let said = format!("{error} {error:?}");
        assert!(
            said.contains(&format!("refused {status} for {REDACTED}")),
            "{said}"
        );
        assert!(!said.contains(TOKEN), "{said}");
        assert_eq!(ledger.posts().len(), 1, "the client sent the batch once");
    }
}

#[test]
fn a_server_failure_is_retryable_and_separate_from_contract_refusals() {
    let batch = batch_of(fixture("replay/batch.json"));
    for status in [408u16, 429, 500, 502, 503] {
        let ledger = Ledger::factory();
        ledger.force(status, &format!("upstream broke near {TOKEN}"));
        let error = block_on(ledger.client().append(&batch)).expect_err("the ledger failed");
        assert!(
            matches!(&error, LedgerClientError::Unavailable { status: held, .. } if *held == status),
            "{error:?}"
        );
        assert_eq!(error.status(), Some(status));
        assert!(error.retryable(), "HTTP {status} may spool");
        let said = format!("{error} {error:?}");
        assert!(
            said.contains("upstream broke near") && !said.contains(TOKEN),
            "{said}"
        );
    }
}

#[test]
fn a_request_timeout_the_ledger_reports_is_retryable() {
    let ledger = Ledger::factory();
    ledger.force(408, r#"{"error":"request timed out"}"#);
    let batch = batch_of(fixture("replay/batch.json"));
    let error = block_on(ledger.client().append(&batch)).expect_err("the ledger timed out");
    assert!(
        matches!(error, LedgerClientError::Unavailable { status: 408, .. }),
        "{error:?}"
    );
    assert!(error.retryable(), "HTTP 408 is transient and may spool");
}

#[test]
fn a_token_straddling_a_cut_leaves_no_prefix_in_any_diagnostic() {
    let batch = batch_of(fixture("replay/batch.json"));
    let cuts = [
        fiddle_runtime::ledger::MAX_RESPONSE_BYTES,
        fiddle_runtime::ledger::MAX_DIAGNOSTIC_BYTES,
    ];
    for status in [400u16, 404, 503] {
        for cut in cuts {
            for inside in [1usize, 6, TOKEN.len() / 2, TOKEN.len() - 1] {
                let body = format!("{}{TOKEN}{}", "x".repeat(cut - inside), "y".repeat(64));
                let ledger = Ledger::factory();
                ledger.force(status, &body);
                let error =
                    block_on(ledger.client().append(&batch)).expect_err("the ledger refused");
                let said = format!("{error} {error:?}");
                assert!(
                    said.contains(&"x".repeat(1000)),
                    "the answered body reached the diagnostic: HTTP {status} cut {cut}"
                );
                let leaked = (6..=TOKEN.len()).find(|n| said.contains(&TOKEN[..*n]));
                assert_eq!(
                    leaked,
                    None,
                    "HTTP {status}, cut {cut}, {inside} token bytes inside: a token prefix survived"
                );
            }
        }
    }
}

#[test]
fn a_success_whose_counts_do_not_cover_the_batch_is_malformed() {
    let batch = batch_of(fixture("replay/batch.json"));
    for counts in [
        r#"{"accepted":0,"duplicates":0}"#,
        r#"{"accepted":2,"duplicates":0}"#,
        r#"{"accepted":3,"duplicates":1}"#,
    ] {
        let ledger = Ledger::factory();
        ledger.force(200, counts);
        let error = block_on(ledger.client().append(&batch))
            .expect_err("counts that do not cover three records are not a success");
        assert!(
            matches!(&error, LedgerClientError::Malformed { status: 200, text } if text.contains("3 records")),
            "{counts}: {error:?}"
        );
        assert!(!error.retryable(), "{counts}");
    }
    for counts in [
        r#"{"accepted":3,"duplicates":0}"#,
        r#"{"accepted":1,"duplicates":2}"#,
        r#"{"accepted":0,"duplicates":3}"#,
    ] {
        let ledger = Ledger::factory();
        ledger.force(200, counts);
        block_on(ledger.client().append(&batch))
            .expect("counts that cover the batch are a success");
    }
}

#[test]
fn an_unreachable_ledger_is_retryable_and_names_no_status() {
    let closed = TcpListener::bind("127.0.0.1:0").expect("a port binds");
    let addr = closed.local_addr().expect("an address");
    drop(closed);
    let client = LedgerClient::new(&format!("http://{addr}"), TOKEN, PATIENT).expect("builds");
    let error = block_on(client.whoami()).expect_err("nothing listens");
    assert!(
        matches!(error, LedgerClientError::Unreachable(_)),
        "{error:?}"
    );
    assert_eq!(error.status(), None);
    assert!(error.retryable());
    assert!(!format!("{error} {error:?}").contains(TOKEN));
}

#[test]
fn a_silent_ledger_ends_at_the_configured_timeout() {
    let ledger = Ledger::factory();
    ledger.go_silent();
    let client =
        LedgerClient::new(&ledger.base_url(), TOKEN, Duration::from_millis(300)).expect("builds");
    let started = Instant::now();
    let error = block_on(client.whoami()).expect_err("a silent ledger cannot answer");
    let waited = started.elapsed();
    assert!(
        matches!(error, LedgerClientError::Unreachable(_)),
        "{error:?}"
    );
    assert!(error.retryable());
    assert!(waited >= Duration::from_millis(300), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    assert_eq!(ledger.captured().len(), 1, "the request reached the ledger");
}

#[test]
fn an_oversized_answer_is_refused_rather_than_buffered() {
    let ledger = Ledger::factory();
    let padding = "x".repeat(fiddle_runtime::ledger::MAX_RESPONSE_BYTES + 1);
    ledger.force(
        200,
        &json!({"accepted": 3, "duplicates": 0, "padding": padding}).to_string(),
    );
    let batch = batch_of(fixture("replay/batch.json"));
    let error = block_on(ledger.client().append(&batch)).expect_err("too large");
    assert!(
        matches!(&error, LedgerClientError::Malformed { status: 200, text } if text.contains("exceeds")),
        "{error:?}"
    );
    assert!(!error.retryable());
    assert!(format!("{error}").len() < 4096);

    let fits = Ledger::factory();
    fits.force(200, r#"{"accepted":3,"duplicates":0}"#);
    let appended = block_on(fits.client().append(&batch)).expect("a small answer parses");
    assert_eq!((appended.accepted, appended.duplicates), (3, 0));
}

#[test]
fn a_success_without_the_contract_counts_is_malformed() {
    let ledger = Ledger::factory();
    ledger.force(200, r#"{"accepted":3}"#);
    let batch = batch_of(fixture("replay/batch.json"));
    let error = block_on(ledger.client().append(&batch)).expect_err("no duplicates count");
    assert!(
        matches!(error, LedgerClientError::Malformed { status: 200, .. }),
        "{error:?}"
    );
}

#[test]
fn a_bearer_is_never_sent_over_plain_http_to_a_remote_host() {
    let refused = LedgerClient::new("http://ledger.example.com", TOKEN, PATIENT)
        .expect_err("plain http to a remote host is refused");
    assert!(
        matches!(refused, LedgerClientError::InsecureUrl(_)),
        "{refused:?}"
    );
    assert!(!format!("{refused} {refused:?}").contains(TOKEN));
    LedgerClient::new("https://ledger.example.com", TOKEN, PATIENT).expect("https builds");
    LedgerClient::new("http://127.0.0.1:9", TOKEN, PATIENT).expect("loopback http builds");
    LedgerClient::new("http://localhost:9", TOKEN, PATIENT).expect("localhost http builds");
}

#[test]
fn the_client_debug_view_never_carries_the_token() {
    let ledger = Ledger::factory();
    let client = ledger.client();
    let shown = format!("{client:?}");
    assert!(shown.contains(&ledger.base_url()), "{shown}");
    assert!(!shown.contains(TOKEN), "{shown}");
}
