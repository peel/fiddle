mod support;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use support::{capability_extension_binary, git, toml_string};

const LOOKUP: &str = "fixture.lookup";
const SURVEY: &str = "fixture.survey";
const RECORD_PREFIX: &str = "fiddle/meta";
const ORACLE_CHECK: &str = "tests/acceptance/check.sh";
const TRACKER: &str = "tracker";
const TRACKER_LINKS: &str = "links";
const TRACKER_DOWN: &str = "down";

const MODEL_URL: &str = "CAPABILITY_EXTENSION_MODEL";
const REVIEWER_URL: &str = "CAPABILITY_EXTENSION_REVIEWER";
const PROVIDER_URL: &str = "CAPABILITY_EXTENSION_PROVIDER";
const TOKEN: &str = "CAPABILITY_EXTENSION_TOKEN";

const LIBRARY: &str = "src/library.rs";
const NOTES: &str = "src/notes.md";
const BRIEF: &str = "name the number the library returns";
const HELD_ITEM: &str = "hold";
const PROBE_HOLD: Duration = Duration::from_millis(300);
const PATIENCE: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_millis(50);
const SHORT_LEASE: &str = "20s";
const LONG_LEASE: &str = "5m";
const MAX_REPEATED_QUERIES: u64 = 3;

const SENTINEL: &str = "sk-sentinel-scheduling-cost-must-never-be-printed-61d0";
const REMOTE_MARK: &str = "remote-mark-scheduling-cost-2b7e";
const CHECKOUT_MARK: &str = "checkout-mark-scheduling-cost-a3c9";
const REPORT_MARK: &str = "report-mark-scheduling-cost-5f14";
const STUB_MARK: &str = "stub-mark-scheduling-cost-0d82";
const MARKS: [&str; 5] = [SENTINEL, REMOTE_MARK, CHECKOUT_MARK, REPORT_MARK, STUB_MARK];

const ARMS: [&str; 2] = ["reference", "resend"];

#[derive(Clone, Copy)]
enum Workload {
    Repeated,
    Distinct,
    Stuck,
}

impl Workload {
    fn name(self) -> &'static str {
        match self {
            Workload::Repeated => "repeated",
            Workload::Distinct => "distinct",
            Workload::Stuck => "stuck",
        }
    }

    fn script(self) -> Vec<String> {
        let read = |path: &str| format!("read {path}");
        let finished = json!({"terminal": "finished", "payload": {"answer": "42"}}).to_string();
        match self {
            Workload::Repeated => vec![read(LIBRARY), read(LIBRARY), finished],
            Workload::Distinct => vec![read(LIBRARY), read(NOTES), finished],
            Workload::Stuck => (0..8).map(|_| read(LIBRARY)).collect(),
        }
    }
}

