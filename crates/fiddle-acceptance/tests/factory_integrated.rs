mod support;

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use support::{capability_extension_binary, git, toml_string, Scenario, CREDENTIAL_VARS};

const RECORD_PREFIX: &str = "fiddle/meta";
const ORACLE_CHECK: &str = "tests/acceptance/check.sh";
const SENSORS: [&str; 2] = ["draft-check", "style-check"];
const TRACKER: &str = "tracker";

const RELEASE: &str = "fixture.release";
const RELEASE_REF: &str = "beans:integrated-release";
const IMPLEMENT_NODE: &str = "implement";
const ACCEPTANCE_NODE: &str = "implement/acceptance";
const SINK_NODE: &str = "implement/sink-publish";

const METERED: &str = "fixture.metered";
const METERED_REF: &str = "beans:integrated-metered";
const METERED_CALLS: u64 = 3;
const RAISED_CALLS: u64 = 5;
const OPERATOR: &str = "ops-on-call";

const SURVEY: &str = "fixture.survey";
const SURVEY_REF: &str = "beans:integrated-survey";
const SURVEY_ITEMS: [&str; 4] = ["e", "f", "g", HELD_ITEM];
const HELD_ITEM: &str = "hold";
const SURVEY_LIMIT: u64 = 2;
const OVERREACH: &str = "fixture.overreach";
const OVERREACH_REF: &str = "beans:integrated-overreach";
const AUTHORITY_REFUSAL: &str = "its parent grants no authority for that effect";
const TRACKER_LINKS: &str = "links";
const TRACKER_ATTEMPTS: &str = "attempts";
const TRACKER_HOLD: &str = "hold";
const CHECKED: &str = "fixture.checked";
const CHECKED_REF: &str = "beans:integrated-checked";
const CHECKED_ACCEPTANCE: &str = "develop/acceptance";

const LEGACY_WORK: &str = "fiddle-m0-demo";
const LEGACY_REF: &str = "beans:fiddle-m0-demo";

const MODEL_URL: &str = "CAPABILITY_EXTENSION_MODEL";
const REVIEWER_URL: &str = "CAPABILITY_EXTENSION_REVIEWER";
const PROVIDER_URL: &str = "CAPABILITY_EXTENSION_PROVIDER";
const SINK_URL: &str = "CAPABILITY_EXTENSION_SINK";
const BARRIER: &str = "CAPABILITY_EXTENSION_BARRIER";
const PARTIES: &str = "parties";
const ARRIVED: &str = "arrived-";
const TOKEN: &str = "CAPABILITY_EXTENSION_TOKEN";

const LIVE_VARIABLES: [&str; 4] = [
    "FIDDLE_GITHUB_TOKEN",
    "FIDDLE_CVE_TAG",
    "FIDDLE_CONFINEMENT_IMAGE",
    "FIDDLE_CVE_REPO",
];
const LIVE_LANES: [&str; 2] = ["live-confinement", "live-cve-steering"];

const SENTINEL: &str = "sk-sentinel-integrated-must-never-be-printed-3e71";
const REMOTE_MARK: &str = "remote-mark-integrated-9a40";
const CHECKOUT_MARK: &str = "checkout-mark-integrated-1d5b";
const REPORT_MARK: &str = "report-mark-integrated-c62f";
const STUB_MARK: &str = "stub-mark-integrated-74e8";
const MARKS: [&str; 5] = [SENTINEL, REMOTE_MARK, CHECKOUT_MARK, REPORT_MARK, STUB_MARK];

const IDENTITY_VERSION: &str = "fiddle.identity.v1";
const PAYLOAD_DOMAIN: &str = "delivery.payload";
const EFFECT_LEASE: &str = "10s";
const BUDGET_LEASE: &str = "10s";
const SURVEY_LEASE: &str = "20s";
const PROBE_HOLD: Duration = Duration::from_millis(300);
const PATIENCE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(20);

type Answer = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

#[derive(Default)]
struct Served {
    bodies: Vec<String>,
    current: usize,
    peak: usize,
    released: bool,
}

struct Gateway {
    port: u16,
    served: Arc<(Mutex<Served>, Condvar)>,
}

impl Gateway {
    fn start(answer: Answer, hold: Duration) -> Gateway {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served: Arc<(Mutex<Served>, Condvar)> = Arc::default();
        let shared = Arc::clone(&served);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = Arc::clone(&shared);
                let answer = Arc::clone(&answer);
                std::thread::spawn(move || serve(stream, &shared, &answer, hold));
            }
        });
        Gateway { port, served }
    }

    fn model(script: Vec<Option<&str>>) -> Gateway {
        let script: VecDeque<Option<String>> = script
            .into_iter()
            .map(|reply| reply.map(str::to_string))
            .collect();
        let script = Arc::new(Mutex::new(script));
        Gateway::start(
            Arc::new(move |received| {
                let next = script
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Some("the script is spent".to_string()));
                next.map(|content| completion(&content, received))
            }),
            Duration::ZERO,
        )
    }

    fn provider() -> Gateway {
        Gateway::start(
            Arc::new(|received| {
                let item = received.trim();
                (item != HELD_ITEM).then(|| format!("seen {item}"))
            }),
            PROBE_HOLD,
        )
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Served> {
        self.served
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn bodies(&self) -> Vec<String> {
        self.held().bodies.clone()
    }

    fn received(&self) -> usize {
        self.held().bodies.len()
    }

    fn peak(&self) -> usize {
        self.held().peak
    }

    fn waiting(&self) -> bool {
        let served = self.held();
        served.current > 0 && !served.released
    }

    fn release(&self) {
        self.held().released = true;
        self.served.1.notify_all();
    }
}

fn completion(content: &str, received: &str) -> String {
    json!({
        "id": "chatcmpl-integrated",
        "object": "chat.completion",
        "created": 0,
        "model": "a-model",
        "system_fingerprint": null,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "logprobs": null,
            "finish_reason": "stop",
        }],
        "usage": {
            "prompt_tokens": received.len().div_ceil(4),
            "completion_tokens": content.len().div_ceil(4),
            "total_tokens": received.len().div_ceil(4) + content.len().div_ceil(4),
        },
    })
    .to_string()
}

fn serve(
    mut stream: TcpStream,
    served: &(Mutex<Served>, Condvar),
    answer: &Answer,
    hold: Duration,
) {
    let Some(body) = received(&mut stream) else {
        return;
    };
    let lock = || {
        served
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    {
        let mut state = lock();
        state.bodies.push(body.clone());
        state.current += 1;
        state.peak = state.peak.max(state.current);
    }
    std::thread::sleep(hold);
    let reply = match answer(&body) {
        Some(reply) => reply,
        None => {
            let mut state = lock();
            while !state.released {
                state = served
                    .1
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            drop(state);
            "released".to_string()
        }
    };
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{reply}",
            reply.len()
        )
        .as_bytes(),
    );
    let _ = stream.flush();
    lock().current -= 1;
}

fn received(stream: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 8192];
    let head = loop {
        if let Some(at) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        request.extend_from_slice(&chunk[..read]);
    };
    let length = String::from_utf8_lossy(&request[..head])
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while request.len() < head + length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..read]);
    }
    Some(String::from_utf8_lossy(&request[head..]).into_owned())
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
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(SinkState {
            hold: true,
            ..SinkState::default()
        }));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || sunk(stream, &shared));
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
}

