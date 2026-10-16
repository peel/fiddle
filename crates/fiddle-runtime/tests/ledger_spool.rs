use fiddle_runtime::ledger::{
    Delivery, LedgerClient, LedgerClientError, Name, Spool, SpoolError, WriteBatch,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOKEN: &str = "sentinel-factory-token-0d9e4a7c2b51f6e8a3c0";
const WRONG_TOKEN: &str = "revoked-factory-token-7a1c";
const FACTORY: &str = "reference";
const PATIENT: Duration = Duration::from_secs(5);
const TEST_NAME: &str = "spool_exact_batches_without_hiding_invalid_writes";
const ROLE: &str = "FIDDLE_SPOOL_TEST_ROLE";
const URL: &str = "FIDDLE_SPOOL_TEST_URL";
const WRITER: &str = "FIDDLE_SPOOL_TEST_WRITER";
const HOLD: &str = "FIDDLE_SPOOL_TEST_HOLD";
const MARK: &str = "spool-test-report:";
const BATCHES_PER_WRITER: usize = 12;
const REFUSED_WRITER: usize = 1;
const REFUSED_INDEX: usize = 3;

struct State {
    forced: Option<(u16, String)>,
    delay: Duration,
    subject: String,
    whoamis: usize,
    stored: BTreeMap<String, Value>,
    posts: Vec<Vec<u8>>,
}

struct Ledger {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

impl Ledger {
    fn start() -> Ledger {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port binds");
        let addr = listener.local_addr().expect("the port has an address");
        let state = Arc::new(Mutex::new(State {
            forced: None,
            delay: Duration::ZERO,
            subject: FACTORY.to_string(),
            whoamis: 0,
            stored: BTreeMap::new(),
            posts: Vec::new(),
        }));
        let serving = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let serving = Arc::clone(&serving);
                std::thread::spawn(move || serve(stream, &serving));
            }
        });
        Ledger { addr, state }
    }

    fn failing(status: u16) -> Ledger {
        let ledger = Ledger::start();
        ledger.force(status);
        ledger
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn client(&self) -> LedgerClient {
        LedgerClient::new(&self.base_url(), TOKEN, PATIENT).expect("the client builds")
    }

    fn force(&self, status: u16) {
        self.state.lock().unwrap().forced = Some((
            status,
            json!({"error": format!("forced {status}")}).to_string(),
        ));
    }

    fn delay(&self, delay: Duration) {
        self.state.lock().unwrap().delay = delay;
    }

    fn answer_subject(&self, subject: &str) {
        self.state.lock().unwrap().subject = subject.to_string();
    }

    fn whoamis(&self) -> usize {
        self.state.lock().unwrap().whoamis
    }

    fn release(&self) {
        self.state.lock().unwrap().forced = None;
    }

    fn posts(&self) -> Vec<Vec<u8>> {
        self.state.lock().unwrap().posts.clone()
    }

    fn stored(&self, id: &str) -> Option<Value> {
        self.state.lock().unwrap().stored.get(id).cloned()
    }
}

fn unreachable_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port binds");
    let addr = listener.local_addr().expect("the port has an address");
    drop(listener);
    format!("http://{addr}")
}

fn serve(mut stream: TcpStream, state: &Arc<Mutex<State>>) {
    let Some((method, path, authorization, body)) = read_request(&mut stream) else {
        return;
    };
    let delay = state.lock().unwrap().delay;
    if method == "POST" {
        std::thread::sleep(delay);
    }
    let (status, reply) = {
        let mut held = state.lock().unwrap();
        answer(&method, &path, &authorization, &body, &mut held)
    };
    let reply = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    );
    let _ = stream.write_all(reply.as_bytes());
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, String, Vec<u8>)> {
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
    let authorization = headers.get("authorization").cloned().unwrap_or_default();
    Some((method, path, authorization, body))
}

fn answer(
    method: &str,
    path: &str,
    authorization: &str,
    body: &[u8],
    state: &mut State,
) -> (u16, String) {
    if authorization != format!("Bearer {TOKEN}") {
        return (401, json!({"error": "unknown token"}).to_string());
    }
    match (method, path) {
        ("GET", "/v1/whoami") => {
            state.whoamis += 1;
            (
                200,
                json!({"kind": "factory", "subject": state.subject}).to_string(),
            )
        }
        ("POST", "/v1/records") => {
            state.posts.push(body.to_vec());
            if let Some(forced) = state.forced.clone() {
                return forced;
            }
            append(body, state)
        }
        _ => (404, json!({"error": "no such route"}).to_string()),
    }
}