fn completion(content: &str, received: &str) -> String {
    json!({
        "id": "chatcmpl-scripted",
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

#[derive(Default)]
struct Served {
    bodies: Vec<String>,
    tokens: u64,
    current: usize,
    peak: usize,
    released: bool,
}

#[derive(Clone)]
struct Stub {
    port: u16,
    served: Arc<(Mutex<Served>, Condvar)>,
}

type Answer = Arc<dyn Fn(&str) -> String + Send + Sync>;

impl Stub {
    fn start(answer: Answer, hold: Duration) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served: Arc<(Mutex<Served>, Condvar)> = Arc::default();
        let shared = served.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = shared.clone();
                let answer = answer.clone();
                std::thread::spawn(move || serve(stream, &shared, &answer, hold));
            }
        });
        Stub { port, served }
    }

    fn model(script: Vec<String>) -> Stub {
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        Stub::start(
            Arc::new(move |received| {
                let next = script.lock().unwrap().pop_front();
                completion(next.as_deref().unwrap_or("the script is spent"), received)
            }),
            Duration::ZERO,
        )
    }

    fn provider() -> Stub {
        Stub::start(
            Arc::new(|received| format!("seen {}", received.trim())),
            PROBE_HOLD,
        )
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn bodies(&self) -> Vec<String> {
        self.served.0.lock().unwrap().bodies.clone()
    }

    fn served(&self) -> usize {
        self.bodies().len()
    }

    fn tokens(&self) -> u64 {
        self.served.0.lock().unwrap().tokens
    }

    fn peak(&self) -> usize {
        self.served.0.lock().unwrap().peak
    }

    fn release(&self) {
        self.served.0.lock().unwrap().released = true;
        self.served.1.notify_all();
    }

    fn waiting_on_hold(&self) -> bool {
        let served = self.served.0.lock().unwrap();
        served.bodies.iter().any(|body| body == HELD_ITEM) && !served.released
    }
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
    {
        let mut state = served.0.lock().unwrap();
        state.bodies.push(body.clone());
        state.current += 1;
        state.peak = state.peak.max(state.current);
    }
    std::thread::sleep(hold);
    if body == HELD_ITEM {
        let mut state = served.0.lock().unwrap();
        while !state.released {
            state = served.1.wait(state).unwrap();
        }
    }
    let reply = answer(&body);
    let usage = serde_json::from_str::<Value>(&reply)
        .ok()
        .and_then(|sent| sent["usage"]["total_tokens"].as_u64())
        .unwrap_or(0);
    served.0.lock().unwrap().tokens += usage;
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{reply}",
            reply.len()
        )
        .as_bytes(),
    );
    let _ = stream.flush();
    served.0.lock().unwrap().current -= 1;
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

struct Gateways {
    model: Stub,
    reviewer: Stub,
    provider: Stub,
}

impl Gateways {
    fn of(script: Vec<String>) -> Gateways {
        Gateways {
            model: Stub::model(script),
            reviewer: Stub::model((0..4).map(|_| "satisfied".to_string()).collect()),
            provider: Stub::provider(),
        }
    }

