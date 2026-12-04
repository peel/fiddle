mod support;

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use support::{
    accepted, capability_extension_binary, git, toml_string, Reply, StubGateway, CREDENTIAL_VARS,
};

const INVOCATION_REF: &str = "beans:release-demo";
const CAPABILITY: &str = "fixture.release";
const RECORD_PREFIX: &str = "fiddle/meta";
const IMPLEMENT_NODE: &str = "implement";
const ACCEPTANCE_NODE: &str = "implement/acceptance";
const SINK_NODE: &str = "implement/sink-publish";
const ORACLE_CHECK: &str = "tests/acceptance/check.sh";
const LEASE: &str = "10s";

const MODEL_URL: &str = "CAPABILITY_EXTENSION_MODEL";
const REVIEWER_URL: &str = "CAPABILITY_EXTENSION_REVIEWER";
const SINK_URL: &str = "CAPABILITY_EXTENSION_SINK";
const BARRIER: &str = "CAPABILITY_EXTENSION_BARRIER";
const PARTIES: &str = "parties";
const ARRIVED: &str = "arrived-";
const TOKEN: &str = "CAPABILITY_EXTENSION_TOKEN";

const SENTINEL: &str = "sk-sentinel-concurrent-effect-must-never-be-printed-5b1e";
const REMOTE_MARK: &str = "remote-mark-concurrent-effect-93fd";
const CHECKOUT_MARK: &str = "checkout-mark-concurrent-effect-1a7c";
const REPORT_MARK: &str = "report-mark-concurrent-effect-6e20";
const STUB_MARK: &str = "stub-mark-concurrent-effect-c48b";
const MARKS: [&str; 5] = [SENTINEL, REMOTE_MARK, CHECKOUT_MARK, REPORT_MARK, STUB_MARK];

const IDENTITY_VERSION: &str = "fiddle.identity.v1";
const PAYLOAD_DOMAIN: &str = "delivery.payload";
const PATIENCE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(20);
const REPETITIONS: usize = 20;

fn brief() -> String {
    json!({ "text": "answer the brief" }).to_string()
}

fn answered(content: &str) -> Reply {
    accepted(support::completion(
        json!({"role": "assistant", "content": content}),
        "stop",
    ))
}

#[derive(Default)]
struct SinkState {
    publishes: Vec<String>,
    inspections: usize,
    hold: bool,
    provable: bool,
}

struct Sink {
    port: u16,
    state: Arc<Mutex<SinkState>>,
}

impl Sink {
    fn start() -> Sink {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(SinkState {
            hold: true,
            ..SinkState::default()
        }));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    return;
                };
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || served(stream, &shared));
            }
        });
        Sink { port, state }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn held(&self) -> std::sync::MutexGuard<'_, SinkState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn publishes(&self) -> Vec<String> {
        self.held().publishes.clone()
    }

    fn inspections(&self) -> usize {
        self.held().inspections
    }
}

fn served(mut stream: std::net::TcpStream, state: &Mutex<SinkState>) {
    let Some((path, body)) = request(&mut stream) else {
        return;
    };
    let lock = || {
        state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    let reply = match path.as_str() {
        "/publish" => {
            let mut held = lock();
            held.publishes.push(body);
            let receipt = format!("sink-receipt-{}", held.publishes.len());
            if held.hold {
                drop(held);
                let mut rest = Vec::new();
                let _ = stream.read_to_end(&mut rest);
                return;
            }
            receipt
        }
        "/inspect" => {
            let mut held = lock();
            held.inspections += 1;
            match held.provable {
                true => held
                    .publishes
                    .iter()
                    .position(|published| *published == body)
                    .map_or("unknown".to_string(), |at| {
                        format!("received sink-receipt-{}", at + 1)
                    }),
                false => "unknown".to_string(),
            }
        }
        _ => "unknown".to_string(),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    );
}

fn request(stream: &mut std::net::TcpStream) -> Option<(String, String)> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split_whitespace().nth(1)?.to_string();
    let length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    Some((path, String::from_utf8_lossy(&body).into_owned()))
}