fn sunk(mut stream: TcpStream, state: &Mutex<SinkState>) {
    let Some((path, body)) = sink_request(&mut stream) else {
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

fn sink_request(stream: &mut TcpStream) -> Option<(String, String)> {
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

struct World {
    dir: tempfile::TempDir,
    stub: PathBuf,
    checks: PathBuf,
    base: String,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join(STUB_MARK);
        std::fs::create_dir_all(stub.join(TRACKER)).unwrap();
        let checks = dir.path().join("logs").join("checks.log");
        std::fs::create_dir_all(checks.parent().unwrap()).unwrap();
        let mut world = World {
            dir,
            stub,
            checks,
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
                "echo checked >> '{}'\ngrep -q '\"answer\"' output.json\n{extra}",
                self.checks.display()
            ),
        )
        .unwrap();
        for sensor in SENSORS {
            std::fs::write(
                check.with_file_name(format!("sense-{sensor}.sh")),
                "grep -q '\"answer\"' output.json\n",
            )
            .unwrap();
        }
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

    fn links(&self) -> usize {
        std::fs::read_to_string(self.stub.join(TRACKER).join(TRACKER_LINKS))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn attempts(&self) -> usize {
        std::fs::read_to_string(self.stub.join(TRACKER).join(TRACKER_ATTEMPTS))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn hold_the_tracker(&self, held: bool) {
        let marker = self.stub.join(TRACKER).join(TRACKER_HOLD);
        match held {
            true => std::fs::write(marker, "").unwrap(),
            false => std::fs::remove_file(marker).unwrap(),
        }
    }

    fn remove_the_link(&self) {
        let _ = std::fs::remove_file(self.stub.join(TRACKER).join(TRACKER_LINKS));
    }

    fn checks(&self) -> usize {
        std::fs::read_to_string(&self.checks)
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn record_refs(&self) -> Vec<String> {
        git_output(
            &self.remote(),
            &[
                "for-each-ref",
                "--format=%(refname)",
                &format!("refs/fiddle/records/{RECORD_PREFIX}/"),
            ],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn record_at(&self, revision: &str) -> Value {
        let shown = std::process::Command::new("git")
            .args(["show", &format!("{revision}:record.json")])
            .current_dir(self.remote())
            .output()
            .unwrap();
        serde_json::from_slice(&shown.stdout).unwrap_or(Value::Null)
    }

    fn history(&self, record_ref: &str) -> Vec<Value> {
        let listed = git_output(
            &self.remote(),
            &["rev-list", "--first-parent", "--reverse", record_ref, "--"],
        );
        listed
            .lines()
            .map(|revision| self.record_at(revision))
            .collect()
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
}

struct Settings {
    lease: &'static str,
    budget: String,
    resources: &'static str,
    context: &'static str,
}

fn effect_settings() -> Settings {
    Settings {
        lease: EFFECT_LEASE,
        budget: "max_calls = 64\nmax_processed_tokens = 2000000\ndeadline = \"2h\"\n\
                 verification_calls = 8\n"
            .to_string(),
        resources: "model_requests = 3\ncommands = 2\nprovider_requests = 3\n",
        context: "max_prompt_tokens = 32000\nmax_result_bytes = 16384\nmax_repeated_queries = 3\n",
    }
}

fn checked_settings() -> Settings {
    Settings {
        lease: BUDGET_LEASE,
        budget: "max_calls = 2\nmax_processed_tokens = 1000000\ndeadline = \"2h\"\n\
                 verification_calls = 1\nverification_tokens = 10000\n"
            .to_string(),
        resources: "model_requests = 3\ncommands = 2\nprovider_requests = 3\n",
        context: "max_prompt_tokens = 32000\nmax_result_bytes = 16384\nmax_repeated_queries = 3\n",
    }
}

fn budget_settings() -> Settings {
    Settings {
        lease: BUDGET_LEASE,
        budget: format!(
            "max_calls = {METERED_CALLS}\nmax_processed_tokens = 1000000\ndeadline = \"2h\"\n\
             verification_calls = 1\nverification_tokens = 10000\n"
        ),
        resources: "model_requests = 3\ncommands = 2\nprovider_requests = 3\n",
        context: "max_prompt_tokens = 32000\nmax_result_bytes = 16384\nmax_repeated_queries = 3\n",
    }
}

fn survey_settings() -> Settings {
    Settings {
        lease: SURVEY_LEASE,
        budget: "max_calls = 16\nmax_processed_tokens = 1000000\ndeadline = \"2h\"\n\
                 verification_calls = 1\nverification_tokens = 100000\n"
            .to_string(),
        resources: "model_requests = 1\ncommands = 1\nprovider_requests = 2\n",
        context: "max_prompt_tokens = 64000\nmax_result_bytes = 16384\nmax_repeated_queries = 3\n\
                  reuse = \"reference\"\n",
    }
}

struct Endpoints<'a> {
    model: &'a Gateway,
    reviewer: &'a Gateway,
    provider: Option<&'a Gateway>,
    sink: Option<&'a Sink>,
    barrier: Option<&'a Path>,
}

struct Checkout {
    dir: tempfile::TempDir,
    config: PathBuf,
}

impl Checkout {
    fn fresh(world: &World, settings: &Settings) -> Checkout {
        Checkout::fresh_at(world, settings, &world.base)
    }

    fn fresh_at(world: &World, settings: &Settings, base: &str) -> Checkout {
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
                path(&world.remote()),
                path(&clone),
            ],
        );
        git(&clone, &["config", "maintenance.auto", "false"]);
        let config = dir.path().join("fiddle.toml");
        let document = format!(
            "[project]\nname = \"icecube\"\n\n[stub]\nroot = {stub}\n\n[report]\ndir = {report}\n\n\
             [factory]\nmode = \"observed\"\nrecord_prefix = \"{RECORD_PREFIX}\"\nlease = \"{lease}\"\n\
             isolation_profile = \"trusted-host\"\nagent_profile = \"current\"\n\n\
             [factory.budget]\n{budget}\n\
             [factory.provider]\nprotocol = \"chat-completions\"\nreports_usage = true\ncaps_output = true\n\n\
             [factory.resources]\n{resources}\n\
             [factory.context]\n{context}\n\
             [factory.record]\nrepository = {clone}\nremote = {remote:?}\n\n\
             [factory.acceptance]\nbase = \"{base}\"\n",
            stub = toml_string(&world.stub),
            report = toml_string(&dir.path().join(REPORT_MARK)),
            lease = settings.lease,
            budget = settings.budget,
            resources = settings.resources,
            context = settings.context,
            clone = toml_string(&clone),
            remote = world.remote().display().to_string(),
            base = base,
        );
        std::fs::write(&config, document).unwrap();
        Checkout { dir, config }
    }

    fn local_record_refs(&self) -> usize {
        git_output(
            &self.dir.path().join(CHECKOUT_MARK),
            &["for-each-ref", "--format=%(refname)", "refs/"],
        )
        .lines()
        .filter(|name| name.contains(RECORD_PREFIX))
        .count()
    }

    fn command(&self, args: &[&str], endpoints: &Endpoints<'_>) -> std::process::Command {
        let mut command = std::process::Command::new(capability_extension_binary());
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(support::TRANSCRIPT_SWITCH);
        command.env_remove(BARRIER);
        command.env_remove(SINK_URL);
        command.env_remove(PROVIDER_URL);
        command
            .args(args)
            .args(["--json", "--config", self.config.to_str().unwrap()])
            .env(TOKEN, SENTINEL)
            .env(MODEL_URL, endpoints.model.base_url())
            .env(REVIEWER_URL, endpoints.reviewer.base_url())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(provider) = endpoints.provider {
            command.env(PROVIDER_URL, provider.base_url());
        }
        if let Some(sink) = endpoints.sink {
            command.env(SINK_URL, sink.url());
        }
        if let Some(barrier) = endpoints.barrier {
            command.env(BARRIER, barrier);
        }
        command
    }

    fn spawn(
        self,
        capability: &str,
        reference: &str,
        input: &str,
        endpoints: &Endpoints<'_>,
    ) -> Worker {
        let args = [
            "run",
            reference,
            "--capability",
            capability,
            "--input",
            input,
        ];
        let child = self.command(&args, endpoints).spawn().unwrap();
        Worker {
            _checkout: self,
            child,
        }
    }

    fn launch(&self, args: &[&str], endpoints: &Endpoints<'_>) -> Launched {
        use std::os::unix::process::ExitStatusExt;
        let mut child = self.command(args, endpoints).spawn().unwrap();
        let drain = |stream: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut text = String::new();
                if let Some(mut stream) = stream {
                    let _ = stream.read_to_string(&mut text);
                }
                text
            })
        };
        let stdout = drain(
            child
                .stdout
                .take()
                .map(|out| Box::new(out) as Box<dyn Read + Send>),
        );
        let stderr = drain(
            child
                .stderr
                .take()
                .map(|err| Box::new(err) as Box<dyn Read + Send>),
        );
        let started = Instant::now();
        while started.elapsed() < PATIENCE && child.try_wait().unwrap().is_none() {
            std::thread::sleep(POLL);
        }
        let overdue = child.try_wait().unwrap().is_none();
        if overdue {
            let _ = child.kill();
        }
        let status = child.wait().unwrap();
        let mut stderr = stderr.join().unwrap_or_default();
        if overdue {
            stderr.push_str(&format!(
                "\nthe test stopped this process after {PATIENCE:?}, so its outcome is unknown"
            ));
        }
        Launched {
            code: status.code(),
            signal: status.signal(),
            stdout: stdout.join().unwrap_or_default(),
            stderr,
        }
    }
}

struct Worker {
    _checkout: Checkout,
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
        let _ = self.child.kill();
        self.finished()
    }

    fn ended(mut self) -> Launched {
        match self.alive() {
            true => self.killed(),
            false => self.finished(),
        }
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

    fn reason(&self) -> Value {
        self.payload()["suspension"]["reason"].clone()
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

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn brief() -> String {
    json!({ "text": "answer the brief" }).to_string()
}

fn survey() -> String {
    json!({ "items": SURVEY_ITEMS }).to_string()
}

fn said(content: &Value) -> String {
    content.to_string()
}

fn record_ref_of(world: &World, before: &[String]) -> Option<String> {
    world
        .record_refs()
        .into_iter()
        .find(|candidate| !before.contains(candidate))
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

fn claims(record: &Value) -> Value {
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

fn unexpired(record: &Value) -> bool {
    let now = now_ms();
    record["leases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|lease| lease["expires_at_ms"].as_u64())
        .any(|expiry| expiry >= now)
}

fn expired(world: &World, record_ref: &str) -> bool {
    let started = Instant::now();
    while started.elapsed() < PATIENCE {
        if !unexpired(&world.record_at(record_ref)) {
            return true;
        }
        std::thread::sleep(POLL);
    }
    false
}

fn reservations(record: &Value) -> BTreeMap<String, Value> {
    record["reservations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| Some((entry["id"].as_str()?.to_string(), entry.clone())))
        .collect()
}

fn accounts(record: &Value) -> BTreeMap<String, Value> {
    record["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| (entry["generation"].to_string(), entry.clone()))
        .collect()
}

fn budget_resets(history: &[Value]) -> Vec<Value> {
    let mut resets = Vec::new();
    for (at, pair) in history.windows(2).enumerate() {
        let (before, after) = (&pair[0], &pair[1]);
        let kept = reservations(after);
        for (id, entry) in reservations(before) {
            match kept.get(&id) {
                None => resets.push(json!({"revision": at + 1, "dropped_reservation": id})),
                Some(later)
                    if !entry["settlement"].is_null()
                        && later["settlement"] != entry["settlement"] =>
                {
                    resets.push(json!({"revision": at + 1, "resettled_reservation": id}))
                }
                Some(later) if later["allowance"] != entry["allowance"] => {
                    resets.push(json!({"revision": at + 1, "changed_allowance": id}))
                }
                Some(_) => {}
            }
        }
        let opened = accounts(after);
        for (generation, account) in accounts(before) {
            let Some(later) = opened.get(&generation) else {
                resets.push(json!({"revision": at + 1, "dropped_account": generation}));
                continue;
            };
            let earlier_amendments = account["amendments"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let later_amendments = later["amendments"].as_array().cloned().unwrap_or_default();
            if later["limits"] != account["limits"]
                || later_amendments.len() < earlier_amendments.len()
                || later_amendments[..earlier_amendments.len()] != earlier_amendments[..]
            {
                resets.push(json!({"revision": at + 1, "rewritten_account": generation}));
            }
        }
    }
    resets
}

fn releasing<'a>(
    model: &'a Gateway,
    reviewer: &'a Gateway,
    sink: &'a Sink,
    barrier: Option<&'a Path>,
) -> Endpoints<'a> {
    Endpoints {
        model,
        reviewer,
        provider: None,
        sink: Some(sink),
        barrier,
    }
}

fn effect_phase(world: &World) -> (Value, Vec<Launched>) {
    let model = Gateway::model(vec![Some("42")]);
    let reviewer = Gateway::model(vec![Some("satisfied")]);
    let sink = Sink::start();
    let endpoints = |barrier| releasing(&model, &reviewer, &sink, barrier);
    let calls = |world: &World| (model.received(), reviewer.received(), world.checks());
    let refs_before = world.record_refs();
    let checks_before = world.checks();

    let lost_barrier = world.barrier("lost", 2);
    let checkout = Checkout::fresh(world, &effect_settings());
    let fresh_before_lost = checkout.local_record_refs();
    let mut lost = checkout.spawn(
        RELEASE,
        RELEASE_REF,
        &brief(),
        &endpoints(Some(&lost_barrier)),
    );
    let started = Instant::now();
    let mut record_ref = None;
    let mut retained_record = Value::Null;
    while started.elapsed() < PATIENCE && lost.alive() {
        record_ref = record_ref.or_else(|| record_ref_of(world, &refs_before));
        if let Some(at) = record_ref.as_deref() {
            let record = world.record_at(at);
            if holds(&record, ACCEPTANCE_NODE) && arrivals(&lost_barrier) == 1 {
                retained_record = record;
                break;
            }
        }
        std::thread::sleep(POLL);
    }
    let held_before_claim =
        lost.alive() && arrivals(&lost_barrier) == 1 && !retained_record.is_null();
    let lost = lost.ended();
    let after_loss = calls(world);
    let record_ref = record_ref.unwrap_or_default();
    let retained = candidates(&retained_record["outputs"], IMPLEMENT_NODE);

    let race_barrier = world.barrier("race", 2);
    let racers = [
        Checkout::fresh(world, &effect_settings()),
        Checkout::fresh(world, &effect_settings()),
    ];
    let fresh_before_race: usize = racers.iter().map(Checkout::local_record_refs).sum();
    let mut workers = racers.map(|checkout| {
        checkout.spawn(
            RELEASE,
            RELEASE_REF,
            &brief(),
            &endpoints(Some(&race_barrier)),
        )
    });
    let started = Instant::now();
    while started.elapsed() < PATIENCE {
        let exited = workers
            .iter_mut()
            .map(Worker::alive)
            .filter(|alive| !alive)
            .count();
        if exited == 2 || (exited == 1 && !sink.publishes().is_empty()) {
            break;
        }
        std::thread::sleep(POLL);
    }
    let dispatched_at_kill = sink.publishes().len();
    let alive_at_kill = workers
        .iter_mut()
        .map(Worker::alive)
        .filter(|alive| *alive)
        .count();
    let at_kill = world.record_at(&record_ref);
    let mut raced = workers.map(Worker::ended);
    raced.sort_by_key(|launched| launched.code.is_some());
    let [dispatcher, loser] = raced;
    let after_race = calls(world);

    let superseded_before_recovery = expired(world, &record_ref);
    sink.held().hold = false;
    let recovery = Checkout::fresh(world, &effect_settings())
        .launch(&run_args(RELEASE, RELEASE_REF, &brief()), &endpoints(None));
    let after_recovery_record = world.record_at(&record_ref);
    let after_recovery = calls(world);

    sink.held().provable = true;
    let superseded_before_control = expired(world, &record_ref);
    let control = Checkout::fresh(world, &effect_settings())
        .launch(&run_args(RELEASE, RELEASE_REF, &brief()), &endpoints(None));
    let after_control_record = world.record_at(&record_ref);
    let after_control = calls(world);

    let publishes = sink.publishes();
    let redispatches = match dispatched_at_kill {
        1 => json!(publishes.len() - 1),
        other => json!(format!(
            "the race dispatched {other} times before the kill, so no delivery became unknown"
        )),
    };
    let recomputed = !retained.is_empty()
        && retained.iter().all(|(object, digest)| {
            let raw = std::process::Command::new("git")
                .args(["cat-file", "commit", object])
                .current_dir(world.remote())
                .output()
                .unwrap();
            raw.status.success()
                && digest_of_fields("artifact", &[b"candidate", &raw.stdout]) == *digest
        });
    let selected: Vec<Value> = retained
        .iter()
        .map(|(object, digest)| json!({"candidate": object, "digest": digest}))
        .collect();
    let published: Vec<Value> = publishes
        .iter()
        .map(|body| serde_json::from_str(body).unwrap_or(Value::Null))
        .collect();
    let payload_digest = publishes
        .first()
        .map(|body| digest_of_fields(PAYLOAD_DOMAIN, &[body.as_bytes()]));
    let claimed_payload = claims(&after_control_record)[0]["payload"].clone();
    let exact = retained.len() == 1
        && recomputed
        && published == selected
        && claimed_payload == json!(payload_digest)
        && candidates(&recovery.payload()["outputs"], IMPLEMENT_NODE) == retained
        && candidates(&control.payload()["outputs"], IMPLEMENT_NODE) == retained
        && candidates(&after_control_record["outputs"], IMPLEMENT_NODE) == retained;
    let since = |later: (usize, usize, usize), earlier: (usize, usize, usize)| json!({"model": later.0 - earlier.0, "reviews": later.1 - earlier.1, "checks": later.2 - earlier.2});
    let measured = json!({
        "record_ref": record_ref,
        "fresh_clone_record_refs": fresh_before_lost + fresh_before_race,
        "retained_exact": exact,
        "redispatches": redispatches,
        "dispatches": publishes.len(),
        "lost": {
            "signal": lost.signal,
            "held_before_claim": held_before_claim,
            "calls": since(after_loss, (0, 0, checks_before)),
        },
        "race": {
            "killed_after_dispatch": dispatched_at_kill == 1 && alive_at_kill == 1,
            "killed_signal": dispatcher.signal,
            "loser_exit": loser.code,
            "loser_named": loser.stderr.contains("fiddle::factory::admission_held"),
            "claims_at_kill": claims(&at_kill).as_array().map(|claims| claims
                .iter()
                .map(|claim| json!([claim["phase"], claim["receipt"]]))
                .collect::<Vec<_>>()),
            "calls": since(after_race, after_loss),
        },
        "recovery": {
            "superseded": superseded_before_recovery,
            "exit": recovery.code,
            "reason": recovery.reason(),
            "claim": recovery.payload()["effects"][0]["claim"],
            "node_is_the_sink": recovery.payload()["effects"][0]["node"] == SINK_NODE,
            "calls": since(after_recovery, after_race),
            "claims": claims(&after_recovery_record).as_array().map(|claims| claims
                .iter()
                .map(|claim| json!([claim["phase"], claim["receipt"]]))
                .collect::<Vec<_>>()),
        },
        "control": {
            "superseded": superseded_before_control,
            "exit": control.code,
            "outcome": control.payload()["outcome"],
            "claim": control.payload()["effects"][0]["claim"],
            "calls": since(after_control, after_recovery),
        },
    });
    (measured, vec![lost, dispatcher, loser, recovery, control])
}

fn run_args<'a>(capability: &'a str, reference: &'a str, input: &'a str) -> [&'a str; 6] {
    [
        "run",
        reference,
        "--capability",
        capability,
        "--input",
        input,
    ]
}

fn budget_phase(world: &World) -> (Value, Vec<Launched>) {
    let finished = said(&json!({"terminal": "finished", "payload": {"answer": "42"}}));
    let model = Gateway::model(vec![None, Some("working"), Some(&finished)]);
    let reviewer = Gateway::model(vec![Some("satisfied")]);
    let endpoints = Endpoints {
        model: &model,
        reviewer: &reviewer,
        provider: None,
        sink: None,
        barrier: None,
    };
    let paid = || model.received() + reviewer.received();
    let refs_before = world.record_refs();

    let mut holder = Checkout::fresh(world, &budget_settings()).spawn(
        METERED,
        METERED_REF,
        &brief(),
        &endpoints,
    );
    let started = Instant::now();
    while started.elapsed() < PATIENCE
        && holder.alive()
        && !(model.waiting() && model.received() == 1)
    {
        std::thread::sleep(POLL);
    }
    let record_ref = record_ref_of(world, &refs_before).unwrap_or_default();
    let holding = world.record_at(&record_ref);
    let held_in_flight = holder.alive() && model.waiting() && model.received() == 1;
    let unsettled_while_held = reservations(&holding)
        .values()
        .filter(|entry| entry["settlement"].is_null())
        .count();

    let contender = Checkout::fresh(world, &budget_settings())
        .launch(&run_args(METERED, METERED_REF, &brief()), &endpoints);
    let paid_under_contention = paid();
    let holder_alive_after_contention = holder.alive();
    let holder = holder.killed();
    let at_kill = world.record_at(&record_ref);

    let lease_expired = expired(world, &record_ref);
    let restarted = Checkout::fresh(world, &budget_settings())
        .launch(&run_args(METERED, METERED_REF, &brief()), &endpoints);
    let paid_after_restart = paid();

    let raised_calls = RAISED_CALLS.to_string();
    let raise = Checkout::fresh(world, &budget_settings()).launch(
        &[
            "budget",
            "raise",
            METERED_REF,
            "--capability",
            METERED,
            "--input",
            &brief(),
            "--operator",
            OPERATOR,
            "--reason",
            "the killed attempt's envelope is consumed",
            "--max-calls",
            &raised_calls,
            "--max-processed-tokens",
            "4000000",
        ],
        &endpoints,
    );
    let proceeded = Checkout::fresh(world, &budget_settings())
        .launch(&run_args(METERED, METERED_REF, &brief()), &endpoints);
    let paid_after_proceed = paid();
    let rerun = Checkout::fresh(world, &budget_settings())
        .launch(&run_args(METERED, METERED_REF, &brief()), &endpoints);
    let paid_after_rerun = paid();

    let before_link_removal = world.record_at(&record_ref);
    let links_before_removal = world.links();
    world.remove_the_link();
    let links_closed = world.links();
    let after_removal = Checkout::fresh(world, &budget_settings())
        .launch(&run_args(METERED, METERED_REF, &brief()), &endpoints);
    let paid_after_link_removal = paid();
    let after_link_removal = world.record_at(&record_ref);
    let kept = reservations(&after_link_removal);
    let same_account = accounts(&before_link_removal) == accounts(&after_link_removal)
        && accounts(&after_link_removal).len() == 1;
    let reservations_kept = reservations(&before_link_removal)
        .iter()
        .all(|(id, entry)| kept.get(id) == Some(entry));
    let same_generation = after_removal.payload()["identities"]["generation"]
        == proceeded.payload()["identities"]["generation"]
        && !proceeded.payload()["identities"]["generation"].is_null();

    let changed_rule = world.commit_rule("test -s output.json\n");
    let checks_before_rule = world.checks();
    let rechecked = Checkout::fresh_at(world, &budget_settings(), &changed_rule)
        .launch(&run_args(METERED, METERED_REF, &brief()), &endpoints);
    let paid_after_rule = paid();
    let checks_after_rule = world.checks();

    let final_record = world.record_at(&record_ref);
    let settled_unknown = reservations(&final_record)
        .values()
        .filter(|entry| entry["settlement"]["basis"] == "unknown")
        .count();
    let overspend = paid_after_rule.saturating_sub(RAISED_CALLS as usize);
    let usage = |run: &Launched| {
        let budget = &run.payload()["budget"];
        json!({
            "actual": budget["actual"]["calls"],
            "unknown": budget["unknown"]["calls"],
            "max_calls": budget["limits"]["max_calls"],
        })
    };
    let measured = json!({
        "record_ref": record_ref,
        "held_in_flight": held_in_flight,
        "unsettled_while_held": unsettled_while_held,
        "contender": {
            "exit": contender.code,
            "named": contender.stderr.contains("fiddle::factory::admission_held"),
            "paid_during_contention": paid_under_contention,
            "holder_still_admitted": holder_alive_after_contention,
        },
        "holder": {"signal": holder.signal},
        "unsettled_at_kill": reservations(&at_kill)
            .values()
            .filter(|entry| entry["settlement"].is_null())
            .count(),
        "restarted": {
            "lease_expired": lease_expired,
            "exit": restarted.code,
            "reason": restarted.reason(),
            "new_paid": paid_after_restart - paid_under_contention,
            "usage": usage(&restarted),
        },
        "raise": raise.code,
        "proceeded": {
            "exit": proceeded.code,
            "outcome": proceeded.payload()["outcome"],
            "new_paid": paid_after_proceed - paid_after_restart,
            "usage": usage(&proceeded),
        },
        "rerun": {
            "exit": rerun.code,
            "outcome": rerun.payload()["outcome"],
            "new_paid": paid_after_rerun - paid_after_proceed,
            "completion": rerun.payload()["completion"],
        },
        "rerun_after_link_removed": {
            "links": [links_before_removal, links_closed, world.links()],
            "exit": after_removal.code,
            "outcome": after_removal.payload()["outcome"],
            "new_paid": paid_after_link_removal - paid_after_rerun,
            "same_generation": same_generation,
            "same_account": same_account,
            "reservations_kept": reservations_kept,
        },
        "rule_changed": {
            "exit": rechecked.code,
            "reason": rechecked.reason(),
            "new_paid": paid_after_rule - paid_after_link_removal,
            "checks": checks_after_rule - checks_before_rule,
        },
        "paid_total": paid_after_rule,
        "overspend": overspend,
        "settled_unknown": settled_unknown,
    });
    (
        measured,
        vec![
            contender,
            holder,
            restarted,
            raise,
            proceeded,
            rerun,
            after_removal,
            rechecked,
        ],
    )
}

fn checked_phase(world: &World) -> (Value, Vec<Launched>) {
    let finished = said(&json!({"terminal": "finished", "payload": {"answer": "42"}}));
    let model = Gateway::model(vec![Some(&finished)]);
    let reviewer = Gateway::model(vec![]);
    let endpoints = Endpoints {
        model: &model,
        reviewer: &reviewer,
        provider: None,
        sink: None,
        barrier: None,
    };
    let paid = || model.received() + reviewer.received();
    let refs_before = world.record_refs();
    let checks_at_start = world.checks();
    let attempts_at_start = world.attempts();
    world.hold_the_tracker(true);
    let mut first = Checkout::fresh(world, &checked_settings()).spawn(
        CHECKED,
        CHECKED_REF,
        &brief(),
        &endpoints,
    );
    let started = Instant::now();
    let mut record_ref = None;
    let mut evaluated = false;
    while started.elapsed() < PATIENCE && first.alive() {
        record_ref = record_ref.or_else(|| record_ref_of(world, &refs_before));
        evaluated = record_ref
            .as_deref()
            .is_some_and(|at| holds(&world.record_at(at), CHECKED_ACCEPTANCE));
        if evaluated && world.attempts() > attempts_at_start {
            break;
        }
        std::thread::sleep(POLL);
    }
    let held_in_tail = first.alive() && evaluated && world.attempts() > attempts_at_start;
    let killed = first.killed();
    world.hold_the_tracker(false);
    let record_ref = record_ref.unwrap_or_default();
    let paid_before_kill = paid();
    let checks_before_kill = world.checks() - checks_at_start;
    let links_at_kill = world.links();

    let lease_expired = expired(world, &record_ref);
    let checks_before_resume = world.checks();
    let resumed = Checkout::fresh(world, &checked_settings())
        .launch(&run_args(CHECKED, CHECKED_REF, &brief()), &endpoints);
    let after_resume = world.record_at(&record_ref);
    let implementation_spent = reservations(&after_resume)
        .values()
        .filter(|entry| entry["purpose"] == "implementation")
        .all(|entry| !entry["settlement"].is_null());
    let resumed_payload = resumed.payload();
    let paid_after_resume = paid();
    let checks_after_resume = world.checks();
    let links_after_resume = world.links();

    let changed = world.commit_rule("test -s output.json\ntrue\n");
    let checks_before_rule = world.checks();
    let paid_before_rule = paid();
    let rechecked = Checkout::fresh_at(world, &checked_settings(), &changed)
        .launch(&run_args(CHECKED, CHECKED_REF, &brief()), &endpoints);

    let measured = json!({
        "record_ref": record_ref,
        "held_in_tail": held_in_tail,
        "first": {
            "signal": killed.signal,
            "paid": paid_before_kill,
            "checks": checks_before_kill,
        },
        "resumed": {
            "lease_expired": lease_expired,
            "implementation_spent": implementation_spent,
            "exit": resumed.code,
            "outcome": resumed_payload["outcome"],
            "executed": resumed_payload["executed"],
            "evaluation": resumed_payload["evaluation"],
            "effects": resumed_payload["effects"],
            "new_paid": paid_after_resume - paid_before_kill,
            "checks": checks_after_resume - checks_before_resume,
            "links_added": links_after_resume.saturating_sub(links_at_kill),
        },
        "rule_changed": {
            "exit": rechecked.code,
            "reason": rechecked.reason(),
            "new_paid": paid() - paid_before_rule,
            "checks": world.checks() - checks_before_rule,
        },
    });
    (measured, vec![killed, resumed, rechecked])
}

fn accepted_slots(record: &Value) -> BTreeMap<String, Value> {
    record["slots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|slot| slot["outcome"]["accepted"].is_object())
        .map(|slot| (slot["key"]["node"].to_string(), slot["outcome"].clone()))
        .collect()
}

fn probe_outputs(record: &Value) -> BTreeMap<String, Value> {
    record["outputs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|output| {
            output["key"]["node"]
                .as_str()
                .is_some_and(|node| node.starts_with("probes/"))
        })
        .map(|output| {
            (
                output["key"]["node"].to_string(),
                output["artifacts"].clone(),
            )
        })
        .collect()
}

fn fan_out_phase(world: &World) -> (Value, Vec<Launched>) {
    let model = Gateway::model(vec![]);
    let reviewer = Gateway::model(vec![Some("satisfied"); 4]);
    let provider = Gateway::provider();
    let endpoints = Endpoints {
        model: &model,
        reviewer: &reviewer,
        provider: Some(&provider),
        sink: None,
        barrier: None,
    };
    let refs_before = world.record_refs();
    let mut first =
        Checkout::fresh(world, &survey_settings()).spawn(SURVEY, SURVEY_REF, &survey(), &endpoints);
    let started = Instant::now();
    let mut record_ref = None;
    while started.elapsed() < PATIENCE && first.alive() {
        record_ref = record_ref.or_else(|| record_ref_of(world, &refs_before));
        if let Some(at) = record_ref.as_deref() {
            if accepted_slots(&world.record_at(at)).len() == 3
                && provider.bodies().iter().any(|body| body == HELD_ITEM)
            {
                break;
            }
        }
        std::thread::sleep(POLL);
    }
    let alive_at_kill = first.alive();
    let killed = first.killed();
    let record_ref = record_ref.unwrap_or_default();
    let at_kill = world.record_at(&record_ref);
    let slots_at_kill = accepted_slots(&at_kill);
    let outputs_at_kill = probe_outputs(&at_kill);
    let probes_before_restart = provider.received();

    let lease_expired = expired(world, &record_ref);
    let exhausted = Checkout::fresh(world, &survey_settings())
        .launch(&run_args(SURVEY, SURVEY_REF, &survey()), &endpoints);
    let probes_while_exhausted = provider.received() - probes_before_restart;
    let raise = Checkout::fresh(world, &survey_settings()).launch(
        &[
            "budget",
            "raise",
            SURVEY_REF,
            "--capability",
            SURVEY,
            "--input",
            &survey(),
            "--operator",
            OPERATOR,
            "--reason",
            "the killed run's envelope is charged in full",
            "--max-calls",
            "40",
            "--max-processed-tokens",
            "4000000",
        ],
        &endpoints,
    );
    provider.release();
    let restarted = Checkout::fresh(world, &survey_settings())
        .launch(&run_args(SURVEY, SURVEY_REF, &survey()), &endpoints);
    let after = world.record_at(&record_ref);
    let restarted_probes: Vec<String> = provider.bodies()[probes_before_restart..].to_vec();
    let slots = restarted.payload()["scheduling"]["fan_outs"][0]["slots"].clone();
    let count = |admitted: bool| {
        slots
            .as_array()
            .into_iter()
            .flatten()
            .filter(|slot| slot["outcome"] == "accepted" && slot["admitted"] == admitted)
            .count()
    };
    let slots_after = accepted_slots(&after);
    let outputs_after = probe_outputs(&after);
    let siblings_retained_exactly = slots_at_kill.len() == 3
        && restarted_probes == vec![HELD_ITEM.to_string()]
        && count(false) == 3
        && outputs_at_kill.len() == 3
        && slots_at_kill
            .iter()
            .all(|(node, outcome)| slots_after.get(node) == Some(outcome))
        && outputs_at_kill
            .iter()
            .all(|(node, artifacts)| outputs_after.get(node) == Some(artifacts));
    let measured = json!({
        "record_ref": record_ref,
        "alive_at_kill": alive_at_kill,
        "lease_expired": lease_expired,
        "accepted_at_kill": slots_at_kill.len(),
        "siblings_retained_exactly": siblings_retained_exactly,
        "exhausted": {
            "exit": exhausted.code,
            "reason": exhausted.reason(),
            "probes": probes_while_exhausted,
        },
        "raise": raise.code,
        "restarted": {
            "exit": restarted.code,
            "outcome": restarted.payload()["outcome"],
            "probes": restarted_probes,
            "retained": count(false),
            "ran": count(true),
            "accepted_after": slots_after.len(),
        },
        "peak_provider_requests": provider.peak(),
        "provider_limit": SURVEY_LIMIT,
        "paid": model.received() + reviewer.received(),
        "budget_respected": within_account(&after),
    });
    let (overreach, refused) = overreach_phase(world);
    let mut measured = measured;
    measured["overreach"] = overreach;
    (measured, vec![killed, exhausted, raise, restarted, refused])
}

fn within_account(record: &Value) -> Value {
    let Some(account) = record["accounts"]
        .as_array()
        .and_then(|accounts| accounts.first())
    else {
        return json!("the record holds no account");
    };
    let limit = account["amendments"]
        .as_array()
        .and_then(|amendments| amendments.last())
        .map_or(&account["limits"], |amendment| &amendment["limits"])["max_calls"]
        .as_u64();
    let charged: u64 = reservations(record)
        .values()
        .filter_map(|entry| {
            match entry["settlement"].is_null() {
                true => &entry["allowance"]["calls"],
                false => &entry["settlement"]["charged"]["calls"],
            }
            .as_u64()
        })
        .sum();
    match limit {
        Some(limit) => json!(charged <= limit),
        None => json!("the account holds no call limit"),
    }
}

fn overreach_phase(world: &World) -> (Value, Launched) {
    let model = Gateway::model(vec![]);
    let reviewer = Gateway::model(vec![Some("satisfied")]);
    let provider = Gateway::provider();
    let endpoints = Endpoints {
        model: &model,
        reviewer: &reviewer,
        provider: Some(&provider),
        sink: None,
        barrier: None,
    };
    let refused = Checkout::fresh(world, &survey_settings())
        .launch(&run_args(OVERREACH, OVERREACH_REF, &survey()), &endpoints);
    let measured = json!({
        "exit": refused.code,
        "named": refused.stderr.contains(AUTHORITY_REFUSAL),
        "probes": provider.received(),
        "paid": model.received() + reviewer.received(),
    });
    (measured, refused)
}

fn legacy_control() -> Value {
    let scenario = Scenario::new();
    scenario.write_work_item(LEGACY_WORK, "open");
    let inspected = scenario.inspect_json(LEGACY_REF);
    let first = scenario.run_json(LEGACY_REF, 0);
    let first_bundle = scenario.read_bundle(&first);
    let state_after_first = scenario.stub_snapshot();
    let second = scenario.run_json(LEGACY_REF, 0);
    let second_bundle = scenario.read_bundle(&second);
    let executed = |bundle: &Value| {
        bundle["capability_executions"]
            .as_array()
            .map(|runs| {
                runs.iter()
                    .map(|run| run["capability_id"].clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let satisfied = scenario.inspect_json(LEGACY_REF);
    json!({
        "inspect_schema": inspected["schema"],
        "run_schema": first["schema"],
        "first_executed": executed(&first_bundle),
        "second_executed": executed(&second_bundle),
        "second_outcome": second_bundle["outcome"],
        "state_unchanged_by_second": scenario.stub_snapshot() == state_after_first,
        "markers": scenario.change_files(LEGACY_WORK).len(),
        "satisfied": satisfied["assessment"]["satisfied"].is_object(),
        "factory_fields": first.get("record").is_some() || first.get("budget").is_some(),
    })
}

fn live_gate() -> Value {
    let evidence = tempfile::tempdir().unwrap();
    let script = support::repository_root()
        .join("scripts")
        .join("verify-factory-observed.sh");
    if !script.is_file() {
        return json!({
            "counted_as_pass": format!(
                "{} does not exist, so no live outcome was measured",
                script.display()
            ),
        });
    }
    let mut command = std::process::Command::new("bash");
    for name in CREDENTIAL_VARS.iter().chain(LIVE_VARIABLES.iter()) {
        command.env_remove(name);
    }
    command.env_remove(support::TRANSCRIPT_SWITCH);
    let out = command
        .arg(&script)
        .args(["--require-live", "--only", "live", "--evidence"])
        .arg(evidence.path())
        .current_dir(support::repository_root())
        .output()
        .unwrap();
    let launched = Launched::from(out);
    let recorded: Value = std::fs::read(evidence.path().join("evidence.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    let lanes: BTreeMap<String, Value> = recorded["lanes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|lane| Some((lane["name"].as_str()?.to_string(), lane.clone())))
        .collect();
    let live: Vec<Value> = LIVE_LANES
        .iter()
        .map(|name| {
            let lane = lanes.get(*name).cloned().unwrap_or(Value::Null);
            json!({
                "name": name,
                "status": lane["status"],
                "reason_given": lane["reason"].as_str().is_some_and(|reason| !reason.is_empty()),
                "outcome_retained": lane["log"].as_str().is_some_and(|log| evidence.path().join(log).is_file()),
            })
        })
        .collect();
    let verdict_line = launched
        .stdout
        .lines()
        .rev()
        .find(|line| line.starts_with("VERIFY: "))
        .map(str::to_string);
    let recorded_any = !recorded.is_null();
    let counted_as_pass = launched.code == Some(0)
        || recorded["verdict"] == "pass"
        || verdict_line
            .as_deref()
            .is_some_and(|line| line.starts_with("VERIFY: PASS"))
        || live.iter().any(|lane| lane["status"] == "pass");
    json!({
        "exit": launched.code,
        "verdict": recorded["verdict"],
        "verdict_line": verdict_line,
        "evidence_recorded": recorded_any,
        "revisions": recorded["revisions"].as_object().map(|revisions| revisions.keys().cloned().collect::<Vec<_>>()),
        "live": live,
        "counted_as_pass": match recorded_any {
            true => json!(counted_as_pass),
            false => json!("the entry point retained no evidence, so its outcome is unknown"),
        },
        "leaked": launched.stdout.contains(SENTINEL) || launched.stderr.contains(SENTINEL),
        "stdout": launched.stdout,
        "stderr": launched.stderr,
    })
}

fn exercise(input: Value) -> Value {
    assert_eq!(
        input,
        json!({"fresh_process":true,"races":true,"legacy_regression":true,"real_live_required":true})
    );
    let world = World::new();
    let mut launched: Vec<Launched> = Vec::new();

    let (effect, runs) = effect_phase(&world);
    launched.extend(runs);
    let (budget, runs) = budget_phase(&world);
    launched.extend(runs);
    let (fan_out, runs) = fan_out_phase(&world);
    launched.extend(runs);
    let (checked, runs) = checked_phase(&world);
    launched.extend(runs);
    let legacy = legacy_control();
    let live = live_gate();

    let resets: Vec<Value> = world
        .record_refs()
        .iter()
        .flat_map(|record_ref| {
            budget_resets(&world.history(record_ref))
                .into_iter()
                .map(move |reset| json!({"record": record_ref, "reset": reset}))
        })
        .collect();
    let restart_charged = budget["restarted"]["new_paid"].as_u64().unwrap_or(u64::MAX);
    let generation_budget_resets = resets.len() as u64
        + budget["overspend"].as_u64().unwrap_or(1)
        + u64::from(restart_charged > 0)
        + u64::from(fan_out["exhausted"]["probes"] != json!(0))
        + u64::from(budget["rerun_after_link_removed"]["same_generation"] != true)
        + u64::from(budget["rerun_after_link_removed"]["same_account"] != true)
        + u64::from(budget["rerun_after_link_removed"]["reservations_kept"] != true)
        + u64::from(budget["rerun_after_link_removed"]["new_paid"] != json!(0))
        + u64::from(checked["resumed"]["new_paid"] != json!(0))
        + u64::from(checked["rule_changed"]["new_paid"] != json!(0));

    let legacy_regression_passes = legacy["inspect_schema"] == "fiddle.inspect.v0"
        && legacy["run_schema"] == "fiddle.run.v0"
        && legacy["first_executed"] == json!(["stub_mark"])
        && legacy["second_executed"] == json!([])
        && legacy["second_outcome"] == "completed"
        && legacy["state_unchanged_by_second"] == true
        && legacy["markers"] == 1
        && legacy["satisfied"] == true
        && legacy["factory_fields"] == false;

    json!({
        "retained_candidates_exact": effect["retained_exact"] == true
            && fan_out["siblings_retained_exactly"] == true,
        "unknown_effect_redispatches": effect["redispatches"],
        "generation_budget_resets": generation_budget_resets,
        "legacy_regression_passes": legacy_regression_passes,
        "unperformed_live_counted_as_pass": live["counted_as_pass"],
        "effect": effect,
        "budget": budget,
        "fan_out": fan_out,
        "checked": checked,
        "resets": resets,
        "legacy": legacy,
        "live": live,
        "marks_printed": launched.iter().any(Launched::leaked),
        "remote_objects_leak": world.objects_leak(),
        "launched": launched.iter().map(Launched::summary).collect::<Vec<_>>(),
    })
}

fn projected(measured: &Value) -> Value {
    let effect = &measured["effect"];
    let budget = &measured["budget"];
    let fan_out = &measured["fan_out"];
    json!({
        "effect": {
            "dispatches": effect["dispatches"],
            "fresh_clone_record_refs": effect["fresh_clone_record_refs"],
            "lost": [effect["lost"]["signal"], effect["lost"]["held_before_claim"]],
            "race": [
                effect["race"]["killed_after_dispatch"],
                effect["race"]["loser_exit"],
                effect["race"]["loser_named"],
                effect["race"]["claims_at_kill"],
            ],
            "recovery": [
                effect["recovery"]["exit"],
                effect["recovery"]["reason"],
                effect["recovery"]["claim"],
                effect["recovery"]["node_is_the_sink"],
            ],
            "control": [effect["control"]["exit"], effect["control"]["claim"]],
            "calls_after_loss": [
                effect["race"]["calls"],
                effect["recovery"]["calls"],
                effect["control"]["calls"],
            ],
        },
        "budget": {
            "contention": [
                budget["held_in_flight"],
                budget["contender"]["exit"],
                budget["contender"]["named"],
                budget["contender"]["paid_during_contention"],
                budget["contender"]["holder_still_admitted"],
            ],
            "restarted": [
                budget["restarted"]["lease_expired"],
                budget["restarted"]["exit"],
                budget["restarted"]["reason"],
                budget["restarted"]["new_paid"],
            ],
            "proceeded": [budget["proceeded"]["exit"], budget["proceeded"]["new_paid"]],
            "rerun": [
                budget["rerun"]["exit"],
                budget["rerun"]["outcome"],
                budget["rerun"]["new_paid"],
            ],
            "rerun_after_link_removed": {
                "link_removed": budget["rerun_after_link_removed"]["links"][0] == json!(1)
                    && budget["rerun_after_link_removed"]["links"][1] == json!(0),
                "exit": budget["rerun_after_link_removed"]["exit"],
                "outcome": budget["rerun_after_link_removed"]["outcome"],
                "new_paid": budget["rerun_after_link_removed"]["new_paid"],
                "same_generation": budget["rerun_after_link_removed"]["same_generation"],
                "same_account": budget["rerun_after_link_removed"]["same_account"],
                "reservations_kept": budget["rerun_after_link_removed"]["reservations_kept"],
            },
            "rule_changed": budget["rule_changed"],
            "settled_unknown": budget["settled_unknown"],
        },
        "fan_out": {
            "killed": [fan_out["alive_at_kill"], fan_out["accepted_at_kill"]],
            "exhausted": [fan_out["exhausted"]["exit"], fan_out["exhausted"]["probes"]],
            "restarted": [
                fan_out["restarted"]["exit"],
                fan_out["restarted"]["probes"],
                fan_out["restarted"]["retained"],
                fan_out["restarted"]["ran"],
            ],
            "peak_is_the_limit": fan_out["peak_provider_requests"] == json!(SURVEY_LIMIT)
                && SURVEY_LIMIT > 1
                && SURVEY_LIMIT < SURVEY_ITEMS.len() as u64,
            "paid": fan_out["paid"],
            "budget_respected": fan_out["budget_respected"],
            "overreach": fan_out["overreach"],
        },
        "checked": {
            "held_in_tail": measured["checked"]["held_in_tail"],
            "first": measured["checked"]["first"],
            "resumed": [
                measured["checked"]["resumed"]["lease_expired"],
                measured["checked"]["resumed"]["implementation_spent"],
                measured["checked"]["resumed"]["exit"],
                measured["checked"]["resumed"]["outcome"],
                measured["checked"]["resumed"]["executed"],
                measured["checked"]["resumed"]["evaluation"],
                measured["checked"]["resumed"]["effects"],
                measured["checked"]["resumed"]["links_added"],
                measured["checked"]["resumed"]["new_paid"],
                measured["checked"]["resumed"]["checks"],
            ],
            "rule_changed": measured["checked"]["rule_changed"],
        },
        "marks_printed": measured["marks_printed"],
        "remote_objects_leak": measured["remote_objects_leak"],
        "live_leaked": measured["live"]["leaked"],
    })
}

fn expected_projection() -> Value {
    let unresolved = json!({"dispatched": false, "phase": "unknown", "receipt": null});
    let committed = json!({"dispatched": false, "phase": "committed", "receipt": "sink-receipt-1"});
    let none = json!({"model": 0, "reviews": 0, "checks": 0});
    json!({
        "effect": {
            "dispatches": 1,
            "fresh_clone_record_refs": 0,
            "lost": [9, true],
            "race": [true, 11, true, [["applying", null]]],
            "recovery": [10, "unresolved_effect", unresolved, true],
            "control": [0, committed],
            "calls_after_loss": [none, none, none],
        },
        "budget": {
            "contention": [true, 11, true, 1, true],
            "restarted": [true, 10, "budget_exhausted", 0],
            "proceeded": [0, 3],
            "rerun": [0, "retained", 0],
            "rerun_after_link_removed": {
                "link_removed": true,
                "exit": 0,
                "outcome": "retained",
                "new_paid": 0,
                "same_generation": true,
                "same_account": true,
                "reservations_kept": true,
            },
            "rule_changed": {"exit": 10, "reason": "budget_exhausted", "new_paid": 0, "checks": 0},
            "settled_unknown": 1,
        },
        "fan_out": {
            "killed": [true, 3],
            "exhausted": [10, 0],
            "restarted": [0, [HELD_ITEM], 3, 1],
            "peak_is_the_limit": true,
            "paid": 1,
            "budget_respected": true,
            "overreach": {"exit": 20, "named": true, "probes": 0, "paid": 0},
        },
        "checked": {
            "held_in_tail": true,
            "first": {"signal": 9, "paid": 1, "checks": 1},
            "resumed": [
                true,
                true,
                0,
                "retained",
                [],
                {"node": CHECKED_ACCEPTANCE, "reused": true},
                [{"node": "develop/tracker-link", "reused": false}],
                1,
                0,
                0,
            ],
            "rule_changed": {"exit": 10, "reason": "budget_exhausted", "new_paid": 0, "checks": 0},
        },
        "marks_printed": false,
        "remote_objects_leak": false,
        "live_leaked": false,
    })
}

#[test]
fn run_integrated_restart_races_and_required_live_acceptance() {
    let measured = exercise(
        json!({"fresh_process":true,"races":true,"legacy_regression":true,"real_live_required":true}),
    );
    eprintln!("measured: {measured:#}");
    assert_eq!(
        measured["retained_candidates_exact"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["unknown_effect_redispatches"],
        json!(0),
        "{measured:#}"
    );
    assert_eq!(
        measured["generation_budget_resets"],
        json!(0),
        "{measured:#}"
    );
    assert_eq!(
        measured["legacy_regression_passes"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["unperformed_live_counted_as_pass"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(projected(&measured), expected_projection(), "{measured:#}");
}