    fn paid(&self) -> usize {
        self.model.served() + self.reviewer.served()
    }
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
        world.base = world.commit_rule();
        world
    }

    fn remote(&self) -> PathBuf {
        self.dir.path().join(format!("{REMOTE_MARK}.git"))
    }

    fn commit_rule(&self) -> String {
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
                "echo checked >> '{}'\ngrep -q '\"answer\"' output.json\n",
                self.checks.display()
            ),
        )
        .unwrap();
        for sensor in ["draft-check", "style-check"] {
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

    fn checks(&self) -> usize {
        std::fs::read_to_string(&self.checks)
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn links(&self) -> usize {
        std::fs::read_to_string(self.stub.join(TRACKER).join(TRACKER_LINKS))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn tracker_down(&self, down: bool) {
        let marker = self.stub.join(TRACKER).join(TRACKER_DOWN);
        match down {
            true => std::fs::write(marker, "").unwrap(),
            false => std::fs::remove_file(marker).unwrap(),
        }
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

    fn record(&self, record_ref: &str) -> Value {
        let shown = std::process::Command::new("git")
            .args(["show", &format!("{record_ref}:record.json")])
            .current_dir(self.remote())
            .output()
            .unwrap();
        serde_json::from_slice(&shown.stdout).unwrap_or(Value::Null)
    }
}

struct Settings<'a> {
    base: &'a str,
    profile: &'a str,
    reuse: &'a str,
    provider_requests: u64,
    lease: &'a str,
}

struct Checkout {
    _dir: tempfile::TempDir,
    config: PathBuf,
}

impl Checkout {
    fn of(world: &World, settings: &Settings<'_>) -> Checkout {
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
             isolation_profile = \"trusted-host\"\nagent_profile = \"{profile}\"\n\n\
             [factory.budget]\nmax_calls = 16\nmax_processed_tokens = 1000000\n\
             deadline = \"2h\"\nverification_calls = 1\nverification_tokens = 100000\n\n\
             [factory.provider]\nprotocol = \"chat-completions\"\nreports_usage = true\ncaps_output = true\n\n\
             [factory.resources]\nmodel_requests = 1\ncommands = 1\nprovider_requests = {provider}\n\n\
             [factory.context]\nmax_prompt_tokens = 64000\nmax_result_bytes = 16384\n\
             max_repeated_queries = {MAX_REPEATED_QUERIES}\nreuse = \"{reuse}\"\n\n\
             [factory.record]\nrepository = {clone}\nremote = {remote:?}\n\n\
             [factory.acceptance]\nbase = \"{base}\"\n",
            stub = toml_string(&world.stub),
            report = toml_string(&dir.path().join(REPORT_MARK)),
            lease = settings.lease,
            profile = settings.profile,
            provider = settings.provider_requests,
            reuse = settings.reuse,
            clone = toml_string(&clone),
            remote = world.remote().display().to_string(),
            base = settings.base,
        );
        std::fs::write(&config, document).unwrap();
        Checkout { _dir: dir, config }
    }

    fn command(&self, args: &[&str], gateways: &Gateways) -> std::process::Command {
        let mut command = std::process::Command::new(capability_extension_binary());
        for name in support::CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(support::TRANSCRIPT_SWITCH);
        command
            .args(args)
            .args(["--json", "--config", self.config.to_str().unwrap()])
            .env(TOKEN, SENTINEL)
            .env(MODEL_URL, gateways.model.base_url())
            .env(REVIEWER_URL, gateways.reviewer.base_url())
            .env(PROVIDER_URL, gateways.provider.base_url());
        command
    }

    fn launch(
        &self,
        verb: &str,
        capability: &str,
        reference: &str,
        input: &str,
        gateways: &Gateways,
    ) -> Launched {
        let args = [
            verb,
            reference,
            "--capability",
            capability,
            "--input",
            input,
        ];
        Launched::from(self.command(&args, gateways).output().unwrap())
    }

    fn spawn(&self, capability: &str, reference: &str, input: &str, gateways: &Gateways) -> Child {
        let args = [
            "run",
            reference,
            "--capability",
            capability,
            "--input",
            input,
        ];
        self.command(&args, gateways)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
}

struct Launched {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl From<std::process::Output> for Launched {
    fn from(out: std::process::Output) -> Launched {
        Launched {
            code: out.status.code(),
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
        json!({"exit": self.code, "stdout": self.stdout, "stderr": self.stderr})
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

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn brief() -> String {
    json!({ "text": BRIEF }).to_string()
}

fn survey(items: &[&str]) -> String {
    json!({ "items": items }).to_string()
}

fn settings<'a>(world: &'a World, profile: &'a str, reuse: &'a str) -> Settings<'a> {
    Settings {
        base: &world.base,
        profile,
        reuse,
        provider_requests: 2,
        lease: LONG_LEASE,
    }
}

fn json_digests(payload: &Value) -> Vec<Value> {
    payload["outputs"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|output| output["artifacts"].as_array().cloned().unwrap_or_default())
        .filter(|artifact| artifact["kind"] == "json")
        .map(|artifact| artifact["digest"].clone())
        .collect()
}

struct Trial {
    arm: &'static str,
    workload: Workload,
    run: Launched,
    requests: usize,
    bytes: usize,
    reviews: usize,
    served_tokens: Option<u64>,
    checks: usize,
    links: usize,
}

impl Trial {
    fn acceptance(&self) -> Value {
        let payload = self.run.payload();
        json!({
            "exit": self.run.code,
            "outcome": payload["outcome"],
            "terminal": payload["terminal"],
            "evaluation": payload["evaluation"],
            "effects": payload["effects"].as_array().map(Vec::len),
            "outputs": json_digests(&payload),
            "checks": self.checks,
            "links": self.links,
            "reviews": self.reviews,
        })
    }

    fn view(&self) -> Value {
        let payload = self.run.payload();
        json!({
            "arm": self.arm,
            "workload": self.workload.name(),
            "exit": self.run.code,
            "requests": self.requests,
            "bytes": self.bytes,
            "processed_tokens": payload["budget"]["actual"]["processed_tokens"],
            "served_tokens": self.served_tokens,
            "calls": payload["budget"]["actual"]["calls"],
            "context": payload["context"],
        })
    }
}

fn trial(world: &World, arm: &'static str, workload: Workload) -> Trial {
    let gateways = Gateways::of(workload.script());
    let checks = world.checks();
    let links = world.links();
    let checkout = Checkout::of(world, &settings(world, "on-demand", arm));
    let reference = format!("beans:lookup-{arm}-{}", workload.name());
    let run = checkout.launch("run", LOOKUP, &reference, &brief(), &gateways);
    let bodies = gateways.model.bodies();
    Trial {
        arm,
        workload,
        run,
        requests: bodies.len(),
        bytes: bodies.iter().map(String::len).sum(),
        reviews: gateways.reviewer.served(),
        served_tokens: (gateways.paid() > 0)
            .then(|| gateways.model.tokens() + gateways.reviewer.tokens()),
        checks: world.checks() - checks,
        links: world.links() - links,
    }
}

fn economics(trials: &[&Trial]) -> Value {
    let accepted = trials
        .iter()
        .filter(|trial| trial.run.code == Some(0))
        .count();
    let bytes: usize = trials.iter().map(|trial| trial.bytes).sum();
    let requests: usize = trials
        .iter()
        .map(|trial| trial.requests + trial.reviews)
        .sum();
    let reported: Vec<u64> = trials
        .iter()
        .filter_map(|trial| trial.run.payload()["budget"]["actual"]["processed_tokens"].as_u64())
        .collect();
    let served: Vec<u64> = trials
        .iter()
        .filter_map(|trial| trial.served_tokens)
        .collect();
    json!({
        "evidence": "scripted",
        "trials": trials.len(),
        "failed_trials": trials.len() - accepted,
        "accepted_outcomes": accepted,
        "requests": requests,
        "request_bytes": bytes,
        "served_tokens": served.iter().sum::<u64>(),
        "token_trials": [served.len(), trials.len()],
        "reported_processed_tokens": {
            "sum": reported.iter().sum::<u64>(),
            "trials": [reported.len(), trials.len()],
            "note": "a failed run prints no report, so this sum leaves out its tokens",
        },
        "request_bytes_per_accepted_outcome": bytes.checked_div(accepted),
    })
}

fn paired(world: &World) -> (Value, Vec<Launched>) {
    let mut trials: Vec<Trial> = Vec::new();
    for arm in ARMS {
        for workload in [Workload::Repeated, Workload::Distinct, Workload::Stuck] {
            trials.push(trial(world, arm, workload));
        }
    }
    let find = |arm: &str, name: &str| {
        trials
            .iter()
            .find(|trial| trial.arm == arm && trial.workload.name() == name)
            .unwrap()
    };
    let accepted = ["repeated", "distinct"].iter().all(|name| {
        let reference = find("reference", name).acceptance();
        reference == find("resend", name).acceptance() && reference["exit"] == json!(0)
    });
    let repeated = (find("reference", "repeated"), find("resend", "repeated"));
    let distinct = (find("reference", "distinct"), find("resend", "distinct"));
    let withheld = |trial: &Trial| {
        trial.run.payload()["context"]["measured"]["withheld_bytes"]
            .as_u64()
            .unwrap_or(0) as usize
    };
    let reported_withheld = [withheld(repeated.0), withheld(repeated.1)];
    let reduced = repeated.0.requests == repeated.1.requests
        && repeated.0.bytes < repeated.1.bytes
        && reported_withheld[0] > 0
        && reported_withheld[1] == 0
        && repeated.1.bytes - repeated.0.bytes >= reported_withheld[0]
        && distinct.0.requests == distinct.1.requests
        && distinct.0.bytes == distinct.1.bytes;
    let stuck = ARMS.map(|arm| {
        let trial = find(arm, "stuck");
        let said: String = trial
            .run
            .stderr
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let counted = said
            .split_once("the attempt context counted ")
            .and_then(|(_, rest)| rest.split_once(" exhausted attempts"))
            .map(|(counts, _)| format!("{counts} exhausted attempts"));
        json!({
            "exit": trial.run.code,
            "requests": trial.requests,
            "reviews": trial.reviews,
            "counted": counted,
        })
    });
    let per_arm = ARMS.map(|arm| {
        let of_arm: Vec<&Trial> = trials.iter().filter(|trial| trial.arm == arm).collect();
        json!({"arm": arm, "economics": economics(&of_arm)})
    });
    let measured = json!({
        "acceptance_equal": accepted,
        "redundant_context_bytes_reduced": reduced,
        "repeated_bytes": [repeated.0.bytes, repeated.1.bytes],
        "reported_withheld_bytes": reported_withheld,
        "distinct_bytes": [distinct.0.bytes, distinct.1.bytes],
        "stuck": stuck,
        "arms": per_arm,
        "trials": trials.iter().map(Trial::view).collect::<Vec<_>>(),
        "acceptance": trials.iter().map(Trial::acceptance).collect::<Vec<_>>(),
    });
    (
        measured,
        trials.into_iter().map(|trial| trial.run).collect(),
    )
}

fn expired(world: &World, record_ref: &str) -> bool {
    let waited = Instant::now();
    while waited.elapsed() < PATIENCE {
        if !unexpired_leases(&world.record(record_ref)) {
            return true;
        }
        std::thread::sleep(POLL);
    }
    false
}

fn tail_retry(world: &World) -> (Value, Vec<Launched>) {
    let gateways = Gateways::of(Workload::Repeated.script());
    let short = |world: &World| {
        Checkout::of(
            world,
            &Settings {
                lease: SHORT_LEASE,
                ..settings(world, "on-demand", "reference")
            },
        )
    };
    let before = world.record_refs();
    world.tracker_down(true);
    let first = short(world).launch("run", LOOKUP, "beans:lookup-tail", &brief(), &gateways);
    let at_failure = gateways.paid();
    world.tracker_down(false);
    let created: Vec<String> = world
        .record_refs()
        .into_iter()
        .filter(|candidate| !before.contains(candidate))
        .collect();
    let lease_expired = match created.as_slice() {
        [record_ref] => expired(world, record_ref),
        _ => false,
    };
    let retried = short(world).launch("run", LOOKUP, "beans:lookup-tail", &brief(), &gateways);
    let measured = json!({
        "first": {"exit": first.code, "paid": at_failure, "lease_expired": lease_expired},
        "retry": {
            "exit": retried.code,
            "paid": gateways.paid() - at_failure,
            "reused": retried.payload()["reused"],
            "evaluation": retried.payload()["evaluation"],
        },
    });
    (measured, vec![first, retried])
}

fn bounded_fan_out(world: &World, provider_requests: u64) -> (Value, Launched) {
    let gateways = Gateways::of(vec![]);
    let checkout = Checkout::of(
        world,
        &Settings {
            provider_requests,
            ..settings(world, "current", "reference")
        },
    );
    let run = checkout.launch(
        "run",
        SURVEY,
        &format!("beans:survey-limit-{provider_requests}"),
        &survey(&["a", "b", "c", "d"]),
        &gateways,
    );
    let payload = run.payload();
    let measured = json!({
        "exit": run.code,
        "limit": provider_requests,
        "probes": gateways.provider.served(),
        "peak": gateways.provider.peak(),
        "scheduling": payload["scheduling"],
    });
    (measured, run)
}

fn accepted_slots(record: &Value) -> usize {
    record["slots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|slot| slot["outcome"]["accepted"].is_object())
        .count()
}

fn unexpired_leases(record: &Value) -> bool {
    let now = now_ms();
    record["leases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|lease| lease["expires_at_ms"].as_u64())
        .any(|expiry| expiry >= now)
}

fn partial_restart(world: &World) -> (Value, Vec<Launched>) {
    let reference = "beans:survey-partial";
    let input = survey(&["e", "f", "g", HELD_ITEM]);
    let gateways = Gateways::of(vec![]);
    let restarting = |world: &World| {
        Checkout::of(
            world,
            &Settings {
                provider_requests: 4,
                lease: SHORT_LEASE,
                ..settings(world, "current", "reference")
            },
        )
    };
    let before = world.record_refs();
    let first = restarting(world);
    let mut child = first.spawn(SURVEY, reference, &input, &gateways);
    let started = Instant::now();
    let mut record_ref = None;
    let mut settled_before_kill = 0;
    while started.elapsed() < PATIENCE && child.try_wait().unwrap().is_none() {
        record_ref = world
            .record_refs()
            .into_iter()
            .find(|candidate| !before.contains(candidate));
        settled_before_kill = record_ref
            .as_deref()
            .map_or(0, |at| accepted_slots(&world.record(at)));
        if settled_before_kill == 3 && gateways.provider.waiting_on_hold() {
            break;
        }
        std::thread::sleep(POLL);
    }
    let alive_at_kill = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let killed = Launched::from(child.wait_with_output().unwrap());
    let probes_before_restart = gateways.provider.served();
    let inspected = restarting(world).launch("inspect", SURVEY, reference, &input, &gateways);
    let record_ref = record_ref.unwrap_or_default();
    let lease_expired = expired(world, &record_ref);
    let unknown_at_kill = world.record(&record_ref)["reservations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["settlement"].is_null())
        .count();
    let exhausted = restarting(world).launch("run", SURVEY, reference, &input, &gateways);
    let probes_while_exhausted = gateways.provider.served() - probes_before_restart;
    let raise_args = [
        "budget",
        "raise",
        reference,
        "--capability",
        SURVEY,
        "--input",
        &input,
        "--operator",
        "ops-on-call",
        "--reason",
        "the killed run's envelope is charged in full",
        "--max-calls",
        "40",
        "--max-processed-tokens",
        "4000000",
    ];
    let raised = Launched::from(
        restarting(world)
            .command(&raise_args, &gateways)
            .output()
            .unwrap(),
    );
    gateways.provider.release();
    let restarted = restarting(world).launch("run", SURVEY, reference, &input, &gateways);
    let restarted_probes: Vec<String> =
        gateways.provider.bodies()[probes_before_restart..].to_vec();
    let inspected_record = &inspected.payload()["record"];
    let lane_outputs = inspected_record["outputs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|output| {
            output["node"]
                .as_str()
                .is_some_and(|node| node.starts_with("probes/"))
        })
        .count();
    let inspected_slots = inspected_record["slots"].clone();
    let slots = restarted.payload()["scheduling"]["fan_outs"][0]["slots"].clone();
    let retained = slots
        .as_array()
        .into_iter()
        .flatten()
        .filter(|slot| slot["outcome"] == "accepted" && slot["admitted"] == false)
        .count();
    let ran = slots
        .as_array()
        .into_iter()
        .flatten()
        .filter(|slot| slot["outcome"] == "accepted" && slot["admitted"] == true)
        .count();
    let visible = alive_at_kill
        && lease_expired
        && settled_before_kill == 3
        && exhausted.code == Some(10)
        && raised.code == Some(0)
        && lane_outputs == 3
        && inspected_slots.as_array().map(Vec::len) == Some(3)
        && restarted.code == Some(0)
        && restarted_probes == vec![HELD_ITEM.to_string()]
        && retained == 3
        && ran == 1;
    let measured = json!({
        "partial_outputs_visible": visible,
        "alive_at_kill": alive_at_kill,
        "lease_expired": lease_expired,
        "unsettled_envelopes_at_kill": unknown_at_kill,
        "settled_before_kill": settled_before_kill,
        "before_raise": {
            "exit": exhausted.code,
            "reason": exhausted.payload()["suspension"]["reason"],
            "unknown": exhausted.payload()["budget"]["unknown"],
            "probes": probes_while_exhausted,
        },
        "raise": raised.code,
        "inspect": {"exit": inspected.code, "lane_outputs": lane_outputs, "slots": inspected_slots},
        "restart": {
            "exit": restarted.code,
            "probes": restarted_probes,
            "retained": retained,
            "ran": ran,
            "slots": slots,
        },
    });
    (
        measured,
        vec![killed, inspected, exhausted, raised, restarted],
    )
}

fn exercise(input: Value) -> Value {
    assert_eq!(input["paired_cache_comparison"], json!(true));
    assert_eq!(input["partial_fanout_restart"], json!(true));
    assert_eq!(input["same_acceptance"], json!(true));
    let world = World::new();
    let mut launched: Vec<Launched> = Vec::new();

    let (paired, runs) = paired(&world);
    launched.extend(runs);
    let (tail, runs) = tail_retry(&world);
    launched.extend(runs);
    let (two, run) = bounded_fan_out(&world, 2);
    launched.push(run);
    let (four, run) = bounded_fan_out(&world, 4);
    launched.push(run);
    let (partial, runs) = partial_restart(&world);
    launched.extend(runs);

    let concurrency_limits_hold = two["exit"] == json!(0)
        && two["probes"] == json!(4)
        && two["peak"] == json!(2)
        && four["exit"] == json!(0)
        && four["probes"] == json!(4)
        && four["peak"].as_u64().is_some_and(|peak| peak > 2);
    let tail_first_paid = tail["first"]["paid"].as_u64().unwrap_or(0);
    json!({
        "acceptance_equal": paired["acceptance_equal"],
        "redundant_context_bytes_reduced": paired["redundant_context_bytes_reduced"],
        "effect_tail_repeated_model_calls": match (tail["first"]["exit"].as_i64(), tail["retry"]["exit"].as_i64()) {
            (Some(11), Some(0)) if tail_first_paid > 0 => tail["retry"]["paid"].clone(),
            _ => json!("the tail did not fail and then succeed"),
        },
        "partial_outputs_visible": partial["partial_outputs_visible"],
        "concurrency_limits_hold": concurrency_limits_hold,
        "no_progress": paired["stuck"],
        "token_trials": paired["arms"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|arm| arm["economics"]["token_trials"].clone())
            .collect::<Vec<_>>(),
        "failed_trials_counted": paired["arms"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|arm| arm["economics"]["failed_trials"].clone())
            .collect::<Vec<_>>(),
        "paired": paired,
        "tail": tail,
        "fan_out": {"limit_two": two, "limit_four": four},
        "partial": partial,
        "marks_printed": launched.iter().any(Launched::leaked),
        "launched": launched.iter().map(Launched::summary).collect::<Vec<_>>(),
    })
}

#[test]
fn measure_context_savings_and_partial_fan_out_through_the_cli() {
    let measured = exercise(
        json!({"paired_cache_comparison":true,"partial_fanout_restart":true,"same_acceptance":true}),
    );
    assert_eq!(measured["acceptance_equal"], json!(true), "{measured:#}");
    assert_eq!(
        measured["redundant_context_bytes_reduced"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["effect_tail_repeated_model_calls"],
        json!(0),
        "{measured:#}"
    );
    assert_eq!(
        measured["partial_outputs_visible"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["concurrency_limits_hold"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["no_progress"],
        json!([
            {"exit": 20, "requests": MAX_REPEATED_QUERIES + 1, "reviews": 0,
             "counted": "1 attempts, 4 lookups, 3 unchanged lookups, 14595 withheld bytes and 1 exhausted attempts"},
            {"exit": 20, "requests": MAX_REPEATED_QUERIES + 1, "reviews": 0,
             "counted": "1 attempts, 4 lookups, 0 unchanged lookups, 0 withheld bytes and 1 exhausted attempts"},
        ]),
        "{measured:#}"
    );
    assert_eq!(
        measured["token_trials"],
        json!([[3, 3], [3, 3]]),
        "a trial was dropped from the token total: {measured:#}"
    );
    assert_eq!(
        measured["failed_trials_counted"],
        json!([1, 1]),
        "{measured:#}"
    );
    assert_eq!(measured["marks_printed"], json!(false), "{measured:#}");
    println!("{measured:#}");
}