fn append(body: &[u8], state: &mut State) -> (u16, String) {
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
        match state.stored.get(&id) {
            Some(held) if held == record => duplicates += 1,
            Some(_) => {
                return (
                    409,
                    json!({"error": format!("record {id} reuses an id with different content"), "record_index": index, "record_id": id})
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

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime builds")
        .block_on(future)
}

fn fixture() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/ledger/fixtures/replay/batch.json");
    let text = std::fs::read_to_string(path).expect("the fixture reads");
    serde_json::from_str(&text).expect("the fixture is json")
}

fn document_for(writer: usize, index: usize) -> Value {
    let mut document = fixture();
    let run_id = format!("{:08x}-{index:04x}-4fff-8000-00000000f00d", writer + 1);
    for (position, record) in document["records"]
        .as_array_mut()
        .expect("records")
        .iter_mut()
        .enumerate()
    {
        record["id"] = json!(format!(
            "{:08x}-{index:04x}-4{position:03x}-8000-00000000f00d",
            writer + 1
        ));
        record["run_id"] = json!(run_id);
        record["occurred_at"] = json!(format!(
            "2026-08-24T{:02}:{index:02}:{position:02}Z",
            writer + 10
        ));
    }
    document
}

fn batch_for(writer: usize, index: usize) -> WriteBatch {
    serde_json::from_value(document_for(writer, index)).expect("a factory write batch")
}

fn encoded(writer: usize, index: usize) -> Vec<u8> {
    batch_for(writer, index)
        .encode()
        .expect("the batch encodes")
}

fn conflicting_with(writer: usize, index: usize) -> WriteBatch {
    let document = document_for(writer, index);
    let mut first = document["records"][0].clone();
    first["harness"] = json!("n8n");
    serde_json::from_value(json!({"records": [first]})).expect("a factory write batch")
}

fn lines_of(bytes: &[u8]) -> Vec<Vec<u8>> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

fn sorted(mut lines: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    lines.sort();
    lines
}

fn read_spool(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_default()
}

fn spawn(role: &str, url: &str, spool: &Path, writer: usize, hold: bool) -> Child {
    Command::new(std::env::current_exe().expect("the test binary has a path"))
        .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
        .env(ROLE, role)
        .env(URL, url)
        .env(WRITER, writer.to_string())
        .env(HOLD, if hold { "1" } else { "0" })
        .env("FACTORY_LEDGER_SPOOL", spool)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("the child process starts")
}

fn report_of(child: &mut Child) -> Value {
    let stdout = child.stdout.take().expect("the child stdout is piped");
    for line in BufReader::new(stdout).lines() {
        let line = line.expect("the child writes text");
        if let Some(at) = line.find(MARK) {
            return serde_json::from_str(&line[at + MARK.len()..])
                .expect("the child report is json");
        }
    }
    panic!("the child exited without a report");
}

fn flush_report(outcome: Result<fiddle_runtime::ledger::Flushed, SpoolError>) -> Value {
    match outcome {
        Ok(flushed) => json!({
            "batches": flushed.batches,
            "remaining": flushed.remaining,
            "stopped": flushed.stopped.as_ref().map(ToString::to_string),
            "refused": [],
        }),
        Err(SpoolError::Refused {
            flushed, refusals, ..
        }) => json!({
            "batches": flushed.batches,
            "remaining": flushed.remaining,
            "stopped": flushed.stopped.as_ref().map(ToString::to_string),
            "refused": refusals
                .iter()
                .map(|refusal| json!({"line": refusal.line, "records": refusal.records, "status": refusal.error.status()}))
                .collect::<Vec<_>>(),
        }),
        Err(other) => json!({"error": other.to_string()}),
    }
}

fn child(role: &str) -> ! {
    let url = std::env::var(URL).expect("the child has a ledger url");
    let writer: usize = std::env::var(WRITER)
        .expect("the child has a writer index")
        .parse()
        .expect("the writer index is a number");
    let client = LedgerClient::new(&url, TOKEN, PATIENT).expect("the client builds");
    let factory = Name::parse(FACTORY).expect("the factory is a name");
    let spool = Spool::locate(None, &factory).expect("FACTORY_LEDGER_SPOOL names the spool");
    let report = match role {
        "writer" => {
            let deliveries: Vec<Value> = (0..BATCHES_PER_WRITER)
                .map(
                    |index| match block_on(spool.write(&client, &batch_for(writer, index))) {
                        Ok(Delivery::Spooled { cause }) => {
                            json!({"spooled": true, "status": cause.status()})
                        }
                        Ok(Delivery::Delivered(_)) => json!({"spooled": false, "delivered": true}),
                        Err(error) => json!({"spooled": false, "error": error.to_string()}),
                    },
                )
                .collect();
            json!({"path": spool.path(), "deliveries": deliveries})
        }
        "replay" => flush_report(block_on(spool.flush(&client))),
        other => panic!("no child role {other}"),
    };
    let mut stdout = std::io::stdout();
    writeln!(stdout, "{MARK}{report}").expect("the report writes");
    stdout.flush().expect("the report flushes");
    if std::env::var(HOLD).as_deref() == Ok("1") {
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
    std::process::exit(0);
}

fn refused_status(outcome: Result<Delivery, SpoolError>) -> Option<u16> {
    match outcome {
        Err(SpoolError::Ledger(error)) if !error.retryable() => error.status(),
        _ => None,
    }
}

fn exercise(input: Value) -> Value {
    if let Ok(role) = std::env::var(ROLE) {
        child(&role);
    }
    let failures: Vec<String> = input["failures"]
        .as_array()
        .expect("failures")
        .iter()
        .map(|failure| failure.as_str().expect("a failure name").to_string())
        .collect();
    let writers = input["writers"].as_u64().expect("writers") as usize;
    let dir = tempfile::tempdir().expect("a temporary directory");
    let spool_path = dir
        .path()
        .join("host")
        .join("spool")
        .join("reference.ndjson");
    let live = Ledger::start();
    let mut measured = serde_json::Map::new();
    let mut diagnostics = Vec::new();

    let transports: Vec<(String, String, Option<Ledger>)> = failures
        .iter()
        .filter_map(|failure| match failure.as_str() {
            "unreachable" => Some((failure.clone(), unreachable_url(), None)),
            "503" => {
                let down = Ledger::failing(503);
                Some((failure.clone(), down.base_url(), Some(down)))
            }
            _ => None,
        })
        .collect();
    let mut children: Vec<(String, Child, bool)> = (0..writers)
        .map(|writer| {
            let (failure, url, _) = &transports[writer % transports.len()];
            let hold = writer == 0;
            (
                failure.clone(),
                spawn("writer", url, &spool_path, writer, hold),
                hold,
            )
        })
        .collect();
    let mut spooled_by_transport = true;
    let mut killed = true;
    for (failure, child, hold) in children.iter_mut() {
        let report = report_of(child);
        let expected_status = match failure.as_str() {
            "503" => json!(503),
            _ => Value::Null,
        };
        let deliveries = report["deliveries"].as_array().cloned().unwrap_or_default();
        spooled_by_transport &= deliveries.len() == BATCHES_PER_WRITER
            && deliveries.iter().all(|delivery| {
                delivery["spooled"] == json!(true) && delivery["status"] == expected_status
            });
        if *hold {
            child.kill().expect("the held writer is killed");
            killed &= child.wait().expect("the killed writer is reaped").signal() == Some(9);
        } else {
            killed &= child.wait().expect("the writer exits").success();
        }
        diagnostics.push(json!({"writer": failure, "report": report}));
    }
    measured.insert("writer_killed_after_append".into(), json!(killed));

    let originals: Vec<Vec<u8>> = (0..writers)
        .flat_map(|writer| (0..BATCHES_PER_WRITER).map(move |index| encoded(writer, index)))
        .collect();
    let after_writers = read_spool(&spool_path);
    let lines = lines_of(&after_writers);
    let every_line_a_batch = lines.iter().all(|line| {
        serde_json::from_slice::<Value>(line)
            .ok()
            .and_then(|batch| batch["records"].as_array().map(Vec::len))
            == Some(3)
    });
    measured.insert(
        "all_lines_parse".into(),
        json!(
            after_writers.ends_with(b"\n")
                && every_line_a_batch
                && lines.len() == originals.len()
                && sorted(lines.clone()) == sorted(originals.clone())
        ),
    );

    let spool = Spool::new(&spool_path);
    let mut refusals_loud = true;
    for failure in &failures {
        let status = match failure.as_str() {
            "401" => {
                let revoked = LedgerClient::new(&live.base_url(), WRONG_TOKEN, PATIENT)
                    .expect("the client builds");
                refused_status(block_on(spool.write(&revoked, &batch_for(7, 0))))
            }
            "400" => {
                live.force(400);
                let outcome = block_on(spool.write(&live.client(), &batch_for(7, 1)));
                live.release();
                refused_status(outcome)
            }
            "409" => {
                let client = live.client();
                let first = block_on(spool.write(&client, &batch_for(7, 2)));
                let delivered = matches!(first, Ok(Delivery::Delivered(_)));
                let changed = block_on(spool.write(&client, &conflicting_with(7, 2)));
                refused_status(changed).filter(|_| delivered)
            }
            _ => continue,
        };
        diagnostics.push(json!({"refusal": failure, "status": status}));
        refusals_loud &= status.map(|status| status.to_string()) == Some(failure.clone());
    }
    let unchanged_by_refusals = read_spool(&spool_path) == after_writers;
    measured.insert(
        "only_transport_server_spooled".into(),
        json!(spooled_by_transport && refusals_loud && unchanged_by_refusals),
    );

    let conflicted = block_on(
        live.client()
            .append(&conflicting_with(REFUSED_WRITER, REFUSED_INDEX)),
    );
    diagnostics.push(json!({"conflict_seeded": conflicted.is_ok()}));
    let posts_before_replay = live.posts().len();
    let replay = if input["restart_before_flush"] == json!(true) {
        let mut replayer = spawn("replay", &live.base_url(), &spool_path, 0, false);
        let report = report_of(&mut replayer);
        let exited = replayer.wait().expect("the replayer exits").success();
        json!({"report": report, "exited": exited})
    } else {
        json!({"report": flush_report(block_on(spool.flush(&live.client()))), "exited": true})
    };
    diagnostics.push(json!({"replay": replay}));
    let replayed = live.posts()[posts_before_replay..].to_vec();
    let fields_kept = replayed.iter().all(|body| {
        let sent: Value = serde_json::from_slice(body).expect("the replayed body is json");
        sent["records"]
            .as_array()
            .expect("records")
            .iter()
            .all(|record| {
                let id = record["id"].as_str().expect("an id");
                let original = originals
                    .iter()
                    .map(|original| serde_json::from_slice::<Value>(original).expect("json"))
                    .flat_map(|batch| batch["records"].as_array().cloned().unwrap_or_default())
                    .find(|candidate| candidate["id"] == record["id"]);
                original.as_ref() == Some(record)
                    && (live.stored(id).as_ref() == Some(record)
                        || id.starts_with(&format!(
                            "{:08x}-{REFUSED_INDEX:04x}-",
                            REFUSED_WRITER + 1
                        )))
            })
    });
    measured.insert(
        "replay_bytes_equal".into(),
        json!(
            replay["exited"] == json!(true)
                && sorted(replayed.clone()) == sorted(originals.clone())
                && fields_kept
        ),
    );

    let refused_original = encoded(REFUSED_WRITER, REFUSED_INDEX);
    let after_replay = read_spool(&spool_path);
    let refused_lines = replay["report"]["refused"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    measured.insert(
        "refused_line_retained".into(),
        json!(
            after_replay == [refused_original.as_slice(), b"\n"].concat()
                && refused_lines.len() == 1
                && refused_lines[0]["status"] == json!(409)
                && replay["report"]["batches"] == json!(originals.len() - 1)
                && replay["report"]["remaining"] == json!(1)
        ),
    );

    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, b"not a directory").expect("the blocker writes");
    let offline = LedgerClient::new(&unreachable_url(), TOKEN, PATIENT).expect("the client builds");
    let unwritable =
        block_on(Spool::new(blocker.join("reference.ndjson")).write(&offline, &batch_for(8, 0)));
    let unwritable_visible = matches!(
        &unwritable,
        Err(SpoolError::NotKept { cause, spool }) if cause.retryable() && matches!(**spool, SpoolError::Io { .. })
    );
    let small = dir.path().join("small.ndjson");
    let exhausted = block_on(Spool::with_limit(&small, 64).write(&offline, &batch_for(8, 1)));
    let exhausted_visible = matches!(
        &exhausted,
        Err(SpoolError::NotKept { spool, .. }) if matches!(**spool, SpoolError::Exhausted { .. })
    ) && read_spool(&small).is_empty();
    diagnostics.push(json!({
        "unwritable": format!("{unwritable:?}"),
        "exhausted": format!("{exhausted:?}"),
    }));
    measured.insert(
        "spool_write_failure_visible".into(),
        json!(unwritable_visible && exhausted_visible),
    );
    measured.insert("diagnostics".into(), json!(diagnostics));
    drop(transports);
    Value::Object(measured)
}

#[test]
fn spool_exact_batches_without_hiding_invalid_writes() {
    let measured = exercise(
        json!({"failures":["unreachable","503","401","400","409"],"writers":2,"restart_before_flush":true}),
    );
    assert_eq!(measured["only_transport_server_spooled"], json!(true));
    assert_eq!(measured["all_lines_parse"], json!(true));
    assert_eq!(measured["replay_bytes_equal"], json!(true));
    assert_eq!(measured["refused_line_retained"], json!(true));
    assert_eq!(measured["spool_write_failure_visible"], json!(true));
}

#[test]
fn the_held_writer_died_by_signal_after_its_appends() {
    let measured =
        exercise(json!({"failures":["unreachable","503"],"writers":2,"restart_before_flush":true}));
    assert_eq!(measured["writer_killed_after_append"], json!(true));
    assert_eq!(measured["all_lines_parse"], json!(true));
    assert_eq!(measured["replay_bytes_equal"], json!(true));
}

#[test]
fn a_flush_the_ledger_cannot_receive_keeps_every_line_in_order() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let spool = Spool::new(dir.path().join("reference.ndjson"));
    let down = Ledger::failing(503);
    for index in 0..3 {
        let outcome = block_on(spool.write(&down.client(), &batch_for(4, index)));
        assert!(
            matches!(outcome, Ok(Delivery::Spooled { .. })),
            "{outcome:?}"
        );
    }
    let before = read_spool(spool.path());
    let expected: Vec<u8> = (0..3)
        .flat_map(|index| [encoded(4, index), b"\n".to_vec()].concat())
        .collect();
    assert_eq!(before, expected, "each batch is one line, in write order");

    let posted = down.posts().len();
    let flushed =
        block_on(spool.flush(&down.client())).expect("an unavailable ledger is not a refusal");
    assert_eq!(flushed.batches, 0);
    assert_eq!(flushed.remaining, 3);
    assert_eq!(
        flushed.stopped.as_ref().and_then(|error| error.status()),
        Some(503)
    );
    assert_eq!(
        down.posts().len() - posted,
        1,
        "the flush stops at the first unavailable answer"
    );
    assert_eq!(read_spool(spool.path()), before);

    down.release();
    let flushed = block_on(spool.flush(&down.client())).expect("the ledger takes the spool");
    assert_eq!(
        (flushed.batches, flushed.accepted, flushed.remaining),
        (3, 9, 0)
    );
    assert!(read_spool(spool.path()).is_empty());
}

#[test]
fn a_cut_last_line_is_reported_and_nothing_is_sent() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("reference.ndjson");
    let whole = encoded(5, 0);
    let cut = &whole[..whole.len() / 2];
    std::fs::write(&path, [whole.as_slice(), b"\n", cut].concat()).expect("the spool writes");
    let live = Ledger::start();
    let spool = Spool::new(&path);

    let refused = block_on(spool.flush(&live.client())).expect_err("a cut line is corruption");
    assert!(
        matches!(refused, SpoolError::Corrupt { line: 2, .. }),
        "{refused:?}"
    );
    assert!(
        live.posts().is_empty(),
        "no batch was sent past a corrupt spool"
    );

    let offline = LedgerClient::new(&unreachable_url(), TOKEN, PATIENT).expect("the client builds");
    let kept = block_on(spool.write(&offline, &batch_for(5, 1)));
    assert!(matches!(kept, Ok(Delivery::Spooled { .. })), "{kept:?}");
    let held = read_spool(&path);
    let next = encoded(5, 1);
    assert!(
        held.ends_with(&[cut, b"\n", next.as_slice(), b"\n"].concat()),
        "the next append starts its own line after the cut one"
    );
    let refused = block_on(spool.flush(&live.client())).expect_err("the cut line stays corrupt");
    assert!(
        matches!(refused, SpoolError::Corrupt { line: 2, .. }),
        "{refused:?}"
    );
    assert_eq!(read_spool(&path), held, "a refused flush changes nothing");
}

#[test]
fn an_append_during_a_flush_waits_and_survives_the_rewrite() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("reference.ndjson");
    let down = Ledger::failing(503);
    let spooled = block_on(Spool::new(&path).write(&down.client(), &batch_for(6, 0)));
    assert!(
        matches!(spooled, Ok(Delivery::Spooled { .. })),
        "{spooled:?}"
    );

    let live = Arc::new(Ledger::start());
    live.delay(Duration::from_millis(800));
    let flushing = {
        let live = Arc::clone(&live);
        let path = path.clone();
        std::thread::spawn(move || {
            block_on(Spool::new(&path).flush(&live.client())).map(|flushed| flushed.batches)
        })
    };
    while live.posts().is_empty() {
        std::thread::sleep(Duration::from_millis(5));
    }
    let offline = LedgerClient::new(&unreachable_url(), TOKEN, PATIENT).expect("the client builds");
    let appended = block_on(Spool::new(&path).write(&offline, &batch_for(6, 1)));
    assert!(
        matches!(appended, Ok(Delivery::Spooled { .. })),
        "{appended:?}"
    );
    let flushed = flushing.join().expect("the flush thread ends");
    assert!(matches!(flushed, Ok(1)), "{flushed:?}");
    assert_eq!(
        String::from_utf8_lossy(&read_spool(&path)),
        String::from_utf8_lossy(&[encoded(6, 1).as_slice(), b"\n"].concat()),
        "the append waited for the flush lock, so the rewrite kept it"
    );
}

