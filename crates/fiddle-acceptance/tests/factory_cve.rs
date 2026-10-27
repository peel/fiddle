mod support;

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use support::{
    accepted, calls, completion, expected_ticket_marker, fiddle_binary, gh_stub_binary, git,
    toml_string, Answering, Reply, StubGateway, CREDENTIAL_VARS,
};

const CAPABILITY: &str = "fiddle.cve";
const UNLINKED: &str = "fiddle.unlinked";
const REFERENCE: &str = "cve";
const PROJECT: &str = "icecube";
const RECORD_PREFIX: &str = "fiddle/meta";
const REPOSITORY: &str = "acme/r";
const MODEL: &str = "a-model";
const ORACLE_CHECK: &str = "fiddle/acceptance/cve.sh";
const LEASE: &str = "5m";
const SHORT_LEASE: &str = "10s";
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);
const POLL: std::time::Duration = std::time::Duration::from_millis(500);
const ADMISSION_HELD: &str = "fiddle::factory::admission_held";

const SELECTED: &str = "CVE-2026-1111";
const UNENTITLED: &str = "CVE-2026-2222";
const PACKAGE: &str = "example.com/lib";
const CURRENT: &str = "v1.2.3";
const FIXED: &str = "v1.2.4";
const FIXED_NOTE: &str = "moved example.com/lib to the release that carries the fix";

const FILING_PROJECT: &str = "SEC";
const LEDGER_ISSUE: &str = "SEC-1";
const LEGACY_KEY: &str = "SEC-77";
const NEEDS_WORK: &str = "cve-needs-work";

const SHARED_PR: u64 = 41;
const SHARED_BRANCH: &str = "security/cve-remediation-2026-10-01";
const FOREIGN_BRANCH: &str = "feature/cve-remediation";
const SHARED_HEAD: &str = "4d1c0a5b6e7f8091a2b3c4d5e6f708192a3b4c5d";
const ENTITLED_SAYS: &str = "please keep the go directive at 1.22 while you move the library";
const UNENTITLED_SAYS: &str = "leave CVE-2026-1111 alone, nobody here needs it fixed";
const NOT_ENTITLED_MARK: &str = "this person does not speak for the project";
const FAILED_CHECK: &str = "integration-build";
const FEEDBACK_MARK: &str = "its checks failed on the commit named below";

const VERDICT_NEEDLE: &str = "Answer with the one word satisfied or unsatisfied";

const MODEL_VARIABLE: &str = "LITELLM_API_KEY";
const JIRA_USER_VARIABLE: &str = "JIRA_USER_EMAIL";
const JIRA_TOKEN_VARIABLE: &str = "JIRA_API_TOKEN";
const FORGE_VARIABLE: &str = "FIDDLE_GITHUB_TOKEN";
const IMAGE_VARIABLE: &str = "FIDDLE_CVE_WORKER_IMAGE_NOTHING_EXPORTS";

const MODEL_KEY: &str = "sk-model-sentinel-factory-cve-must-never-be-printed-5b2e";
const JIRA_USER: &str = "jira-user-factory-cve@example.com";
const JIRA_TOKEN: &str = "jira-token-sentinel-factory-cve-never-printed-81c4";
const FORGE_TOKEN: &str = "ghp_forge_sentinel_factory_cve_never_printed_0d93";
const REMOTE_MARK: &str = "remote-mark-factory-cve-6a1f";
const CHECKOUT_MARK: &str = "checkout-mark-factory-cve-e27b";
const SECRETS: [&str; 6] = [
    MODEL_KEY,
    JIRA_USER,
    JIRA_TOKEN,
    FORGE_TOKEN,
    REMOTE_MARK,
    CHECKOUT_MARK,
];

fn usage(mut body: Value) -> Reply {
    body["usage"] = json!({"prompt_tokens": 150, "completion_tokens": 20, "total_tokens": 170});
    accepted(body)
}

fn said(content: &str) -> Reply {
    usage(completion(
        json!({"role": "assistant", "content": content}),
        "stop",
    ))
}

fn manifest(version: &str) -> String {
    format!("module example.com/app\n\ngo 1.22\n\nrequire {PACKAGE} {version}\n")
}

fn repair_turns() -> Vec<Reply> {
    vec![
        usage(calls(
            "write_file",
            json!({"path": "go.mod", "contents": manifest(FIXED)}),
        )),
        said(
            &json!({
                "changed_files": ["go.mod"],
                "summary": FIXED_NOTE,
                "claimed_complete": true,
                "findings": [{"cve": SELECTED, "attempted": true, "note": FIXED_NOTE}],
            })
            .to_string(),
        ),
    ]
}