fn factory_table() -> String {
    format!(
        "[factory]\n\
         mode = \"observed\"\n\
         record_prefix = \"{RECORD_PREFIX}\"\n\
         lease = \"{LEASE}\"\n\
         isolation_profile = \"trusted-host\"\n\
         agent_profile = \"current\"\n\
         \n\
         [factory.budget]\n\
         max_calls = 64\n\
         max_processed_tokens = 2000000\n\
         deadline = \"2h\"\n\
         verification_calls = 8\n\
         \n\
         [factory.resources]\n\
         model_requests = 3\n\
         commands = 2\n\
         provider_requests = 3\n\
         \n\
         [factory.context]\n\
         max_prompt_tokens = 32000\n\
         max_result_bytes = 16384\n\
         max_repeated_queries = 3\n"
    )
}

struct World {
    dir: tempfile::TempDir,
    stub: PathBuf,
    checks: PathBuf,
    model: StubGateway,
    reviewer: StubGateway,
    sink: Sink,
    base: String,
}

#[derive(Clone, Copy, Debug, Default)]
struct Calls {
    model: usize,
    reviews: usize,
    checks: usize,
}

impl Calls {
    fn since(self, earlier: Calls) -> Value {
        json!({
            "model": self.model - earlier.model,
            "reviews": self.reviews - earlier.reviews,
            "checks": self.checks - earlier.checks,
        })
    }
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join(STUB_MARK);
        std::fs::create_dir_all(&stub).unwrap();
        let checks = dir.path().join("logs").join("checks.log");
        std::fs::create_dir_all(checks.parent().unwrap()).unwrap();
        let mut world = World {
            dir,
            stub,
            checks,
            model: StubGateway::serving((0..4).map(|_| answered("42")).collect()),
            reviewer: StubGateway::serving((0..4).map(|_| answered("satisfied")).collect()),
            sink: Sink::start(),
            base: String::new(),
        };
        git(
            world.dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&world.remote())],
        );
        world.base = world.commit_rule("");
        world
    }

    fn remote(&self) -> PathBuf {
        self.dir.path().join(format!("{REMOTE_MARK}.git"))
    }

    fn commit_rule(&self, extra: &str) -> String {
        let seed = tempfile::tempdir().unwrap();
        let at = seed.path().join("seed");
        git(
            seed.path(),
            &["clone", "-q", path(&self.remote()), path(&at)],
        );
        let check = at.join(ORACLE_CHECK);
        std::fs::create_dir_all(check.parent().unwrap()).unwrap();
        std::fs::write(
            &check,
            format!(
                "echo checked >> '{}'\ngrep -q '\"answer\":\"4' output.json\n{extra}",
                self.checks.display()
            ),
        )
        .unwrap();
        git(&at, &["add", "-A"]);
        git(
            &at,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "the approved acceptance rule",
            ],
        );
        git(&at, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        git_output(&at, &["rev-parse", "HEAD"]).trim().to_string()
    }

    fn barrier(&self, name: &str, parties: usize) -> PathBuf {
        let at = self.dir.path().join("barriers").join(name);
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join(PARTIES), parties.to_string()).unwrap();
        at
    }

    fn calls(&self) -> Calls {
        Calls {
            model: self.model.served(),
            reviews: self.reviewer.served(),
            checks: std::fs::read_to_string(&self.checks)
                .unwrap_or_default()
                .lines()
                .count(),
        }
    }

    fn record(&self) -> Option<Value> {
        let remote = self.remote();
        let refs = git_output(
            &remote,
            &[
                "for-each-ref",
                "--format=%(refname)",
                &format!("refs/fiddle/records/{RECORD_PREFIX}/"),
            ],
        );
        let named = refs.lines().next()?.to_string();
        let shown = std::process::Command::new("git")
            .args(["show", &format!("{named}:record.json")])
            .current_dir(&remote)
            .output()
            .unwrap();
        serde_json::from_slice(&shown.stdout).ok()
    }

    fn objects_leak(&self) -> Value {
        let dumped = std::process::Command::new("git")
            .args(["cat-file", "--batch-all-objects", "--batch"])
            .current_dir(self.remote())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&dumped.stdout);
        match (dumped.status.success(), text.contains("record.json")) {
            (false, _) => json!("git cat-file did not dump the remote"),
            (true, false) => json!("the remote holds no record tree to scan"),
            (true, true) => json!(MARKS.iter().any(|mark| text.contains(mark))),
        }
    }

    fn worker(&self, barrier: Option<&Path>) -> Worker {
        self.worker_at(&self.base, barrier)
    }

    fn worker_at(&self, base: &str, barrier: Option<&Path>) -> Worker {
        let dir = tempfile::tempdir().unwrap();
        let clone = dir.path().join(CHECKOUT_MARK);
        git(
            dir.path(),
            &[
                "clone",
                "-q",
                "--no-local",
                "--single-branch",
                "--branch",
                "main",
                path(&self.remote()),
                path(&clone),
            ],
        );
        git(&clone, &["config", "maintenance.auto", "false"]);
        let config = dir.path().join("fiddle.toml");
        let document = format!(
            "[project]\nname = \"icecube\"\n\n[stub]\nroot = {}\n\n[report]\ndir = {}\n\n\
             {}\n\
             [factory.record]\nrepository = {}\nremote = {:?}\n\n\
             [factory.acceptance]\nbase = \"{}\"\n",
            toml_string(&self.stub),
            toml_string(&dir.path().join(REPORT_MARK)),
            factory_table(),
            toml_string(&clone),
            self.remote().display().to_string(),
            base,
        );
        std::fs::write(&config, document).unwrap();
        let mut command = std::process::Command::new(capability_extension_binary());
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(support::TRANSCRIPT_SWITCH);
        command.env_remove(BARRIER);
        command
            .args([
                "run",
                INVOCATION_REF,
                "--capability",
                CAPABILITY,
                "--input",
                &brief(),
                "--json",
                "--config",
                config.to_str().unwrap(),
            ])
            .env(TOKEN, SENTINEL)
            .env(MODEL_URL, self.model.base_url())
            .env(REVIEWER_URL, self.reviewer.base_url())
            .env(SINK_URL, self.sink.url())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(barrier) = barrier {
            command.env(BARRIER, barrier);
        }
        let child = command.spawn().unwrap();
        Worker { _dir: dir, child }
    }
}