#[test]
fn a_credential_refusal_stops_the_flush_and_keeps_every_line() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let spool = Spool::new(dir.path().join("reference.ndjson"));
    let offline = LedgerClient::new(&unreachable_url(), TOKEN, PATIENT).expect("the client builds");
    for index in 0..4 {
        let outcome = block_on(spool.write(&offline, &batch_for(3, index)));
        assert!(
            matches!(outcome, Ok(Delivery::Spooled { .. })),
            "{outcome:?}"
        );
    }
    let before = read_spool(spool.path());
    let revoked = Ledger::failing(401);

    let refused = block_on(spool.flush(&revoked.client())).expect_err("a refused token is loud");
    assert_eq!(
        revoked.posts().len(),
        1,
        "the flush stops at the refused token"
    );
    assert_eq!(read_spool(spool.path()), before, "every line stays");
    match refused {
        SpoolError::Refused {
            flushed, refusals, ..
        } => {
            assert_eq!((flushed.batches, flushed.remaining), (0, 4));
            assert_eq!(refusals.len(), 1);
            assert_eq!(refusals[0].line, 1);
            assert!(
                matches!(refusals[0].error, LedgerClientError::Unauthorized(_)),
                "{:?}",
                refusals[0].error
            );
        }
        other => panic!("not a credential refusal: {other:?}"),
    }
}