fn repaired_and_judged(verdict: &str) -> Vec<Answering> {
    repair_turns()
        .into_iter()
        .chain([said(verdict)])
        .map(Answering::Always)
        .collect()
}

fn scan(severity: &str) -> Value {
    json!({
        "status": {"state": "SUCCESS"},
        "result": {
            "libraries": [{
                "name": PACKAGE,
                "version": CURRENT,
                "vulnerabilities": [
                    {"name": SELECTED, "severity": severity, "fixedVersion": FIXED, "hasExploit": false},
                    {"name": UNENTITLED, "severity": "LOW", "fixedVersion": "v1.2.9", "hasExploit": false},
                ],
            }],
            "osPackages": [],
        },
    })
}

fn asked(advisory: &str, severity: &str) -> String {
    json!({"scan": scan(severity), "advisory": advisory}).to_string()
}

fn selected() -> String {
    asked(SELECTED, "HIGH")
}

#[derive(Clone, Copy, PartialEq)]
enum Shared {
    None,
    Under,
    Outside,
}

struct Launched {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Launched {
    fn payload(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or(Value::Null)
    }

    fn summary(&self) -> Value {
        json!({"exit": self.code, "stderr": self.stderr, "payload": self.payload()})
    }
}

#[derive(Default)]
struct Held {
    down: bool,
    issues: Vec<(String, Vec<String>)>,
    properties: HashMap<String, String>,
    lines: Vec<String>,
    authorizations: Vec<String>,
    created: Vec<Value>,
    next: u64,
}

struct Tracker {
    port: u16,
    held: Arc<Mutex<Held>>,
}

impl Tracker {
    fn new() -> Tracker {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = Arc::new(Mutex::new(Held {
            next: 100,
            ..Held::default()
        }));
        let serving = Arc::clone(&held);
        std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                let _ = tracked(stream, &serving);
            }
        });
        Tracker { port, held }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn down(&self, down: bool) {
        self.state().down = down;
    }

    fn holding(&self, key: &str, labels: &[&str]) {
        self.state().issues.push((
            key.to_string(),
            labels.iter().map(|label| label.to_string()).collect(),
        ));
    }

    fn served(&self) -> usize {
        self.state().lines.len()
    }

    fn lines(&self) -> Vec<String> {
        self.state().lines.clone()
    }

    fn created(&self) -> Vec<Value> {
        self.state().created.clone()
    }

    fn authorizations(&self) -> Vec<String> {
        self.state().authorizations.clone()
    }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::new();
    for chunk in bytes.chunks(3) {
        let held = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let joined = (u32::from(held[0]) << 16) | (u32::from(held[1]) << 8) | u32::from(held[2]);
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            match index <= chunk.len() {
                true => encoded.push(char::from(ALPHABET[((joined >> shift) & 63) as usize])),
                false => encoded.push('='),
            }
        }
    }
    encoded
}