struct Worker {
    _dir: tempfile::TempDir,
    child: Child,
}

impl Worker {
    fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    fn finished(self) -> Launched {
        Launched::from(self.child.wait_with_output().unwrap())
    }

    fn killed(mut self) -> Launched {
        self.child.kill().unwrap();
        self.finished()
    }
}

struct Launched {
    code: Option<i32>,
    signal: Option<i32>,
    stdout: String,
    stderr: String,
}

impl From<std::process::Output> for Launched {
    fn from(out: std::process::Output) -> Launched {
        use std::os::unix::process::ExitStatusExt;
        Launched {
            code: out.status.code(),
            signal: out.status.signal(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }
}

impl Launched {
    fn payload(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or(Value::Null)
    }

    fn leaked(&self) -> bool {
        MARKS
            .iter()
            .any(|mark| self.stdout.contains(mark) || self.stderr.contains(mark))
    }

    fn summary(&self) -> Value {
        json!({
            "exit": self.code,
            "signal": self.signal,
            "stdout": self.stdout,
            "stderr": self.stderr,
        })
    }
}

fn path(at: &Path) -> &str {
    at.to_str().unwrap()
}

fn git_output(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn digest_of_fields(domain: &str, fields: &[&[u8]]) -> String {
    let mut hasher = blake3::Hasher::new();
    let framed = [IDENTITY_VERSION.as_bytes(), domain.as_bytes()];
    for part in framed.into_iter().chain(fields.iter().copied()) {
        hasher.update(&(part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    hasher.finalize().to_hex().to_string()
}

fn candidates(outputs: &Value, node: &str) -> BTreeSet<(String, String)> {
    outputs
        .as_array()
        .into_iter()
        .flatten()
        .filter(|output| output["node"] == json!(node) || output["key"]["node"] == json!(node))
        .flat_map(|output| output["artifacts"].as_array().into_iter().flatten())
        .filter(|artifact| artifact["kind"] == "candidate")
        .filter_map(|artifact| {
            Some((
                artifact["object"].as_str()?.to_string(),
                artifact["digest"].as_str()?.to_string(),
            ))
        })
        .collect()
}

fn holds(record: &Value, node: &str) -> bool {
    record["outputs"]
        .as_array()
        .is_some_and(|outputs| outputs.iter().any(|output| output["key"]["node"] == node))
}

fn arrivals(barrier: &Path) -> usize {
    std::fs::read_dir(barrier)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().starts_with(ARRIVED))
                .count()
        })
        .unwrap_or(0)
}

fn claims(record: &Option<Value>) -> Value {
    let Some(record) = record else {
        return json!(null);
    };
    json!(record["claims"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|claim| json!({
            "operation": claim["operation"],
            "phase": claim["phase"],
            "epoch": claim["epoch"],
            "receipt": claim["receipt"],
            "payload": claim["payload"],
        }))
        .collect::<Vec<_>>())
}

fn epochs(record: &Option<Value>) -> Value {
    json!(record
        .iter()
        .flat_map(|record| record["leases"].as_array().into_iter().flatten())
        .map(|lease| lease["epoch"].clone())
        .collect::<Vec<_>>())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn superseded(world: &World) -> bool {
    let started = Instant::now();
    while started.elapsed() < PATIENCE {
        let expiry = world
            .record()
            .iter()
            .flat_map(|record| record["leases"].as_array().cloned().unwrap_or_default())
            .filter_map(|lease| lease["expires_at_ms"].as_u64())
            .max();
        match expiry {
            Some(expiry) if now_ms() <= expiry => std::thread::sleep(POLL),
            _ => return true,
        }
    }
    false
}

fn lose_after_retention(world: &World) -> (Launched, bool, Option<Value>) {
    let barrier = world.barrier("lost", 2);
    let mut lost = world.worker(Some(&barrier));
    let started = Instant::now();
    let mut retained = None;
    while started.elapsed() < PATIENCE && lost.alive() {
        retained = world
            .record()
            .filter(|record| holds(record, ACCEPTANCE_NODE));
        if retained.is_some() && arrivals(&barrier) == 1 {
            break;
        }
        std::thread::sleep(POLL);
    }
    let held_before_claim = lost.alive() && arrivals(&barrier) == 1 && retained.is_some();
    let launched = match lost.alive() {
        true => lost.killed(),
        false => lost.finished(),
    };
    (launched, held_before_claim, retained)
}

struct Race {
    first: Launched,
    second: Launched,
    killed_after_dispatch: bool,
    at_kill: Option<Value>,
}

fn race(world: &World) -> Race {
    let barrier = world.barrier("race", 2);
    let mut workers = [world.worker(Some(&barrier)), world.worker(Some(&barrier))];
    let started = Instant::now();
    while started.elapsed() < PATIENCE {
        let exited = workers
            .iter_mut()
            .map(Worker::alive)
            .filter(|alive| !alive)
            .count();
        if exited == 2 || (exited == 1 && !world.sink.publishes().is_empty()) {
            break;
        }
        std::thread::sleep(POLL);
    }
    let dispatched = world.sink.publishes().len() == 1;
    let alive = workers
        .iter_mut()
        .map(Worker::alive)
        .filter(|alive| *alive)
        .count();
    let at_kill = world.record();
    let mut ended = workers.map(|mut worker| match worker.alive() {
        true => worker.killed(),
        false => worker.finished(),
    });
    ended.sort_by_key(|launched| launched.code.is_some());
    let [first, second] = ended;
    Race {
        first,
        second,
        killed_after_dispatch: dispatched && alive == 1,
        at_kill,
    }
}

fn exercise(input: Value) -> Value {
    assert_eq!(
        input,
        json!({"workers": 2, "kill_after_dispatch": true, "recovery_worker": true})
    );
    let world = World::new();
    let before = world.calls();

    let (lost, held_before_claim, retained_record) = lose_after_retention(&world);
    let after_loss = world.calls();
    let retained = retained_record
        .as_ref()
        .map(|record| candidates(&record["outputs"], IMPLEMENT_NODE))
        .unwrap_or_default();

    let raced = race(&world);
    let after_race = world.calls();

    let expired_before_recovery = superseded(&world);
    world.sink.held().hold = false;
    let recovery = world.worker(None).finished();
    let after_recovery_record = world.record();
    let after_recovery = world.calls();

    world.sink.held().provable = true;
    let expired_before_control = superseded(&world);
    let control = world.worker(None).finished();
    let after_control_record = world.record();
    let after_control = world.calls();

    let rerun = world.worker(None).finished();
    let after_rerun = world.calls();

    let changed = world.commit_rule("test -s output.json\n");
    let expired_before_recheck = superseded(&world);
    let rechecked = world.worker_at(&changed, None).finished();
    let after_recheck_record = world.record();
    let after_recheck = world.calls();

    let publishes = world.sink.publishes();
    let selected: Vec<Value> = retained
        .iter()
        .map(|(object, digest)| json!({"candidate": object, "digest": digest}))
        .collect();
    let recomputed = retained.iter().all(|(object, digest)| {
        let raw = std::process::Command::new("git")
            .args(["cat-file", "commit", object])
            .current_dir(world.remote())
            .output()
            .unwrap();
        raw.status.success()
            && digest_of_fields("artifact", &[b"candidate", &raw.stdout]) == *digest
    });
    let published: Vec<Value> = publishes
        .iter()
        .map(|body| serde_json::from_str(body).unwrap_or(Value::Null))
        .collect();
    let claimed_payload = claims(&after_control_record)
        .as_array()
        .and_then(|claims| claims.first().cloned())
        .map(|claim| claim["payload"].clone())
        .unwrap_or(Value::Null);
    let payload_digest = publishes
        .first()
        .map(|body| digest_of_fields(PAYLOAD_DOMAIN, &[body.as_bytes()]));
    let selected_variant_digest_identical = retained.len() == 1
        && recomputed
        && published == selected
        && claimed_payload == json!(payload_digest)
        && candidates(&recovery.payload()["outputs"], IMPLEMENT_NODE) == retained
        && candidates(&control.payload()["outputs"], IMPLEMENT_NODE) == retained;
    let no_model_regeneration = after_loss.since(before)
        == json!({"model": 1, "reviews": 1, "checks": 1})
        && after_control.since(after_loss) == json!({"model": 0, "reviews": 0, "checks": 0});

    let launched = [
        &lost,
        &raced.first,
        &raced.second,
        &recovery,
        &control,
        &rerun,
        &rechecked,
    ];
    json!({
        "total_dispatches": publishes.len(),
        "recovery_reason": recovery.payload()["suspension"]["reason"],
        "exit_code": recovery.code,
        "selected_variant_digest_identical": selected_variant_digest_identical,
        "no_model_regeneration": no_model_regeneration,
        "lost": {
            "signal": lost.signal,
            "held_before_claim": held_before_claim,
            "calls": after_loss.since(before),
        },
        "race": {
            "killed_after_dispatch": raced.killed_after_dispatch,
            "killed_signal": raced.first.signal,
            "loser_exit": raced.second.code,
            "loser_named": raced.second.stderr.contains("fiddle::factory::admission_held"),
            "claims_at_kill": claims(&raced.at_kill),
            "epochs_at_kill": epochs(&raced.at_kill),
            "calls": after_race.since(after_loss),
        },
        "recovery": {
            "superseded": expired_before_recovery,
            "exit": recovery.code,
            "outcome": recovery.payload()["outcome"],
            "suspension": recovery.payload()["suspension"],
            "effects": recovery.payload()["effects"],
            "claims": claims(&after_recovery_record),
            "epochs": epochs(&after_recovery_record),
            "calls": after_recovery.since(after_race),
        },
        "control": {
            "superseded": expired_before_control,
            "exit": control.code,
            "outcome": control.payload()["outcome"],
            "suspension": control.payload()["suspension"],
            "effects": control.payload()["effects"],
            "claims": claims(&after_control_record),
            "epochs": epochs(&after_control_record),
            "calls": after_control.since(after_recovery),
        },
        "rerun": {
            "exit": rerun.code,
            "outcome": rerun.payload()["outcome"],
            "effects": rerun.payload()["effects"],
            "calls": after_rerun.since(after_control),
        },
        "rechecked": {
            "superseded": expired_before_recheck,
            "exit": rechecked.code,
            "outcome": rechecked.payload()["outcome"],
            "evaluation": rechecked.payload()["evaluation"],
            "effects": rechecked.payload()["effects"],
            "claims": claims(&after_recheck_record),
            "epochs": epochs(&after_recheck_record),
            "acceptance_outputs": after_recheck_record
                .as_ref()
                .and_then(|record| record["outputs"].as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter(|output| output["key"]["node"] == ACCEPTANCE_NODE)
                .count(),
            "calls": after_recheck.since(after_rerun),
        },
        "inspections": world.sink.inspections(),
        "marks_printed": launched.iter().any(|run| run.leaked()),
        "remote_objects_leak": world.objects_leak(),
        "launched": launched.iter().map(|run| run.summary()).collect::<Vec<_>>(),
    })
}

fn expected_shape(measured: &Value) -> Value {
    let payload = &measured["recovery"]["claims"][0]["payload"];
    let claim = |phase: &str, epoch: u64, receipt: Value| {
        json!([{
            "operation": "fixture.sink_publish",
            "phase": phase,
            "epoch": epoch,
            "receipt": receipt,
            "payload": payload,
        }])
    };
    json!({
        "total_dispatches": 1,
        "recovery_reason": "unresolved_effect",
        "exit_code": 10,
        "selected_variant_digest_identical": true,
        "no_model_regeneration": true,
        "lost": {
            "signal": 9,
            "held_before_claim": true,
            "calls": {"model": 1, "reviews": 1, "checks": 1},
        },
        "race": {
            "killed_after_dispatch": true,
            "killed_signal": 9,
            "loser_exit": 11,
            "loser_named": true,
            "claims_at_kill": claim("applying", 1, Value::Null),
            "epochs_at_kill": [1],
            "calls": {"model": 0, "reviews": 0, "checks": 0},
        },
        "recovery": {
            "superseded": true,
            "exit": 10,
            "outcome": "suspended",
            "suspension": {
                "node": SINK_NODE,
                "reason": "unresolved_effect",
                "detail": measured["recovery"]["suspension"]["detail"],
                "inspection": measured["recovery"]["suspension"]["inspection"],
            },
            "effects": [{
                "node": SINK_NODE,
                "reused": false,
                "claim": {
                    "phase": "unknown",
                    "receipt": null,
                    "dispatched": false,
                },
            }],
            "claims": claim("unknown", 1, Value::Null),
            "epochs": [2],
            "calls": {"model": 0, "reviews": 0, "checks": 0},
        },
        "control": {
            "superseded": true,
            "exit": 0,
            "outcome": "retained",
            "suspension": null,
            "effects": [{
                "node": SINK_NODE,
                "reused": false,
                "claim": {
                    "phase": "committed",
                    "receipt": "sink-receipt-1",
                    "dispatched": false,
                },
            }],
            "claims": claim("committed", 1, json!("sink-receipt-1")),
            "epochs": [3],
            "calls": {"model": 0, "reviews": 0, "checks": 0},
        },
        "rerun": {
            "exit": 0,
            "outcome": "retained",
            "effects": [{"node": SINK_NODE, "reused": true}],
            "calls": {"model": 0, "reviews": 0, "checks": 0},
        },
        "rechecked": {
            "superseded": true,
            "exit": 0,
            "outcome": "retained",
            "evaluation": {"node": ACCEPTANCE_NODE, "reused": false},
            "effects": [{
                "node": SINK_NODE,
                "reused": false,
                "claim": {
                    "phase": "committed",
                    "receipt": "sink-receipt-1",
                    "dispatched": false,
                },
            }],
            "claims": claim("committed", 1, json!("sink-receipt-1")),
            "epochs": [4],
            "acceptance_outputs": 1,
            "calls": {"model": 0, "reviews": 1, "checks": 1},
        },
        "inspections": 2,
        "marks_printed": false,
        "remote_objects_leak": false,
        "launched": measured["launched"],
    })
}

fn inspection_names_the_claim(measured: &Value) -> bool {
    let inspection = &measured["recovery"]["suspension"]["inspection"];
    let refs = inspection.as_array().cloned().unwrap_or_default();
    refs.len() == 2
        && refs[0].as_str().is_some_and(|named| {
            named.starts_with(&format!("refs/fiddle/records/{RECORD_PREFIX}/"))
        })
        && refs[1]
            .as_str()
            .is_some_and(|named| named.starts_with("claim:"))
}

#[test]
fn prove_race_and_crash_safety_with_independent_cli_workers() {
    let measured = exercise(json!({"workers":2,"kill_after_dispatch":true,"recovery_worker":true}));
    eprintln!("measured: {measured:#}");
    assert_eq!(measured["total_dispatches"], json!(1), "{measured:#}");
    assert_eq!(
        measured["recovery_reason"],
        json!("unresolved_effect"),
        "{measured:#}"
    );
    assert_eq!(measured["exit_code"], json!(10), "{measured:#}");
    assert_eq!(
        measured["selected_variant_digest_identical"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["no_model_regeneration"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured, expected_shape(&measured), "{measured:#}");
    assert!(inspection_names_the_claim(&measured), "{measured:#}");
}

#[test]
fn the_race_and_crash_hold_in_every_one_of_twenty_repetitions() {
    let results: Vec<Value> = (0..REPETITIONS)
        .map(|_| {
            let measured =
                exercise(json!({"workers":2,"kill_after_dispatch":true,"recovery_worker":true}));
            let held =
                measured == expected_shape(&measured) && inspection_names_the_claim(&measured);
            json!({
                "held": held,
                "total_dispatches": measured["total_dispatches"],
                "loser_exit": measured["race"]["loser_exit"],
                "recovery_exit": measured["exit_code"],
                "recovery_reason": measured["recovery_reason"],
                "control_exit": measured["control"]["exit"],
                "rechecked_exit": measured["rechecked"]["exit"],
                "epochs": [
                    measured["race"]["epochs_at_kill"],
                    measured["recovery"]["epochs"],
                    measured["control"]["epochs"],
                    measured["rechecked"]["epochs"],
                ],
                "detail": if held { Value::Null } else { measured },
            })
        })
        .collect();
    let summary: Vec<Value> = results
        .iter()
        .map(|result| {
            json!([
                result["held"],
                result["total_dispatches"],
                result["loser_exit"],
                result["recovery_exit"],
                result["recovery_reason"],
                result["control_exit"],
            ])
        })
        .collect();
    let epochs: Vec<Value> = results
        .iter()
        .map(|result| json!([result["rechecked_exit"], result["epochs"]]))
        .collect();
    eprintln!(
        "twenty repetitions: {}; rechecked exits and epochs: {}",
        json!(summary),
        json!(epochs)
    );
    assert_eq!(
        summary,
        vec![json!([true, 1, 11, 10, "unresolved_effect", 0]); REPETITIONS],
        "{:#}",
        json!(results)
    );
}