#[test]
fn a_whoami_subject_outside_the_contract_stops_the_flush_and_keeps_every_line() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let spool = Spool::new(dir.path().join("reference.ndjson"));
    let offline = LedgerClient::new(&unreachable_url(), TOKEN, PATIENT).expect("the client builds");
    for index in 0..4 {
        let outcome = block_on(spool.write(&offline, &batch_for(2, index)));
        assert!(
            matches!(outcome, Ok(Delivery::Spooled { .. })),
            "{outcome:?}"
        );
    }
    let before = read_spool(spool.path());
    let misnamed = Ledger::start();
    misnamed.answer_subject("Not A Name");

    let refused = block_on(spool.flush(&misnamed.client()))
        .expect_err("a subject outside the contract is loud");
    assert_eq!(
        misnamed.whoamis(),
        1,
        "the flush stops at the refused subject"
    );
    assert!(
        misnamed.posts().is_empty(),
        "no batch is posted after the refusal"
    );
    assert_eq!(read_spool(spool.path()), before, "every line stays");
    match refused {
        SpoolError::Refused {
            flushed, refusals, ..
        } => {
            assert_eq!((flushed.batches, flushed.remaining), (0, 4));
            assert_eq!(refusals.len(), 1);
            assert_eq!(refusals[0].line, 1);
            assert!(
                matches!(refusals[0].error, LedgerClientError::FactorySubject(_)),
                "{:?}",
                refusals[0].error
            );
        }
        other => panic!("not a credential refusal: {other:?}"),
    }
}