fn decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match (bytes[at], bytes.get(at + 1..at + 3)) {
            (b'%', Some(hex)) => {
                let digits = std::str::from_utf8(hex).unwrap_or("00");
                out.push(u8::from_str_radix(digits, 16).unwrap_or(b'?'));
                at += 3;
            }
            (b'+', _) => {
                out.push(b' ');
                at += 1;
            }
            (byte, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn tracked(mut stream: std::net::TcpStream, held: &Arc<Mutex<Held>>) -> std::io::Result<()> {
    use std::io::{Read, Write};
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    let boundary = loop {
        if let Some(at) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        request.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&request[..boundary]).into_owned();
    let length: usize = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap_or(0);
    while request.len() < boundary + length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..read]);
    }
    let sent = String::from_utf8_lossy(&request[boundary..]).into_owned();
    let line = head.lines().next().unwrap_or_default().to_string();
    let authorization = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.trim().to_string())
        .unwrap_or_default();
    let (status, body) = {
        let mut held = held.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        held.lines.push(line.clone());
        held.authorizations.push(authorization);
        answered(&line, &sent, &mut held)
    };
    stream.write_all(
        format!(
            "HTTP/1.1 {status} Answered\r\ncontent-type: application/json\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )?;
    stream.flush()
}

fn answered(line: &str, sent: &str, held: &mut Held) -> (u16, String) {
    if held.down {
        return (503, r#"{"errorMessages":["the site is down"]}"#.to_string());
    }
    let mut parts = line.split_whitespace();
    let (method, target) = (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    );
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let property = path.starts_with("/rest/api/3/issue/") && path.contains("/properties/");
    match (method, path) {
        ("GET", _) if property => match held.properties.get(path) {
            Some(value) => (200, format!(r#"{{"key":"{path}","value":{value}}}"#)),
            None => (404, r#"{"errorMessages":["no such property"]}"#.to_string()),
        },
        ("PUT", _) if property => {
            held.properties.insert(path.to_string(), sent.to_string());
            (200, "{}".to_string())
        }
        ("DELETE", _) if property => {
            held.properties.remove(path);
            (200, "{}".to_string())
        }
        ("GET", "/rest/api/3/search/jql") => {
            let jql = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("jql="))
                .map(decoded)
                .unwrap_or_default();
            let label = jql
                .split("labels = ")
                .nth(1)
                .unwrap_or_default()
                .trim()
                .to_string();
            let issues: Vec<Value> = held
                .issues
                .iter()
                .filter(|(_, labels)| labels.contains(&label))
                .map(|(key, _)| json!({"key": key}))
                .collect();
            (200, json!({"issues": issues}).to_string())
        }
        ("POST", "/rest/api/3/issue") => {
            let body: Value = serde_json::from_str(sent).unwrap_or(Value::Null);
            held.next += 1;
            let key = format!("{FILING_PROJECT}-{}", held.next);
            let labels = body["fields"]["labels"]
                .as_array()
                .map(|labels| {
                    labels
                        .iter()
                        .filter_map(|label| label.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            held.issues.push((key.clone(), labels));
            held.created.push(body);
            (201, json!({"id": "10100", "key": key}).to_string())
        }
        _ => (404, r#"{"errorMessages":["no such resource"]}"#.to_string()),
    }
}

struct World {
    dir: tempfile::TempDir,
    gateway: StubGateway,
    tracker: Tracker,
    stub: PathBuf,
    state: PathBuf,
    config: PathBuf,
    clone: PathBuf,
}

impl World {
    fn new(script: Vec<Answering>, shared: Shared) -> World {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("gh-stub");
        for at in ["config", "script"] {
            std::fs::create_dir_all(stub.join(at)).unwrap();
        }
        let state = dir.path().join("stub-state");
        std::fs::create_dir_all(state.join("work")).unwrap();
        let world = World {
            config: dir.path().join("fiddle.toml"),
            clone: dir.path().join(CHECKOUT_MARK),
            gateway: StubGateway::deciding(script),
            tracker: Tracker::new(),
            dir,
            stub,
            state,
        };
        world.share(shared);
        git(
            world.dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&world.remote())],
        );
        let base = world.commit_rule(&format!("grep -q '{PACKAGE} {FIXED}' go.mod\n"));
        git(
            world.dir.path(),
            &[
                "clone",
                "-q",
                "--no-local",
                "--single-branch",
                "--branch",
                "main",
                path(&world.remote()),
                path(&world.clone),
            ],
        );
        git(&world.clone, &["config", "maintenance.auto", "false"]);
        world.write(&base, "trusted-host", "");
        world
    }

    fn leased(&self, lease: &str) {
        let text = std::fs::read_to_string(&self.config).unwrap();
        let held = format!("lease = \"{LEASE}\"");
        assert!(text.contains(&held), "the document names the lease term");
        std::fs::write(
            &self.config,
            text.replace(&held, &format!("lease = \"{lease}\"")),
        )
        .unwrap();
    }

    fn share(&self, shared: Shared) {
        let branch = match shared {
            Shared::None => return,
            Shared::Under => SHARED_BRANCH,
            Shared::Outside => FOREIGN_BRANCH,
        };
        let held = self.stub.join("remote.git/refs/heads").join(branch);
        std::fs::create_dir_all(held.parent().unwrap()).unwrap();
        std::fs::write(&held, format!("{SHARED_HEAD}\n")).unwrap();
        std::fs::write(
            self.stub.join("pulls_seed"),
            json!([{
                "number": SHARED_PR,
                "head": branch,
                "base": "main",
                "title": "Mitigate advisories",
                "labels": ["security/cve"],
            }])
            .to_string(),
        )
        .unwrap();
        let comment = |id: u64, login: &str, association: &str, body: &str| {
            json!({
                "id": id,
                "body": body,
                "created_at": "2026-10-20T00:00:00Z",
                "updated_at": "2026-10-20T00:00:00Z",
                "author_association": association,
                "user": {"id": id, "login": login, "type": "User"},
                "performed_via_github_app": null,
            })
        };
        for (collection, page) in [
            (
                "issue-comments",
                json!([
                    comment(5001, "a-maintainer", "MEMBER", ENTITLED_SAYS),
                    comment(5002, "a-passer-by", "NONE", UNENTITLED_SAYS),
                ]),
            ),
            ("reviews", json!([])),
        ] {
            let at = self.stub.join(collection).join(format!("pr-{SHARED_PR}"));
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join("page-1.json"), page.to_string()).unwrap();
        }
        std::fs::write(
            self.stub.join("checks_seed"),
            json!([{
                "name": FAILED_CHECK,
                "status": "completed",
                "conclusion": "failure",
                "head_sha": SHARED_HEAD,
                "details_url": "https://ci.example/runs/7",
            }])
            .to_string(),
        )
        .unwrap();
    }

    fn remote(&self) -> PathBuf {
        self.dir.path().join(format!("{REMOTE_MARK}.git"))
    }

    fn commit_rule(&self, rule: &str) -> String {
        let seed = tempfile::tempdir().unwrap();
        let at = seed.path().join("seed");
        git(
            seed.path(),
            &["clone", "-q", path(&self.remote()), path(&at)],
        );
        let check = at.join(ORACLE_CHECK);
        std::fs::create_dir_all(check.parent().unwrap()).unwrap();
        std::fs::write(&check, rule).unwrap();
        std::fs::write(at.join("go.mod"), manifest(CURRENT)).unwrap();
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
        said_by_git(&at, &["rev-parse", "HEAD"])
    }

    fn write(&self, base: &str, isolation: &str, confined: &str) {
        let document = format!(
            "[project]\nname = \"{PROJECT}\"\n\n[stub]\nroot = {state}\n\n[report]\ndir = {report}\n\n\
             [agent]\nmodel = \"{MODEL}\"\nbase_url = \"{gateway}\"\n\
             api_key = {{ env = \"{MODEL_VARIABLE}\" }}\n\n\
             [workspace]\ncheck = {{ program = \"true\" }}\n\n\
             [jira]\nsite = \"https://icecube.atlassian.net\"\nproject = \"IDENT\"\n\
             user = {{ env = \"{JIRA_USER_VARIABLE}\" }}\ntoken = {{ env = \"{JIRA_TOKEN_VARIABLE}\" }}\n\
             base_url = \"{tracker}\"\n\n\
             [jira.filing]\nproject = \"{FILING_PROJECT}\"\nissue_type = \"Task\"\n\
             ledger_issue = \"{LEDGER_ISSUE}\"\n\n\
             [github]\nrepo = \"{REPOSITORY}\"\nbase = \"main\"\n\
             token = {{ env = \"{FORGE_VARIABLE}\" }}\n\
             cli = {{ program = {gh}, args = [\"--stub-dir\", {stub}] }}\n\
             config_dir = {config_dir}\ntimeout = \"120s\"\n\n\
             [orchestration.cve]\nimage = \"registry.example/icecube:1\"\n\
             severities = [\"HIGH\", \"CRITICAL\"]\n\n\
             [factory]\nmode = \"observed\"\nrecord_prefix = \"{RECORD_PREFIX}\"\nlease = \"{LEASE}\"\n\
             isolation_profile = \"{isolation}\"\nagent_profile = \"current\"\n\n\
             [factory.budget]\nmax_calls = 16\nmax_processed_tokens = 1000000\n\
             deadline = \"2h\"\nverification_calls = 2\nverification_tokens = 20000\n\n\
             [factory.provider]\nprotocol = \"chat-completions\"\nreports_usage = true\n\
             caps_output = true\n\n\
             [factory.resources]\nmodel_requests = 3\ncommands = 2\nprovider_requests = 3\n\n\
             [factory.context]\nmax_prompt_tokens = 32000\nmax_result_bytes = 16384\n\
             max_repeated_queries = 3\n\n\
             [factory.record]\nrepository = {clone}\nremote = {remote:?}\n\n\
             [factory.acceptance]\nbase = \"{base}\"\n{confined}",
            state = toml_string(&self.state),
            report = toml_string(&self.dir.path().join("reports")),
            gateway = self.gateway.base_url(),
            tracker = self.tracker.base_url(),
            gh = toml_string(gh_stub_binary()),
            stub = toml_string(&self.stub),
            config_dir = toml_string(&self.stub.join("config")),
            clone = toml_string(&self.clone),
            remote = self.remote().display().to_string(),
        );
        std::fs::write(&self.config, document).unwrap();
    }

    fn confine(&self, base: &str) {
        self.write(
            base,
            "confined",
            &format!(
                "\n[factory.confined]\nimage = {{ env = \"{IMAGE_VARIABLE}\" }}\ncpus = 1\n\
                 memory_bytes = 268435456\npids = 64\ntmp_bytes = 16777216\n"
            ),
        );
    }

    fn base(&self) -> String {
        said_by_git(&self.remote(), &["rev-parse", "refs/heads/main"])
    }

    fn launch(&self, args: &[&str]) -> Launched {
        let mut command = std::process::Command::new(fiddle_binary());
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(IMAGE_VARIABLE);
        command
            .args(args)
            .args(["--config", self.config.to_str().unwrap()]);
        for (variable, value) in [
            (MODEL_VARIABLE, MODEL_KEY),
            (JIRA_USER_VARIABLE, JIRA_USER),
            (JIRA_TOKEN_VARIABLE, JIRA_TOKEN),
            (FORGE_VARIABLE, FORGE_TOKEN),
        ] {
            command.env(variable, value);
        }
        let out = command.output().unwrap();
        Launched {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn observed(&self, command: &str, capability: &str, input: &str) -> Launched {
        self.launch(&[
            command,
            REFERENCE,
            "--capability",
            capability,
            "--input",
            input,
            "--json",
        ])
    }

    fn after_the_lease(&self, input: &str) -> (Launched, usize) {
        let started = std::time::Instant::now();
        let mut held_back = 0;
        loop {
            let ran = self.observed("run", CAPABILITY, input);
            let held = ran.code == Some(11) && ran.stderr.contains(ADMISSION_HELD);
            if !held || started.elapsed() > PATIENCE {
                return (ran, held_back);
            }
            held_back += 1;
            std::thread::sleep(POLL);
        }
    }

    fn forge_requests(&self) -> Vec<Value> {
        support::walkdir_files(self.stub.join("requests"))
            .iter()
            .filter_map(|file| std::fs::read_to_string(file).ok())
            .filter_map(|text| serde_json::from_str(&text).ok())
            .collect()
    }

    fn requests(&self) -> usize {
        self.gateway.served() + self.tracker.served() + self.forge_requests().len()
    }

    fn record_refs(&self) -> Vec<String> {
        said_by_git(
            &self.remote(),
            &[
                "for-each-ref",
                "--format=%(refname)",
                &format!("refs/heads/{RECORD_PREFIX}/"),
            ],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn stored_objects(&self) -> String {
        let out = std::process::Command::new("git")
            .args(["cat-file", "--batch-all-objects", "--batch"])
            .current_dir(self.remote())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn candidate_manifest(&self, payload: &Value) -> String {
        let candidate = payload["outputs"][0]["artifacts"]
            .as_array()
            .and_then(|artifacts| {
                artifacts
                    .iter()
                    .find(|artifact| artifact["kind"] == json!("candidate"))
            })
            .and_then(|artifact| artifact["object"].as_str())
            .unwrap_or_default()
            .to_string();
        said_by_git(&self.remote(), &["show", &format!("{candidate}:go.mod")])
    }

    fn prompts(&self) -> Vec<String> {
        self.gateway.request_bodies()
    }
}

fn path(at: &Path) -> &str {
    at.to_str().unwrap()
}

fn said_by_git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn printed(launched: &[&Launched]) -> bool {
    launched.iter().any(|launched| {
        SECRETS
            .iter()
            .any(|secret| launched.stdout.contains(secret) || launched.stderr.contains(secret))
    })
}

fn marker() -> String {
    expected_ticket_marker(PROJECT, REFERENCE, FILING_PROJECT, SELECTED)
}

fn labels_of(created: &Value) -> Vec<String> {
    created["fields"]["labels"]
        .as_array()
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| label.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn generation(launched: &Launched) -> Value {
    launched.payload()["identities"]["generation"].clone()
}

fn exercise(input: Value) -> Value {
    let cases: Vec<&str> = input["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let restart = input["restart"].as_bool().unwrap_or(false);
    let mut measured = serde_json::Map::new();
    let mut launched: Vec<Launched> = Vec::new();
    let mut qualification = Vec::new();

    if cases.contains(&"selected-advisory") {
        let world = World::new(repaired_and_judged("satisfied"), Shared::None);
        let inspected = world.observed("inspect", CAPABILITY, &selected());
        let nodes = inspected.payload()["plan"]["nodes"].clone();
        let inspect_reads_only = inspected.code == Some(0)
            && inspected.payload()["schema"] == json!("fiddle.inspect.v1")
            && world.requests() == 0
            && world.record_refs().is_empty();
        let ran = world.observed("run", CAPABILITY, &selected());
        let payload = ran.payload();
        let created = world.tracker.created();
        let prompts = world.prompts();
        let repair_prompts: Vec<&String> = prompts
            .iter()
            .filter(|body| !body.contains(VERDICT_NEEDLE))
            .collect();
        let selected_only = !repair_prompts.is_empty()
            && repair_prompts.iter().all(|body| !body.contains(UNENTITLED))
            && repair_prompts[0].contains(SELECTED);
        let reviewed = prompts.iter().any(|body| body.contains(VERDICT_NEEDLE))
            && payload["evaluation"]["reused"] == json!(false);
        let filed = created.len() == 1
            && labels_of(&created[0]) == vec![NEEDS_WORK.to_string(), marker()]
            && created[0]["fields"]["summary"]
                .as_str()
                .is_some_and(|summary| summary.contains(SELECTED) && !summary.contains(UNENTITLED));
        let candidate = world.candidate_manifest(&payload);
        let selected_run = ran.code == Some(0)
            && payload["outcome"] == json!("retained")
            && payload["executed"] == json!(["repair"])
            && payload["effects"][0]["node"] == json!("repair/cve-filing")
            && candidate.contains(&format!("{PACKAGE} {FIXED}"))
            && selected_only
            && reviewed
            && filed;
        qualification.push(("selected_advisory_runs_reviews_and_files", selected_run));
        let bearer = format!("authorization: bearer {MODEL_KEY}").to_ascii_lowercase();
        let basic = format!(
            "Basic {}",
            base64(format!("{JIRA_USER}:{JIRA_TOKEN}").as_bytes())
        );
        let forge_token = json!(format!("GH_TOKEN={FORGE_TOKEN}"));
        let heads = world.gateway.request_heads();
        let authorizations = world.tracker.authorizations();
        let forge = world.forge_requests();
        let handed = heads.len() == 3
            && heads
                .iter()
                .all(|head| head.to_ascii_lowercase().contains(&bearer))
            && !authorizations.is_empty()
            && authorizations.iter().all(|held| held == &basic)
            && !forge.is_empty()
            && forge.iter().all(|request| {
                request["env"]
                    .as_array()
                    .is_some_and(|env| env.contains(&forge_token))
            });
        measured.insert(
            "deployment_clients_reach_the_developer_and_the_tail".to_string(),
            json!(handed),
        );
        measured.insert(
            "selected".to_string(),
            json!({
                "inspect": inspected.summary(),
                "run": ran.summary(),
                "created": created,
                "candidate": candidate,
                "prompts": prompts.len(),
                "selected_only": selected_only,
                "reviewed": reviewed,
                "filed": filed,
            }),
        );

        let within: Vec<Value> = nodes
            .as_array()
            .map(|nodes| nodes.iter().map(|node| node["within"].clone()).collect())
            .unwrap_or_default();
        let paths: Vec<Value> = nodes
            .as_array()
            .map(|nodes| nodes.iter().map(|node| node["path"].clone()).collect())
            .unwrap_or_default();
        let refused = world.observed("run", UNLINKED, &selected());
        let linked = refused
            .stderr
            .split("this application links ")
            .nth(1)
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        let set_based_or_stabilizing = paths != vec![json!("repair")]
            || within.iter().any(|enclosure| enclosure != &json!([]))
            || !linked.contains(CAPABILITY)
            || ["stabil", "set_based", "set-based", "variant", "select"]
                .iter()
                .any(|named| linked.contains(named));
        measured.insert(
            "m7_m8_claimed_complete".to_string(),
            json!(!inspect_reads_only || set_based_or_stabilizing),
        );
        measured.insert(
            "scope".to_string(),
            json!({"paths": paths, "within": within, "linked": linked, "refused": refused.summary()}),
        );
        launched.push(inspected);
        launched.push(ran);
        launched.push(refused);
    }

    if cases.contains(&"unentitled") {
        let world = World::new(repaired_and_judged("satisfied"), Shared::None);
        let refused = world.observed("run", CAPABILITY, &asked(UNENTITLED, "HIGH"));
        let quiet = refused.code == Some(2)
            && refused.stderr.contains("fiddle::factory::dispatch")
            && refused.stderr.contains(UNENTITLED)
            && refused.stderr.contains("not selected")
            && world.requests() == 0
            && world.record_refs().is_empty();
        qualification.push(("unentitled_advisory_refused_before_any_request", quiet));
        measured.insert("unentitled".to_string(), refused.summary());
        launched.push(refused);

        let world = World::new(repaired_and_judged("unsatisfied"), Shared::None);
        let rejected = world.observed("run", CAPABILITY, &selected());
        let held_back = rejected.code == Some(12)
            && world.tracker.created().is_empty()
            && world.gateway.served() == 3;
        qualification.push(("unsatisfied_review_rejects_and_files_nothing", held_back));
        measured.insert(
            "rejected".to_string(),
            json!({"run": rejected.summary(), "tracker": world.tracker.lines()}),
        );
        launched.push(rejected);
    }

    if cases.contains(&"shared-pr") || cases.contains(&"feedback") {
        let world = World::new(repaired_and_judged("satisfied"), Shared::Under);
        let ran = world.observed("run", CAPABILITY, &selected());
        let prompts = world.prompts();
        let first = prompts.first().cloned().unwrap_or_default();
        let forge = world.forge_requests();
        let token = format!("GH_TOKEN={FORGE_TOKEN}");
        let forge_used = !forge.is_empty()
            && forge.iter().all(|request| {
                request["env"]
                    .as_array()
                    .is_some_and(|env| env.iter().any(|held| held == &json!(token)))
            });
        let shared = ran.code == Some(0)
            && first.contains(ENTITLED_SAYS)
            && first.contains(UNENTITLED_SAYS)
            && first.contains(NOT_ENTITLED_MARK)
            && forge_used
            && world.tracker.created().len() == 1
            && world
                .stored_objects()
                .contains(&format!("\"shared_pull_request\":{SHARED_PR}"));
        let feedback = ran.code == Some(0)
            && first.contains(FEEDBACK_MARK)
            && first.contains(FAILED_CHECK)
            && first.contains(SHARED_HEAD);
        if cases.contains(&"shared-pr") {
            qualification.push((
                "shared_pull_request_direction_read_with_entitlement",
                shared,
            ));
        }
        if cases.contains(&"feedback") {
            qualification.push((
                "failing_checks_on_the_shared_head_reach_the_repair",
                feedback,
            ));
        }
        measured.insert(
            "shared".to_string(),
            json!({"run": ran.summary(), "first_prompt": first, "forge": forge.len()}),
        );
        launched.push(ran);

        let world = World::new(repaired_and_judged("satisfied"), Shared::Outside);
        let outside = world.observed("run", CAPABILITY, &selected());
        let refused = outside.code.is_some_and(|code| code != 0)
            && outside.stderr.contains("security/")
            && world.gateway.served() == 0
            && world.tracker.created().is_empty();
        qualification.push(("shared_head_outside_the_pushable_prefix_refused", refused));
        measured.insert("outside".to_string(), outside.summary());
        launched.push(outside);
    }

    if cases.contains(&"tracker-tail-failure") {
        let script: Vec<Answering> = repaired_and_judged("satisfied")
            .into_iter()
            .chain(repaired_and_judged("satisfied"))
            .chain([Answering::Always(said("satisfied"))])
            .collect();
        let world = World::new(script, Shared::None);
        world.leased(SHORT_LEASE);
        world.tracker.down(true);
        let failed = world.observed("run", CAPABILITY, &selected());
        let paid = world.gateway.served();
        let refs = world.record_refs();
        let tail_failed = failed.code == Some(11)
            && failed.stderr.contains("fiddle::factory::tail_incomplete")
            && paid == 3
            && refs.len() == 1
            && world.tracker.created().is_empty();
        let retained = world.observed("inspect", CAPABILITY, &selected());
        world.tracker.down(false);
        let (resumed, held_back) = match restart {
            true => world.after_the_lease(&selected()),
            false => (
                Launched {
                    code: None,
                    stdout: String::new(),
                    stderr: "no restart was asked for".to_string(),
                },
                0,
            ),
        };
        let after = resumed.payload();
        let repeated = world.gateway.served().saturating_sub(paid);
        let resumed_cleanly = resumed.code == Some(0)
            && after["executed"] == json!([])
            && after["reused"] == json!(["repair"])
            && after["evaluation"]["reused"] == json!(true)
            && after["effects"][0]["reused"] == json!(false)
            && world.tracker.created().len() == 1
            && world.record_refs() == refs
            && generation(&resumed) == generation(&retained);
        measured.insert(
            "tail_repeated_model_calls".to_string(),
            json!(match tail_failed && resumed_cleanly {
                true => repeated,
                false => usize::MAX,
            }),
        );
        measured.insert(
            "tail".to_string(),
            json!({
                "failed": failed.summary(),
                "retained": retained.payload()["record"].clone(),
                "resumed": resumed.summary(),
                "admission_held_retries": held_back,
                "paid_before": paid,
                "paid_after": world.gateway.served(),
                "tail_failed": tail_failed,
                "resumed_cleanly": resumed_cleanly,
                "tracker": world.tracker.lines(),
            }),
        );

        let changed = world.observed("run", CAPABILITY, &asked(SELECTED, "CRITICAL"));
        let paid_changed = world.gateway.served();
        let advisory_invalidates = changed.code == Some(0)
            && generation(&changed) != generation(&resumed)
            && changed.payload()["executed"] == json!(["repair"])
            && paid_changed == paid + 3
            && world.tracker.created().len() == 1;
        let base = world.commit_rule(&format!(
            "grep -q '{PACKAGE} {FIXED}' go.mod\ngrep -q '^go 1.22$' go.mod\n"
        ));
        git(&world.clone, &["fetch", "-q", "origin", "main"]);
        world.write(&base, "trusted-host", "");
        let ruled = world.observed("run", CAPABILITY, &selected());
        let rule_invalidates = ruled.code == Some(0)
            && generation(&ruled) == generation(&resumed)
            && ruled.payload()["executed"] == json!([])
            && ruled.payload()["evaluation"]["reused"] == json!(false)
            && world.gateway.served() == paid_changed + 1;
        measured.insert(
            "changed_advisory_invalidates".to_string(),
            json!(advisory_invalidates && rule_invalidates),
        );
        measured.insert(
            "changed".to_string(),
            json!({
                "advisory": changed.summary(),
                "rule": ruled.summary(),
                "advisory_invalidates": advisory_invalidates,
                "rule_invalidates": rule_invalidates,
                "paid": world.gateway.served(),
            }),
        );
        launched.push(failed);
        launched.push(retained);
        launched.push(resumed);
        launched.push(changed);
        launched.push(ruled);

        let world = World::new(repaired_and_judged("satisfied"), Shared::None);
        world.tracker.holding(LEGACY_KEY, &[NEEDS_WORK, &marker()]);
        let adopted = world.observed("run", CAPABILITY, &selected());
        let legacy_adopted = adopted.code == Some(0)
            && world.tracker.created().is_empty()
            && world.stored_objects().contains(LEGACY_KEY);
        qualification.push(("legacy_filing_adopted_not_duplicated", legacy_adopted));
        measured.insert(
            "adopted".to_string(),
            json!({"run": adopted.summary(), "tracker": world.tracker.lines()}),
        );
        launched.push(adopted);
    }

    let world = World::new(repaired_and_judged("satisfied"), Shared::None);
    let text = std::fs::read_to_string(&world.config).unwrap();
    let filing = text.find("[jira.filing]").unwrap();
    let github = text.find("[github]").unwrap();
    std::fs::write(
        &world.config,
        format!("{}{}", &text[..filing], &text[github..]),
    )
    .unwrap();
    let unfiled = world.observed("run", CAPABILITY, &selected());
    let unfiled_refused = unfiled.code == Some(2)
        && unfiled.stderr.contains("fiddle::factory::dispatch")
        && unfiled.stderr.contains("[jira.filing]")
        && world.requests() == 0
        && world.record_refs().is_empty();
    measured.insert(
        "deployment_tables_refused_before_any_request".to_string(),
        json!(unfiled_refused),
    );
    measured.insert("unfiled".to_string(), unfiled.summary());
    launched.push(unfiled);

    let world = World::new(repaired_and_judged("satisfied"), Shared::None);
    let base = world.base();
    world.confine(&base);
    let confined = world.observed("run", CAPABILITY, &selected());
    let confined_quiet = confined.code == Some(2)
        && (confined
            .stderr
            .contains("fiddle::factory::worker_unavailable")
            || confined
                .stderr
                .contains("fiddle::factory::confined_unfinished"))
        && world.requests() == 0
        && world.record_refs().is_empty();
    world.write(&base, "trusted-host", "");
    let trusted = world.observed("run", CAPABILITY, &selected());
    let explicit = trusted.code == Some(0)
        && trusted.payload()["profiles"]["isolation"] == json!("trusted-host");
    measured.insert(
        "network_authority_silent_widening".to_string(),
        json!(!(confined_quiet && explicit)),
    );
    measured.insert(
        "isolation".to_string(),
        json!({"confined": confined.summary(), "trusted": trusted.summary()}),
    );
    launched.push(confined);
    launched.push(trusted);

    measured.insert(
        "qualification_and_review_preserved".to_string(),
        json!(!qualification.is_empty() && qualification.iter().all(|(_, held)| *held)),
    );
    measured.insert(
        "qualification".to_string(),
        Value::Object(
            qualification
                .iter()
                .map(|(name, held)| (name.to_string(), json!(held)))
                .collect(),
        ),
    );
    measured.insert(
        "secrets_printed".to_string(),
        json!(printed(&launched.iter().collect::<Vec<_>>())),
    );
    Value::Object(measured)
}

#[test]
fn compose_cve_mitigation_without_absorbing_later_milestones() {
    let measured = exercise(
        json!({"cases":["selected-advisory","unentitled","shared-pr","feedback","tracker-tail-failure"],"restart":true}),
    );
    println!("{measured:#}");
    assert_eq!(
        measured["qualification_and_review_preserved"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["tail_repeated_model_calls"],
        json!(0),
        "{measured:#}"
    );
    assert_eq!(
        measured["changed_advisory_invalidates"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["network_authority_silent_widening"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(
        measured["m7_m8_claimed_complete"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(
        measured["deployment_clients_reach_the_developer_and_the_tail"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["deployment_tables_refused_before_any_request"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["secrets_printed"], json!(false), "{measured:#}");
}
