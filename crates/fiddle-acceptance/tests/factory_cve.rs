mod support;

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use support::{
    accepted, calls, completion, expected_ticket_marker, fiddle_binary, gh_stub_binary, git,
    toml_string, Answering, Reply, StubGateway, CREDENTIAL_VARS, TRANSCRIPT_SWITCH,
};

const CAPABILITY: &str = "fiddle.cve";
const UNLINKED: &str = "fiddle.unlinked";
const REFERENCE: &str = "cve";
const PROJECT: &str = "icecube";
const RECORD_PREFIX: &str = "fiddle/meta";
const REPOSITORY: &str = "acme/r";
const OWNER: &str = "acme";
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
const DECLINED_NOTE: &str = "no release of example.com/lib carries a fix yet";

const FILING_PROJECT: &str = "SEC";
const LEDGER_ISSUE: &str = "SEC-1";
const LEGACY_KEY: &str = "SEC-77";
const NEEDS_WORK: &str = "cve-needs-work";
const UPSTREAM_BLOCKED: &str = "cve-upstream-blocked";
const CVE_LABEL: &str = "security/cve";
const BRANCH_STEM: &str = "security/cve-remediation-";

const SHARED_PR: u64 = 41;
const SHARED_BRANCH: &str = "security/cve-remediation-2026-10-01";
const FOREIGN_BRANCH: &str = "feature/cve-remediation";
const SHARED_TITLE: &str = "icecube: dependency advisories";
const SHARED_BODY: &str = "fiddle keeps the advisories of this project on this pull request";
const ATTEMPTS_START: &str = "<!-- fiddle-attempts:start -->";
const LEGACY_SUMMARY: &str = "fiddle attempted 1 advisory for this repository's container image";
const ANOTHER_REFERENCE: &str = "beans:cve-demo";
const ATTEMPT_BOUND: u32 = 3;
const ENTITLED_SAYS: &str = "please keep the go directive at 1.22 while you move the library";
const UNENTITLED_SAYS: &str = "leave CVE-2026-1111 alone, nobody here needs it fixed";
const LATER_ENTITLED_SAYS: &str = "please also bump the toolchain line when you can";
const LATER_UNENTITLED_SAYS: &str = "drive-by remark from someone outside the project";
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

fn reported(changed: &[&str], attempted: bool, note: &str) -> Reply {
    said(
        &json!({
            "changed_files": changed,
            "summary": note,
            "claimed_complete": attempted,
            "findings": [{"cve": SELECTED, "attempted": attempted, "note": note}],
        })
        .to_string(),
    )
}

fn repair_turns() -> Vec<Reply> {
    vec![
        usage(calls(
            "write_file",
            json!({"path": "go.mod", "contents": manifest(FIXED)}),
        )),
        reported(&["go.mod"], true, FIXED_NOTE),
    ]
}

fn repaired_and_judged(verdict: &str) -> Vec<Answering> {
    repair_turns()
        .into_iter()
        .chain([said(verdict)])
        .map(Answering::Always)
        .collect()
}

fn undeclared() -> Vec<Answering> {
    let mut turns = repair_turns();
    turns.insert(
        1,
        usage(calls(
            "write_file",
            json!({"path": "UNDECLARED.md", "contents": "an edit the report does not name\n"}),
        )),
    );
    turns.extend([
        reported(&["go.mod"], true, FIXED_NOTE),
        reported(&["go.mod"], true, FIXED_NOTE),
    ]);
    turns.into_iter().map(Answering::Always).collect()
}

fn declining() -> Vec<Answering> {
    vec![Answering::Always(reported(&[], false, DECLINED_NOTE))]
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

fn rationale(note: &str) -> String {
    format!("{SELECTED} in {PACKAGE}, {CURRENT} to {FIXED}: {note}")
}

#[derive(Clone, Copy, PartialEq)]
enum Shared {
    None,
    Under,
    Outside,
}

#[derive(Clone, Copy, PartialEq)]
enum Checks {
    Failing,
    FailingAndPending,
    Passing,
    Pending,
    Unreadable,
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

struct Issue {
    key: String,
    summary: String,
    labels: Vec<String>,
    description: Value,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Write {
    Claim,
    Create,
}

#[derive(Default)]
struct Held {
    lose_create_answer: bool,
    closes_after_the_create: bool,
    closed: bool,
    down: bool,
    refusing: Option<(Write, u16, usize)>,
    issues: Vec<Issue>,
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

fn adf(text: &str) -> Value {
    json!({
        "type": "doc",
        "version": 1,
        "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}],
    })
}

impl Tracker {
    fn new() -> Tracker {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = Arc::new(Mutex::new(Held {
            next: 100,
            ..Held::default()
        }));
        listening(listener, Arc::clone(&held));
        Tracker { port, held }
    }

    fn closes_after_the_create(&self) {
        self.state().closes_after_the_create = true;
    }

    fn reopens(&self) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", self.port)).unwrap();
        self.state().closed = false;
        listening(listener, Arc::clone(&self.held));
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

    fn lose_create_answer(&self) {
        self.state().lose_create_answer = true;
    }

    fn refuse(&self, write: Write, status: u16, after: usize) {
        self.state().refusing = Some((write, status, after));
    }

    fn heal(&self) {
        self.state().refusing = None;
    }

    fn age_claims(&self, by_ms: u64) {
        for value in self.state().properties.values_mut() {
            let mut claim: Value = serde_json::from_str(value).unwrap_or(Value::Null);
            if let Some(at) = claim["claimed_at_ms"].as_u64() {
                claim["claimed_at_ms"] = json!(at.saturating_sub(by_ms));
                *value = claim.to_string();
            }
        }
    }

    fn holding(&self, key: &str, label: &str, rationale: &str) {
        self.state().issues.push(Issue {
            key: key.to_string(),
            summary: format!("HIGH: {SELECTED} in {PACKAGE}"),
            labels: vec![label.to_string(), marker()],
            description: adf(rationale),
        });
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

fn listening(listener: std::net::TcpListener, held: Arc<Mutex<Held>>) {
    std::thread::spawn(move || {
        let mut open = Some(listener);
        while let Some(Ok((stream, _))) = open.as_ref().map(std::net::TcpListener::accept) {
            let _ = tracked(stream, &held, &mut open);
        }
    });
}

fn tracked(
    mut stream: std::net::TcpStream,
    held: &Arc<Mutex<Held>>,
    open: &mut Option<std::net::TcpListener>,
) -> std::io::Result<()> {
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
    let (status, body, closing) = {
        let mut held = held.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        held.lines.push(line.clone());
        held.authorizations.push(authorization);
        let (status, body) = answered(&line, &sent, &mut held);
        (status, body, held.closed)
    };
    if closing {
        open.take();
    }
    if status == 0 {
        return Ok(());
    }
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
    let write = match (method, path) {
        ("PUT", _) if property => Some(Write::Claim),
        ("POST", "/rest/api/3/issue") => Some(Write::Create),
        _ => None,
    };
    if let (Some(write), Some((refused, status, after))) = (write, held.refusing) {
        if write == refused {
            match after {
                0 => {
                    return (
                        status,
                        json!({"errorMessages": [format!("refused with {status}")]}).to_string(),
                    )
                }
                more => held.refusing = Some((refused, status, more - 1)),
            }
        }
    }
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
                .filter(|issue| issue.labels.contains(&label))
                .map(|issue| {
                    json!({
                        "key": issue.key,
                        "fields": {
                            "summary": issue.summary,
                            "labels": issue.labels,
                            "description": issue.description,
                        },
                    })
                })
                .collect();
            (200, json!({"issues": issues}).to_string())
        }
        ("POST", "/rest/api/3/issue") => {
            let body: Value = serde_json::from_str(sent).unwrap_or(Value::Null);
            held.next += 1;
            let key = format!("{FILING_PROJECT}-{}", held.next);
            let fields = &body["fields"];
            held.issues.push(Issue {
                key: key.clone(),
                summary: fields["summary"].as_str().unwrap_or_default().to_string(),
                labels: fields["labels"]
                    .as_array()
                    .map(|labels| {
                        labels
                            .iter()
                            .filter_map(|label| label.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
                description: fields["description"].clone(),
            });
            held.created.push(body);
            if std::mem::take(&mut held.closes_after_the_create) {
                held.closed = true;
            }
            if std::mem::take(&mut held.lose_create_answer) {
                return (0, String::new());
            }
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
    fixture: PathBuf,
    base: String,
    shared_head: String,
}

impl World {
    fn new(script: Vec<Answering>, shared: Shared, checks: Checks) -> World {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("gh-stub");
        for at in ["config", "script"] {
            std::fs::create_dir_all(stub.join(at)).unwrap();
        }
        let state = dir.path().join("stub-state");
        std::fs::create_dir_all(state.join("work")).unwrap();
        let mut world = World {
            config: dir.path().join("fiddle.toml"),
            clone: dir.path().join(CHECKOUT_MARK),
            fixture: dir.path().join("forge-checkout"),
            gateway: StubGateway::deciding(script),
            tracker: Tracker::new(),
            dir,
            stub,
            state,
            base: String::new(),
            shared_head: String::new(),
        };
        git(
            world.dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&world.remote())],
        );
        std::os::unix::fs::symlink(world.remote(), world.stub.join("remote.git")).unwrap();
        world.base = world.commit_rule(&format!("grep -q '{PACKAGE} {FIXED}' go.mod\n"));
        world.shared_head = world.share(shared, checks);
        for at in [&world.clone, &world.fixture] {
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
                    path(at),
                ],
            );
            git(at, &["config", "maintenance.auto", "false"]);
        }
        let base = world.base.clone();
        world.write(&base, "trusted-host", "");
        world
    }

    fn seed(&self, branch: &str, body: &str) {
        std::fs::write(
            self.stub.join("pulls_seed"),
            json!([{
                "number": SHARED_PR,
                "head": format!("{OWNER}:{branch}"),
                "base": "main",
                "title": SHARED_TITLE,
                "body": body,
                "labels": [CVE_LABEL],
            }])
            .to_string(),
        )
        .unwrap();
    }

    fn shared_commits(&self) -> String {
        said_by_git(
            &self.remote(),
            &[
                "rev-list",
                "--count",
                &format!("{}..refs/heads/{SHARED_BRANCH}", self.shared_head),
            ],
        )
    }

    fn share(&self, shared: Shared, checks: Checks) -> String {
        let branch = match shared {
            Shared::None => return String::new(),
            Shared::Under => SHARED_BRANCH,
            Shared::Outside => FOREIGN_BRANCH,
        };
        let head = self.committed_on(branch);
        self.seed(branch, SHARED_BODY);
        self.converse(&[
            (5001, "a-maintainer", "MEMBER", ENTITLED_SAYS),
            (5002, "a-passer-by", "NONE", UNENTITLED_SAYS),
        ]);
        let at = self.stub.join("reviews").join(format!("pr-{SHARED_PR}"));
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join("page-1.json"), "[]").unwrap();
        let run = match checks {
            Checks::Failing | Checks::FailingAndPending => json!({
                "name": FAILED_CHECK,
                "status": "completed",
                "conclusion": "failure",
                "head_sha": head,
                "details_url": "https://ci.example/runs/7",
            }),
            Checks::Passing => json!({
                "name": FAILED_CHECK,
                "status": "completed",
                "conclusion": "success",
                "head_sha": head,
                "details_url": "https://ci.example/runs/9",
            }),
            Checks::Pending | Checks::Unreadable => json!({
                "name": FAILED_CHECK,
                "status": "in_progress",
                "conclusion": null,
                "head_sha": head,
            }),
        };
        let runs = match checks {
            Checks::FailingAndPending => json!([
                run,
                {
                    "name": "integration-deploy",
                    "status": "in_progress",
                    "conclusion": null,
                    "head_sha": head,
                },
            ]),
            _ => json!([run]),
        };
        std::fs::write(self.stub.join("checks_seed"), runs.to_string()).unwrap();
        if checks == Checks::Unreadable {
            std::fs::write(self.stub.join("checks_unreadable"), "502").unwrap();
        }
        head
    }

    fn request_changes(&self, body: &str) {
        let at = self.stub.join("reviews").join(format!("pr-{SHARED_PR}"));
        std::fs::write(
            at.join("page-1.json"),
            json!([{
                "id": 9001,
                "state": "CHANGES_REQUESTED",
                "body": body,
                "author_association": "MEMBER",
                "commit_id": self.shared_head,
                "submitted_at": "2026-10-21T00:00:00Z",
                "user": {"id": 9001, "login": "a-reviewer", "type": "User"},
            }])
            .to_string(),
        )
        .unwrap();
    }

    fn converse(&self, comments: &[(u64, &str, &str, &str)]) {
        let page: Vec<Value> = comments
            .iter()
            .map(|(id, login, association, body)| {
                json!({
                    "id": id,
                    "body": body,
                    "created_at": "2026-10-20T00:00:00Z",
                    "updated_at": format!("2026-10-20T00:00:{:02}Z", id % 60),
                    "author_association": association,
                    "user": {"id": id, "login": login, "type": "User"},
                    "performed_via_github_app": null,
                })
            })
            .collect();
        let at = self
            .stub
            .join("issue-comments")
            .join(format!("pr-{SHARED_PR}"));
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join("page-1.json"), Value::Array(page).to_string()).unwrap();
    }

    fn deployed_as(&self, account: &str) {
        let text = std::fs::read_to_string(&self.config).unwrap();
        let held = format!("[github]\nrepo = \"{REPOSITORY}\"\n");
        assert!(text.contains(&held), "the document names the repository");
        std::fs::write(
            &self.config,
            text.replace(&held, &format!("{held}account = \"{account}\"\n")),
        )
        .unwrap();
    }

    fn posting_as(&self, login: &str, association: &str, kind: &str) {
        std::fs::write(
            self.stub.join("posting_as.json"),
            json!({"login": login, "association": association, "type": kind}).to_string(),
        )
        .unwrap();
    }

    fn remote(&self) -> PathBuf {
        self.dir.path().join(format!("{REMOTE_MARK}.git"))
    }

    fn seeded(&self) -> (tempfile::TempDir, PathBuf) {
        let seed = tempfile::tempdir().unwrap();
        let at = seed.path().join("seed");
        git(
            seed.path(),
            &["clone", "-q", path(&self.remote()), path(&at)],
        );
        (seed, at)
    }

    fn committed(at: &Path, message: &str) {
        git(at, &["add", "-A"]);
        git(
            at,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                message,
            ],
        );
    }

    fn commit_rule(&self, rule: &str) -> String {
        let (_seed, at) = self.seeded();
        let check = at.join(ORACLE_CHECK);
        std::fs::create_dir_all(check.parent().unwrap()).unwrap();
        std::fs::write(&check, rule).unwrap();
        std::fs::write(at.join("go.mod"), manifest(CURRENT)).unwrap();
        World::committed(&at, "the approved acceptance rule");
        git(&at, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        said_by_git(&at, &["rev-parse", "HEAD"])
    }

    fn advanced(&self, branch: &str) -> String {
        let (_seed, at) = self.seeded();
        git(&at, &["fetch", "-q", "origin", branch]);
        git(&at, &["checkout", "-q", "FETCH_HEAD"]);
        std::fs::write(at.join("NOTES.md"), "a person moved this branch\n").unwrap();
        World::committed(&at, "a person moved the shared branch");
        git(
            &at,
            &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")],
        );
        let head = said_by_git(&at, &["rev-parse", "HEAD"]);
        std::fs::write(
            self.stub.join("checks_seed"),
            json!([{
                "name": FAILED_CHECK,
                "status": "completed",
                "conclusion": "failure",
                "head_sha": head,
                "details_url": "https://ci.example/runs/8",
            }])
            .to_string(),
        )
        .unwrap();
        head
    }

    fn claims(&self) -> Vec<Value> {
        self.record_refs()
            .iter()
            .filter_map(|at| {
                serde_json::from_str::<Value>(&said_by_git(
                    &self.remote(),
                    &["show", &format!("{at}:record.json")],
                ))
                .ok()
            })
            .flat_map(|record| record["claims"].as_array().cloned().unwrap_or_default())
            .collect()
    }

    fn committed_on(&self, branch: &str) -> String {
        let (_seed, at) = self.seeded();
        std::fs::write(at.join("NOTES.md"), "advisories handled on this branch\n").unwrap();
        World::committed(&at, "an earlier night of advisory work");
        git(
            &at,
            &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")],
        );
        said_by_git(&at, &["rev-parse", "HEAD"])
    }

    fn write(&self, base: &str, isolation: &str, confined: &str) {
        let document = format!(
            "[project]\nname = \"{PROJECT}\"\n\n[stub]\nroot = {state}\n\n[report]\ndir = {report}\n\n\
             [agent]\nmodel = \"{MODEL}\"\nbase_url = \"{gateway}\"\n\
             api_key = {{ env = \"{MODEL_VARIABLE}\" }}\n\n\
             [workspace]\ncheck = {{ program = \"true\" }}\nfixture = {fixture}\n\n\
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
             [factory.budget]\nmax_calls = 32\nmax_processed_tokens = 1000000\n\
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
            fixture = toml_string(&self.fixture),
            gh = toml_string(gh_stub_binary()),
            stub = toml_string(&self.stub),
            config_dir = toml_string(&self.stub.join("config")),
            clone = toml_string(&self.clone),
            remote = self.remote().display().to_string(),
        );
        std::fs::write(&self.config, document).unwrap();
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

    fn confine(&self) {
        self.write(
            &self.base,
            "confined",
            &format!(
                "\n[factory.confined]\nimage = {{ env = \"{IMAGE_VARIABLE}\" }}\ncpus = 1\n\
                 memory_bytes = 268435456\npids = 64\ntmp_bytes = 16777216\n"
            ),
        );
    }

    fn launch(&self, args: &[&str]) -> Launched {
        self.launch_switched(args, None)
    }

    fn launch_switched(&self, args: &[&str], switch: Option<&str>) -> Launched {
        self.launch_with(args, switch, &[])
    }

    fn launch_with(&self, args: &[&str], switch: Option<&str>, extra: &[(&str, &str)]) -> Launched {
        let mut command = std::process::Command::new(fiddle_binary());
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(TRANSCRIPT_SWITCH);
        command.env_remove(IMAGE_VARIABLE);
        if let Some(value) = switch {
            command.env(TRANSCRIPT_SWITCH, value);
        }
        command
            .args(args)
            .args(["--config", self.config.to_str().unwrap()]);
        for (variable, value) in [
            (MODEL_VARIABLE, MODEL_KEY),
            (JIRA_USER_VARIABLE, JIRA_USER),
            (JIRA_TOKEN_VARIABLE, JIRA_TOKEN),
            (FORGE_VARIABLE, FORGE_TOKEN),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        {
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
        self.observed_as(REFERENCE, command, capability, input)
    }

    fn legacy(&self) -> Launched {
        let mut report = scan("HIGH");
        report["extraInfo"] = json!({"clientName":"wizcli", "clientVersion":"fixture"});
        report["scanOriginResource"] = json!({
            "__typename":"ContainerImage", "name":"registry.example/icecube:1",
            "id":"sha256:1111111111111111111111111111111111111111111111111111111111111111"
        });
        let scan = self.dir.path().join("scan.json");
        std::fs::write(&scan, report.to_string()).unwrap();
        let text = std::fs::read_to_string(&self.config).unwrap();
        let before_factory = text
            .split("[factory]")
            .next()
            .unwrap()
            .replace("check = { program = \"true\" }\n", "");
        let document = before_factory.replace(
            "[workspace]\n",
            &format!(
                "[workspace]\nroot = {}\n",
                toml_string(&self.dir.path().join("workspaces"))
            ),
        );
        let script = "source=$1; shift; while [ $# -gt 0 ]; do if [ \"$1\" = --json-output-file ]; then cp \"$source\" \"$2\"; exit; fi; shift; done; exit 2";
        let document = format!(
            "{document}\n[scanner]\ncli = {{ program = \"sh\", args = [\"-c\", {}, \"scan\", {}] }}\n\n[[workspace.checks]]\nprogram = \"true\"\nargs = []\nsuccess = \"exit-zero\"\n",
            serde_json::to_string(script).unwrap(), toml_string(&scan)
        );
        std::fs::write(&self.config, document).unwrap();
        self.launch(&["run", REFERENCE, "--capability", "cve_mitigate", "--json"])
    }

    fn observed_as(
        &self,
        reference: &str,
        command: &str,
        capability: &str,
        input: &str,
    ) -> Launched {
        self.launch(&[
            command,
            reference,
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

    fn generation(&self, input: &str) -> Value {
        self.observed("inspect", CAPABILITY, input).payload()["identities"]["generation"].clone()
    }

    fn forge_requests(&self) -> Vec<Value> {
        support::walkdir_files(self.stub.join("requests"))
            .iter()
            .filter_map(|file| std::fs::read_to_string(file).ok())
            .filter_map(|text| serde_json::from_str(&text).ok())
            .collect()
    }

    fn forge_writes(&self, needle: &str) -> usize {
        self.forge_requests()
            .iter()
            .filter(|request| {
                let argv = request["argv"].to_string();
                argv.contains("POST") && argv.contains(needle)
            })
            .count()
    }

    fn forge_bodies(&self, method: &str, needle: &str) -> Vec<String> {
        self.forge_requests()
            .iter()
            .filter(|request| {
                let argv = request["argv"].to_string();
                argv.contains(method) && argv.contains(needle)
            })
            .map(|request| {
                serde_json::from_str::<Value>(request["body"].as_str().unwrap_or_default())
                    .ok()
                    .and_then(|sent| sent["body"].as_str().map(str::to_string))
                    .unwrap_or_default()
            })
            .collect()
    }

    fn forge_reads_only(&self) -> bool {
        self.forge_requests().iter().all(|request| {
            let argv = request["argv"].to_string();
            !["POST", "PATCH", "PUT", "DELETE"]
                .iter()
                .any(|method| argv.contains(method))
        })
    }

    fn paid_or_written(&self) -> usize {
        self.gateway.served() + self.tracker.served()
    }

    fn requests(&self) -> usize {
        self.paid_or_written() + self.forge_requests().len()
    }

    fn record_refs(&self) -> Vec<String> {
        said_by_git(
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

    fn remediation_branches(&self) -> Vec<(String, String)> {
        said_by_git(
            &self.remote(),
            &[
                "for-each-ref",
                "--format=%(refname:strip=2) %(objectname)",
                "refs/heads/security/",
            ],
        )
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(branch, sha)| (branch.to_string(), sha.to_string()))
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

    fn candidate(payload: &Value) -> String {
        payload["outputs"][0]["artifacts"]
            .as_array()
            .and_then(|artifacts| {
                artifacts
                    .iter()
                    .find(|artifact| artifact["kind"] == json!("candidate"))
            })
            .and_then(|artifact| artifact["object"].as_str())
            .unwrap_or_default()
            .to_string()
    }

    fn shown(&self, candidate: &str, file: &str) -> String {
        said_by_git(&self.remote(), &["show", &format!("{candidate}:{file}")])
    }

    fn parent(&self, candidate: &str) -> String {
        said_by_git(&self.remote(), &["rev-parse", &format!("{candidate}^")])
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

fn repeated_calls(world: &World, paid: usize) -> usize {
    let served = world.gateway.served();
    served.checked_sub(paid).unwrap_or_else(|| {
        panic!("the gateway served {served} calls, fewer than the {paid} counted before the retry")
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

fn filed_upstream_blocked(world: &World) -> bool {
    let created = world.tracker.created();
    created.len() == 1 && labels_of(&created[0]) == vec![UPSTREAM_BLOCKED.to_string(), marker()]
}

fn committed_tail(payload: &Value) -> bool {
    let segments = [
        "repair/branch",
        "repair/pull-request",
        "repair/pull-request-body",
    ];
    payload["effects"].as_array().is_some_and(|effects| {
        effects.len() == segments.len()
            && effects.iter().zip(segments).all(|(effect, node)| {
                effect["node"] == json!(node)
                    && (effect["reused"] == json!(true)
                        || effect["claim"]["phase"] == json!("committed"))
            })
    })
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
        let world = World::new(
            repaired_and_judged("satisfied"),
            Shared::None,
            Checks::Failing,
        );
        let inspected = world.observed("inspect", CAPABILITY, &selected());
        let nodes = inspected.payload()["plan"]["nodes"].clone();
        let inspect_reads_only = inspected.code == Some(0)
            && inspected.payload()["schema"] == json!("fiddle.inspect.v1")
            && world.paid_or_written() == 0
            && world.forge_reads_only()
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
        let filed_nothing = created.is_empty();
        let candidate = World::candidate(&payload);
        let branches = world.remediation_branches();
        let published = branches.len() == 1
            && branches[0].0.starts_with(BRANCH_STEM)
            && branches[0].1 == candidate
            && world.parent(&candidate) == world.base
            && world.forge_writes("/pulls") == 1
            && world.forge_writes("/issues/7/labels") == 1
            && world
                .forge_bodies("POST", "/pulls")
                .first()
                .is_some_and(|body| {
                    body.contains(LEGACY_SUMMARY)
                        && body.contains(&format!("{ATTEMPTS_START}\nAttempts: 1\n"))
                });
        let selected_run = ran.code == Some(0)
            && payload["outcome"] == json!("retained")
            && payload["executed"] == json!(["repair"])
            && committed_tail(&payload)
            && world
                .shown(&candidate, "go.mod")
                .contains(&format!("{PACKAGE} {FIXED}"))
            && selected_only
            && reviewed
            && filed_nothing
            && published;
        qualification.push((
            "selected_advisory_runs_reviews_and_publishes_and_files_nothing",
            selected_run,
        ));
        let bearer = format!("authorization: bearer {MODEL_KEY}").to_ascii_lowercase();
        let basic = format!(
            "Basic {}",
            base64(format!("{JIRA_USER}:{JIRA_TOKEN}").as_bytes())
        );
        let forge_token = json!(format!("GH_TOKEN={FORGE_TOKEN}"));
        let heads = world.gateway.request_heads();
        let declined = World::new(declining(), Shared::None, Checks::Failing);
        let filing = declined.observed("run", CAPABILITY, &selected());
        let authorizations = declined.tracker.authorizations();
        let forge = world.forge_requests();
        let handed = heads.len() == 3
            && heads
                .iter()
                .all(|head| head.to_ascii_lowercase().contains(&bearer))
            && filing.code == Some(0)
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
        launched.push(filing);
        measured.insert(
            "selected".to_string(),
            json!({
                "inspect": inspected.summary(),
                "run": ran.summary(),
                "created": created,
                "branches": branches,
                "prompts": prompts.len(),
                "selected_only": selected_only,
                "reviewed": reviewed,
                "filed_nothing": filed_nothing,
                "published": published,
                "inspect_reads_only": inspect_reads_only,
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
        let world = World::new(
            repaired_and_judged("satisfied"),
            Shared::None,
            Checks::Failing,
        );
        let refused = world.observed("run", CAPABILITY, &asked(UNENTITLED, "HIGH"));
        let quiet = refused.code == Some(2)
            && refused.stderr.contains("fiddle::factory::ineligible")
            && refused.stderr.contains(UNENTITLED)
            && refused.stderr.contains("not selected")
            && world.requests() == 0
            && world.record_refs().is_empty();
        qualification.push(("unentitled_advisory_refused_before_any_request", quiet));
        measured.insert("unentitled".to_string(), refused.summary());
        launched.push(refused);

        let world = World::new(
            repaired_and_judged("unsatisfied"),
            Shared::None,
            Checks::Failing,
        );
        let rejected = world.observed("run", CAPABILITY, &selected());
        let held_back = rejected.code == Some(12)
            && filed_upstream_blocked(&world)
            && world.remediation_branches().is_empty()
            && world.forge_writes("/pulls") == 0
            && world.gateway.served() == 3;
        qualification.push((
            "unsatisfied_review_rejects_publishes_nothing_and_files_upstream_blocked",
            held_back,
        ));
        measured.insert(
            "rejected".to_string(),
            json!({"run": rejected.summary(), "tracker": world.tracker.lines()}),
        );
        launched.push(rejected);

        let world = World::new(declining(), Shared::None, Checks::Failing);
        let declined = world.observed("run", CAPABILITY, &selected());
        let created = world.tracker.created();
        let blocked = declined.code == Some(0)
            && declined.payload()["terminal"] == json!("no_change")
            && created.len() == 1
            && labels_of(&created[0]) == vec![UPSTREAM_BLOCKED.to_string(), marker()]
            && world.remediation_branches().is_empty()
            && world.forge_writes("/pulls") == 0;
        qualification.push(("declined_advisory_filed_as_upstream_blocked", blocked));
        measured.insert(
            "declined".to_string(),
            json!({"run": declined.summary(), "created": created}),
        );
        launched.push(declined);

        let world = World::new(declining(), Shared::None, Checks::Failing);
        world
            .tracker
            .holding(LEGACY_KEY, NEEDS_WORK, &rationale(DECLINED_NOTE));
        let mislabelled = world.observed("run", CAPABILITY, &selected());
        let exact = mislabelled.code == Some(10)
            && mislabelled.payload()["suspension"]["reason"] == json!("unresolved_effect")
            && mislabelled.payload()["suspension"]["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("payload"))
            && world.tracker.created().is_empty();
        qualification.push(("declined_filing_refuses_another_label", exact));
        measured.insert(
            "declined_mislabelled".to_string(),
            json!({"run": mislabelled.summary(), "tracker": world.tracker.lines()}),
        );
        launched.push(mislabelled);

        let world = World::new(
            repaired_and_judged("satisfied"),
            Shared::None,
            Checks::Failing,
        );
        let elsewhere = world.observed_as(ANOTHER_REFERENCE, "run", CAPABILITY, &selected());
        let pinned = elsewhere.code == Some(2)
            && elsewhere.stderr.contains("fiddle::factory::ineligible")
            && elsewhere.stderr.contains("`cve`")
            && world.requests() == 0
            && world.record_refs().is_empty();
        qualification.push(("another_reference_refused_before_any_request", pinned));
        measured.insert("elsewhere".to_string(), elsewhere.summary());
        launched.push(elsewhere);
    }

    if cases.contains(&"shared-pr") || cases.contains(&"feedback") {
        let world = World::new(
            repaired_and_judged("satisfied"),
            Shared::Under,
            Checks::Failing,
        );
        let ran = world.observed("run", CAPABILITY, &selected());
        let payload = ran.payload();
        let prompts = world.prompts();
        let first = prompts.first().cloned().unwrap_or_default();
        let candidate = World::candidate(&payload);
        let branches = world.remediation_branches();
        let extended = world.parent(&candidate) == world.shared_head
            && branches == vec![(SHARED_BRANCH.to_string(), candidate.clone())];
        let shared = ran.code == Some(0)
            && first.contains(ENTITLED_SAYS)
            && first.contains(UNENTITLED_SAYS)
            && first.contains(NOT_ENTITLED_MARK)
            && extended
            && committed_tail(&payload)
            && world.forge_writes("/pulls") == 0
            && world.tracker.created().is_empty()
            && world.stored_objects().contains("\"adopted\"")
            && world
                .stored_objects()
                .contains(&format!("\"shared_pull_request\":{SHARED_PR}"));
        let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
        let counted = described.len() == 1
            && described[0].contains(LEGACY_SUMMARY)
            && described[0].contains(&format!("{ATTEMPTS_START}\nAttempts: 1\n"));
        qualification.push(("shared_pull_request_body_counts_the_attempt", counted));
        let feedback = ran.code == Some(0)
            && first.contains(FEEDBACK_MARK)
            && first.contains(FAILED_CHECK)
            && first.contains(&world.shared_head)
            && extended;
        if cases.contains(&"shared-pr") {
            qualification.push(("shared_pull_request_extended_with_entitlement_read", shared));
        }
        if cases.contains(&"feedback") {
            qualification.push(("failing_checks_reach_a_repair_of_the_same_head", feedback));
        }
        let held = world.generation(&selected());
        world.converse(&[
            (5001, "a-maintainer", "MEMBER", ENTITLED_SAYS),
            (5002, "a-passer-by", "NONE", UNENTITLED_SAYS),
            (5003, "another-passer-by", "NONE", LATER_UNENTITLED_SAYS),
        ]);
        let unrelated = world.generation(&selected());
        world.converse(&[
            (5001, "a-maintainer", "MEMBER", ENTITLED_SAYS),
            (5002, "a-passer-by", "NONE", UNENTITLED_SAYS),
            (5003, "another-passer-by", "NONE", LATER_UNENTITLED_SAYS),
            (5004, "a-maintainer", "MEMBER", LATER_ENTITLED_SAYS),
        ]);
        let redirected = world.generation(&selected());
        let directions_bound = held.is_string() && unrelated == held && redirected != held;
        measured.insert(
            "authorized_direction_enters_the_request".to_string(),
            json!(directions_bound),
        );
        measured.insert(
            "shared".to_string(),
            json!({
                "run": ran.summary(),
                "first_prompt": first,
                "described": described,
                "branches": branches,
                "shared_head": world.shared_head,
                "generations": [held, unrelated, redirected],
            }),
        );
        launched.push(ran);

        let world = World::new(
            repaired_and_judged("satisfied"),
            Shared::Outside,
            Checks::Failing,
        );
        let outside = world.observed("run", CAPABILITY, &selected());
        let refused = outside.code == Some(2)
            && outside.stderr.contains("fiddle::factory::ineligible")
            && outside.stderr.contains("security/")
            && world.paid_or_written() == 0
            && world.record_refs().is_empty();
        qualification.push(("shared_head_outside_the_pushable_prefix_refused", refused));
        measured.insert("outside".to_string(), outside.summary());
        launched.push(outside);

        let world = World::new(
            repaired_and_judged("satisfied"),
            Shared::Under,
            Checks::Failing,
        );
        world.converse(&[
            (5001, "a-maintainer", "MEMBER", ENTITLED_SAYS),
            (5006, "a-maintainer", "MEMBER", ENTITLED_SAYS),
        ]);
        let repeated = world.observed("run", CAPABILITY, &selected());
        qualification.push((
            "identical_entitled_comments_are_two_directions",
            repeated.code == Some(0),
        ));
        measured.insert("repeated_direction".to_string(), repeated.summary());
        launched.push(repeated);

        let world = World::new(
            repaired_and_judged("satisfied"),
            Shared::Under,
            Checks::Failing,
        );
        world.seed(
            SHARED_BRANCH,
            &format!(
                "{SHARED_BODY}\n\n{ATTEMPTS_START}\nAttempts: {ATTEMPT_BOUND}\n\
                 <!-- fiddle-attempts:end -->"
            ),
        );
        let bounded = world.observed("run", CAPABILITY, &selected());
        let at_bound = bounded.code == Some(2)
            && bounded.stderr.contains("fiddle::factory::ineligible")
            && bounded.stderr.contains("attempt")
            && world.gateway.served() == 0
            && world.tracker.served() == 0
            && world.record_refs().is_empty();
        qualification.push(("attempt_bound_refuses_before_any_paid_request", at_bound));
        measured.insert("bounded".to_string(), bounded.summary());
        launched.push(bounded);

        for (checks, name) in [
            (Checks::Pending, "waiting_checks_are_retryable"),
            (Checks::Unreadable, "unreadable_checks_are_retryable"),
        ] {
            let world = World::new(repaired_and_judged("satisfied"), Shared::Under, checks);
            let waited = world.observed("run", CAPABILITY, &selected());
            let retryable = waited.code == Some(11)
                && waited.stderr.contains("fiddle::factory::facts_unavailable")
                && world.paid_or_written() == 0
                && world.record_refs().is_empty();
            qualification.push((name, retryable));
            measured.insert(name.to_string(), waited.summary());
            launched.push(waited);
        }
    }

    if cases.contains(&"counted") {
        let counted_once = |world: &World| {
            let bodies = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
            !bodies.is_empty()
                && bodies.iter().all(|body| {
                    body.starts_with(SHARED_BODY)
                        && body.contains(&format!("{ATTEMPTS_START}\nAttempts: 1\n"))
                        && !body.contains(LEGACY_SUMMARY)
                })
        };
        let world = World::new(
            repaired_and_judged("unsatisfied"),
            Shared::Under,
            Checks::Failing,
        );
        let rejected = world.observed("run", CAPABILITY, &selected());
        let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
        let held = rejected.code == Some(12)
            && described.len() == 1
            && counted_once(&world)
            && world.shared_commits() == "0"
            && filed_upstream_blocked(&world)
            && world.gateway.served() == 3;
        qualification.push(("rejected_attempt_on_a_shared_pull_request_counts", held));
        measured.insert(
            "rejected_shared".to_string(),
            json!({"run": rejected.summary(), "described": described}),
        );
        launched.push(rejected);

        let world = World::new(declining(), Shared::Under, Checks::Failing);
        let declined = world.observed("run", CAPABILITY, &selected());
        let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
        let held = declined.code == Some(0)
            && declined.payload()["terminal"] == json!("no_change")
            && described.len() == 1
            && counted_once(&world)
            && world.shared_commits() == "0"
            && world.tracker.created().len() == 1;
        qualification.push(("declined_attempt_on_a_shared_pull_request_counts", held));
        measured.insert(
            "declined_shared".to_string(),
            json!({"run": declined.summary(), "described": described}),
        );
        launched.push(declined);

        let world = World::new(
            repaired_and_judged("unsatisfied"),
            Shared::Under,
            Checks::Failing,
        );
        world.leased(SHORT_LEASE);
        let describe = world.stub.join("script").join(format!(
            "PATCH_repos_{}_pulls_{SHARED_PR}",
            REPOSITORY.replace('/', "_")
        ));
        std::fs::write(&describe, "200 1 commit_then_die").unwrap();
        let lost = world.observed("run", CAPABILITY, &selected());
        let paid = world.gateway.served();
        std::fs::remove_file(&describe).unwrap();
        let (retried, retried_held) = world.after_the_lease(&selected());
        let once = paid == 3
            && retried.code == Some(12)
            && world
                .forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"))
                .len()
                == 1
            && world.gateway.served() == paid
            && counted_once(&world);
        measured.insert(
            "lost_count_repeated".to_string(),
            json!(match once {
                true => json!(repeated_calls(&world, paid)),
                false => json!("not_settled"),
            }),
        );
        measured.insert(
            "lost_count".to_string(),
            json!({
                "lost": lost.summary(),
                "retried": retried.summary(),
                "admission_held_retries": retried_held,
                "paid_before": paid,
                "paid_after": world.gateway.served(),
                "described": world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}")),
            }),
        );
        launched.push(lost);
        launched.push(retried);

        let world = World::new(undeclared(), Shared::Under, Checks::Failing);
        let refused = world.observed("run", CAPABILITY, &selected());
        let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
        let named =
            |text: &str| text.contains("without declaring") && text.contains("UNDECLARED.md");
        let explained =
            named(&refused.stderr) && refused.payload()["rejection"].as_str().is_some_and(named);
        let held = refused.code == Some(12)
            && explained
            && described.len() == 1
            && counted_once(&world)
            && world.shared_commits() == "0"
            && filed_upstream_blocked(&world);
        qualification.push(("undeclared_edit_on_a_shared_pull_request_counts", held));
        measured.insert(
            "undeclared_shared".to_string(),
            json!({
                "run": refused.summary(),
                "described": described,
                "paid": world.gateway.served(),
            }),
        );
        launched.push(refused);

        let script: Vec<Answering> = repaired_and_judged("unsatisfied")
            .into_iter()
            .chain(repaired_and_judged("unsatisfied"))
            .collect();
        let world = World::new(script, Shared::Under, Checks::Failing);
        let first = world.observed("run", CAPABILITY, &selected());
        let moved = world.advanced(SHARED_BRANCH);
        let second = world.observed("run", CAPABILITY, &selected());
        let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
        let rose = first.code == Some(12)
            && second.code == Some(12)
            && world.gateway.served() == 6
            && described.len() == 2
            && described[0].contains(&format!("{ATTEMPTS_START}\nAttempts: 1\n"))
            && described[1].contains(&format!("{ATTEMPTS_START}\nAttempts: 2\n"));
        qualification.push(("a_moved_shared_head_counts_the_next_attempt", rose));
        measured.insert(
            "moved_head".to_string(),
            json!({
                "first": first.summary(),
                "second": second.summary(),
                "moved": moved,
                "paid": world.gateway.served(),
                "described": described,
            }),
        );
        launched.push(first);
        launched.push(second);

        let mut unknown = Vec::new();
        for (script, settled) in [(repaired_and_judged("unsatisfied"), 12), (declining(), 0)] {
            let world = World::new(script, Shared::Under, Checks::Failing);
            world.leased(SHORT_LEASE);
            let unreadable = world.stub.join("pulls_unreadable_after_a_patch");
            std::fs::write(&unreadable, "502").unwrap();
            let broke = world.observed("run", CAPABILITY, &selected());
            let paid = world.gateway.served();
            let left = world
                .claims()
                .iter()
                .filter(|claim| claim["phase"] == json!("unknown"))
                .count();
            std::fs::remove_file(&unreadable).unwrap();
            let (resumed, resumed_held) = world.after_the_lease(&selected());
            let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
            let unresolved = world
                .claims()
                .iter()
                .filter(|claim| claim["phase"] == json!("unknown"))
                .count();
            let once = left == 1
                && unresolved == 0
                && resumed.code == Some(settled)
                && world.gateway.served() == paid
                && described.len() == 1
                && counted_once(&world);
            unknown.push(match once {
                true => json!(repeated_calls(&world, paid)),
                false => json!("not_settled"),
            });
            measured.insert(
                format!("unknown_count_{settled}"),
                json!({
                    "broke": broke.summary(),
                    "resumed": resumed.summary(),
                    "admission_held_retries": resumed_held,
                    "unknown_claims_after_break": left,
                    "unknown_claims_after_resume": unresolved,
                    "paid_before": paid,
                    "paid_after": world.gateway.served(),
                    "described": described,
                }),
            );
            launched.push(broke);
            launched.push(resumed);
        }
        measured.insert("unknown_count_repeated".to_string(), json!(unknown));
    }

    if cases.contains(&"tracker-tail-failure") {
        let world = World::new(
            repaired_and_judged("satisfied"),
            Shared::None,
            Checks::Failing,
        );
        world.leased(SHORT_LEASE);
        let pulls = world
            .stub
            .join("script")
            .join(format!("POST_repos_{}_pulls", REPOSITORY.replace('/', "_")));
        std::fs::write(&pulls, "429 1 normal").unwrap();
        let failed = world.observed("run", CAPABILITY, &selected());
        let paid = world.gateway.served();
        let refs = world.record_refs();
        let held = world.generation(&selected());
        let tail_failed = failed.code == Some(11)
            && failed.stderr.contains("fiddle::factory::tail_incomplete")
            && paid == 3
            && refs.len() == 1
            && world.tracker.created().is_empty()
            && world.remediation_branches().len() == 1;
        std::fs::remove_file(&pulls).unwrap();
        let (resumed, resumed_held) = match restart {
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
        let repeated = repeated_calls(&world, paid);
        let resumed_cleanly = resumed.code == Some(0)
            && after["executed"] == json!([])
            && after["reused"] == json!(["repair"])
            && after["evaluation"]["reused"] == json!(true)
            && committed_tail(&after)
            && world.tracker.created().is_empty()
            && world.forge_writes("/pulls") == 2
            && world.record_refs() == refs
            && generation(&resumed) == held;
        measured.insert(
            "tail_repeated_model_calls".to_string(),
            json!(match tail_failed && resumed_cleanly {
                true => json!(repeated),
                false => json!("not_settled"),
            }),
        );
        measured.insert(
            "tail".to_string(),
            json!({
                "failed": failed.summary(),
                "resumed": resumed.summary(),
                "admission_held_retries": [resumed_held],
                "paid_before": paid,
                "paid_after": world.gateway.served(),
                "tail_failed": tail_failed,
                "resumed_cleanly": resumed_cleanly,
                "tracker": world.tracker.lines(),
            }),
        );
        launched.push(failed);
        launched.push(resumed);

        let world = World::new(declining(), Shared::None, Checks::Failing);
        world.leased(SHORT_LEASE);
        world.tracker.down(true);
        let failed = world.observed("run", CAPABILITY, &selected());
        let paid = world.gateway.served();
        let filing_failed = failed.code == Some(11)
            && failed.stderr.contains("fiddle::factory::tail_incomplete")
            && world.tracker.created().is_empty();
        world.tracker.down(false);
        let (resumed, resumed_held) = match restart {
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
        let created = world.tracker.created();
        let filed_once = resumed.code == Some(0)
            && resumed.payload()["terminal"] == json!("no_change")
            && created.len() == 1
            && labels_of(&created[0]) == vec![UPSTREAM_BLOCKED.to_string(), marker()];
        measured.insert(
            "declined_tail_repeated_model_calls".to_string(),
            json!(match filing_failed && filed_once {
                true => json!(repeated_calls(&world, paid)),
                false => json!("not_settled"),
            }),
        );
        measured.insert(
            "declined_tail".to_string(),
            json!({
                "failed": failed.summary(),
                "resumed": resumed.summary(),
                "admission_held_retries": [resumed_held],
                "filing_failed": filing_failed,
                "filed_once": filed_once,
                "tracker": world.tracker.lines(),
            }),
        );
        launched.push(failed);
        launched.push(resumed);

        let world = World::new(
            repaired_and_judged("satisfied"),
            Shared::Under,
            Checks::Failing,
        );
        world.leased(SHORT_LEASE);
        let describe = world.stub.join("script").join(format!(
            "PATCH_repos_{}_pulls_{SHARED_PR}",
            REPOSITORY.replace('/', "_")
        ));
        std::fs::write(&describe, "429 1 normal").unwrap();
        let broke = world.observed("run", CAPABILITY, &selected());
        let paid = world.gateway.served();
        let pushed = world.shared_commits();
        std::fs::remove_file(&describe).unwrap();
        let (healed, healed_held) = world.after_the_lease(&selected());
        let healed_cleanly = broke.code == Some(11)
            && broke.stderr.contains("fiddle::factory::tail_incomplete")
            && paid == 3
            && pushed == "1"
            && healed.code == Some(0)
            && healed.payload()["executed"] == json!([])
            && healed.payload()["reused"] == json!(["repair"])
            && world.shared_commits() == "1";
        measured.insert(
            "shared_tail_repeated_model_calls".to_string(),
            json!(match healed_cleanly {
                true => json!(repeated_calls(&world, paid)),
                false => json!("not_settled"),
            }),
        );
        measured.insert(
            "shared_tail".to_string(),
            json!({
                "broke": broke.summary(),
                "healed": healed.summary(),
                "admission_held_retries": healed_held,
                "paid_before": paid,
                "paid_after": world.gateway.served(),
                "commits_after_first_push": pushed,
                "commits_after_restart": world.shared_commits(),
            }),
        );
        launched.push(broke);
        launched.push(healed);

        let script: Vec<Answering> = repaired_and_judged("satisfied")
            .into_iter()
            .chain(repaired_and_judged("unsatisfied"))
            .chain([Answering::Always(said("satisfied"))])
            .collect();
        let world = World::new(script, Shared::None, Checks::Failing);
        world.leased(SHORT_LEASE);
        let refusing = world.remote().join("hooks").join("pre-receive");
        std::fs::write(
            &refusing,
            "#!/bin/sh\nwhile read old new name; do\n  case \"$name\" in refs/heads/security/*) exit 1 ;; esac\ndone\n",
        )
        .unwrap();
        std::fs::set_permissions(
            &refusing,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let first = world.observed("run", CAPABILITY, &selected());
        let held = world.generation(&selected());
        let paid = world.gateway.served();
        let changed = world.observed("run", CAPABILITY, &asked(SELECTED, "CRITICAL"));
        let paid_changed = world.gateway.served();
        let advisory_invalidates = first.code == Some(11)
            && changed.code == Some(12)
            && world.generation(&asked(SELECTED, "CRITICAL")) != held
            && paid == 3
            && paid_changed == paid + 3;
        let base = world.commit_rule(&format!(
            "grep -q '{PACKAGE} {FIXED}' go.mod\ngrep -q '^go 1.22$' go.mod\n"
        ));
        git(&world.clone, &["fetch", "-q", "origin", "main"]);
        world.write(&base, "trusted-host", "");
        std::fs::remove_file(&refusing).unwrap();
        let (ruled, ruled_held) = world.after_the_lease(&selected());
        let rule_invalidates = ruled.code == Some(0)
            && generation(&ruled) == held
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
                "first": first.summary(),
                "advisory": changed.summary(),
                "rule": ruled.summary(),
                "rule_admission_held_retries": ruled_held,
                "advisory_invalidates": advisory_invalidates,
                "rule_invalidates": rule_invalidates,
                "paid": world.gateway.served(),
            }),
        );
        launched.push(first);
        launched.push(changed);
        launched.push(ruled);

        let world = World::new(declining(), Shared::None, Checks::Failing);
        world
            .tracker
            .holding(LEGACY_KEY, UPSTREAM_BLOCKED, &rationale(DECLINED_NOTE));
        let adopted = world.observed("run", CAPABILITY, &selected());
        let objects = world.stored_objects();
        let legacy_adopted = adopted.code == Some(0)
            && adopted.payload()["terminal"] == json!("no_change")
            && world.tracker.created().is_empty()
            && objects.contains("\"adopted\"")
            && objects.contains(LEGACY_KEY);
        qualification.push(("legacy_filing_adopted_after_exact_match", legacy_adopted));
        measured.insert(
            "adopted".to_string(),
            json!({"run": adopted.summary(), "tracker": world.tracker.lines()}),
        );
        launched.push(adopted);

        let world = World::new(
            repaired_and_judged("satisfied"),
            Shared::None,
            Checks::Failing,
        );
        world
            .tracker
            .holding(LEGACY_KEY, NEEDS_WORK, &rationale(FIXED_NOTE));
        let mismatched = world.observed("run", CAPABILITY, &selected());
        let fixed_run_files_nothing = mismatched.code == Some(0)
            && mismatched.payload()["terminal"] == json!("finished")
            && world.tracker.created().is_empty()
            && !world.stored_objects().contains(LEGACY_KEY)
            && world.remediation_branches().len() == 1;
        qualification.push((
            "a_fixed_run_neither_files_nor_adopts_a_ticket",
            fixed_run_files_nothing,
        ));
        measured.insert(
            "mismatched".to_string(),
            json!({"run": mismatched.summary(), "tracker": world.tracker.lines()}),
        );
        launched.push(mismatched);
    }

    let world = World::new(
        repaired_and_judged("satisfied"),
        Shared::None,
        Checks::Failing,
    );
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

    let world = World::new(
        repaired_and_judged("satisfied"),
        Shared::None,
        Checks::Failing,
    );
    world.confine();
    let confined = world.observed("run", CAPABILITY, &selected());
    let confined_quiet = confined.code == Some(2)
        && (confined
            .stderr
            .contains("fiddle::factory::worker_unavailable")
            || confined
                .stderr
                .contains("fiddle::factory::confined_unfinished"))
        && world.paid_or_written() == 0
        && world.record_refs().is_empty();
    world.write(&world.base, "trusted-host", "");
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
        measured["shared_tail_repeated_model_calls"],
        json!(0),
        "{measured:#}"
    );
    assert_eq!(
        measured["declined_tail_repeated_model_calls"],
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
        measured["authorized_direction_enters_the_request"],
        json!(true),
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

#[test]
fn every_attempt_on_a_shared_pull_request_counts_once() {
    let measured = exercise(json!({"cases":["counted"]}));
    println!("{measured:#}");
    assert_eq!(
        measured["qualification_and_review_preserved"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["lost_count_repeated"], json!(0), "{measured:#}");
    assert_eq!(
        measured["unknown_count_repeated"],
        json!([0, 0]),
        "{measured:#}"
    );
    assert_eq!(measured["secrets_printed"], json!(false), "{measured:#}");
}

#[test]
fn a_declined_filing_resolves_its_lost_answer_from_a_fresh_checkout() {
    let world = World::new(declining(), Shared::None, Checks::Failing);
    world.leased(SHORT_LEASE);
    world.tracker.lose_create_answer();
    let first = world.observed("run", CAPABILITY, &selected());
    assert_eq!(world.tracker.created().len(), 1, "{:?}", first.summary());
    assert_eq!(world.gateway.served(), 1);
    let refs = world.record_refs();
    assert_eq!(refs.len(), 1);
    let record: Value = serde_json::from_str(&said_by_git(
        &world.remote(),
        &["show", &format!("{}:record.json", refs[0])],
    ))
    .unwrap();
    let claims = record["claims"].as_array().unwrap();
    assert_eq!(
        claims.len(),
        1,
        "the declined filing needs a durable claim: {record}"
    );
    assert_eq!(claims[0]["phase"], json!("unknown"));
    std::fs::remove_dir_all(&world.clone).unwrap();
    git(
        world.dir.path(),
        &["clone", "-q", path(&world.remote()), path(&world.clone)],
    );
    let (resumed, _) = world.after_the_lease(&selected());
    assert_eq!(resumed.code, Some(0), "{:?}", resumed.summary());
    assert_eq!(world.tracker.created().len(), 1);
    assert_eq!(world.gateway.served(), 1);
    let record: Value = serde_json::from_str(&said_by_git(
        &world.remote(),
        &["show", &format!("{}:record.json", refs[0])],
    ))
    .unwrap();
    assert_eq!(record["claims"][0]["phase"], json!("committed"));
}

#[test]
fn a_shared_publication_resumes_from_a_checkout_without_the_pushed_candidate() {
    let world = World::new(
        repaired_and_judged("satisfied"),
        Shared::Under,
        Checks::Failing,
    );
    world.leased(SHORT_LEASE);
    let describe = world.stub.join("script").join(format!(
        "PATCH_repos_{}_pulls_{SHARED_PR}",
        REPOSITORY.replace('/', "_")
    ));
    std::fs::write(&describe, "429 1 normal").unwrap();
    let first = world.observed("run", CAPABILITY, &selected());
    assert_eq!(first.code, Some(11), "{:?}", first.summary());
    assert_eq!(world.gateway.served(), 3);
    assert_eq!(world.shared_commits(), "1");
    std::fs::remove_file(&describe).unwrap();
    std::fs::remove_dir_all(&world.clone).unwrap();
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
    std::thread::sleep(std::time::Duration::from_secs(11));
    let (resumed, _) = world.after_the_lease(&selected());
    assert_eq!(resumed.code, Some(0), "{:?}", resumed.summary());
    assert_eq!(
        world.gateway.served(),
        3,
        "the fresh checkout must reuse the retained repair"
    );
    assert_eq!(resumed.payload()["executed"], json!([]));
    assert_eq!(world.shared_commits(), "1");
}

#[test]
fn declined_advisories_preserve_the_legacy_disposition_and_filing_identity() {
    let legacy = World::new(declining(), Shared::None, Checks::Failing);
    let observed = World::new(declining(), Shared::None, Checks::Failing);
    let before = legacy.legacy();
    let after = observed.observed("run", CAPABILITY, &selected());
    assert_eq!(before.code, Some(0), "{:?}", before.summary());
    assert_eq!(after.code, before.code, "{:?}", after.summary());
    assert_eq!(legacy.gateway.served(), 1);
    assert_eq!(observed.gateway.served(), 1);
    let old_issues = legacy.tracker.created();
    let new_issues = observed.tracker.created();
    assert_eq!(old_issues.len(), 1, "{:?}", before.summary());
    assert_eq!(new_issues.len(), 1);
    assert_eq!(labels_of(&new_issues[0]), labels_of(&old_issues[0]));
    assert_eq!(
        new_issues[0]["fields"]["summary"],
        old_issues[0]["fields"]["summary"]
    );
    assert_eq!(
        old_issues[0]["fields"]["description"],
        adf("no rescan was compared, so the repair is unproved")
    );
    assert_eq!(
        new_issues[0]["fields"]["description"],
        adf(&rationale(DECLINED_NOTE))
    );
    assert!(legacy.remediation_branches().is_empty());
    assert!(observed.remediation_branches().is_empty());
    assert!(legacy.record_refs().is_empty());
}

#[test]
fn checks_are_read_in_the_legacy_order_on_a_shared_pull_request() {
    let legacy = World::new(declining(), Shared::Under, Checks::FailingAndPending);
    let observed = World::new(declining(), Shared::Under, Checks::FailingAndPending);
    let before = legacy.legacy();
    let after = observed.observed("run", CAPABILITY, &selected());
    let counted = |world: &World| {
        let bodies = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
        bodies.len() == 1 && bodies[0].contains(&format!("{ATTEMPTS_START}\nAttempts: 1\n"))
    };
    let blamed_attempted = before.code == Some(0)
        && after.code == Some(0)
        && after.payload()["terminal"] == json!("no_change")
        && legacy.gateway.served() == 1
        && observed.gateway.served() == 1
        && counted(&legacy)
        && counted(&observed);
    let bounded_body = format!(
        "{SHARED_BODY}\n\n{ATTEMPTS_START}\nAttempts: {ATTEMPT_BOUND}\n<!-- fiddle-attempts:end -->"
    );
    let legacy_bound = World::new(vec![], Shared::Under, Checks::Pending);
    let observed_bound = World::new(vec![], Shared::Under, Checks::Pending);
    legacy_bound.seed(SHARED_BRANCH, &bounded_body);
    observed_bound.seed(SHARED_BRANCH, &bounded_body);
    let bound_before = legacy_bound.legacy();
    let bound_after = observed_bound.observed("run", CAPABILITY, &selected());
    let bound_first = bound_before.code == Some(0)
        && bound_before.payload()["disposition"]["reason"] == json!("attempt_bound_reached")
        && bound_after.code == Some(2)
        && bound_after.stderr.contains("fiddle::factory::ineligible")
        && bound_after.stderr.contains("attempt bound is reached")
        && legacy_bound.gateway.served() == 0
        && observed_bound.gateway.served() == 0
        && legacy_bound
            .forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"))
            .is_empty()
        && observed_bound
            .forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"))
            .is_empty()
        && observed_bound.record_refs().is_empty();
    let legacy_asked = World::new(declining(), Shared::Under, Checks::Pending);
    let observed_asked = World::new(declining(), Shared::Under, Checks::Pending);
    legacy_asked.request_changes(ENTITLED_SAYS);
    observed_asked.request_changes(ENTITLED_SAYS);
    let asked_before = legacy_asked.legacy();
    let asked_after = observed_asked.observed("run", CAPABILITY, &selected());
    let asked_attempted = asked_before.code == Some(0)
        && asked_after.code == Some(0)
        && asked_after.payload()["terminal"] == json!("no_change")
        && legacy_asked.gateway.served() == 1
        && observed_asked.gateway.served() == 1
        && counted(&legacy_asked)
        && counted(&observed_asked);
    let measured = json!({
        "asked_legacy": asked_before.summary(),
        "asked_observed": asked_after.summary(),
        "asked_paid": [legacy_asked.gateway.served(), observed_asked.gateway.served()],
        "asked_attempted": asked_attempted,
        "blamed_legacy": before.summary(),
        "blamed_observed": after.summary(),
        "blamed_paid": [legacy.gateway.served(), observed.gateway.served()],
        "blamed_described": [
            legacy.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}")),
            observed.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}")),
        ],
        "bound_legacy": bound_before.summary(),
        "bound_observed": bound_after.summary(),
        "blamed_attempted": blamed_attempted,
        "bound_first": bound_first,
    });
    println!("{measured:#}");
    assert_eq!(
        [blamed_attempted, bound_first, asked_attempted],
        [true, true, true],
        "{measured:#}"
    );
}

#[test]
fn a_count_lost_at_the_last_attempt_resolves_on_restart() {
    let mut resolved = Vec::new();
    let mut measured = serde_json::Map::new();
    for (script, settled) in [(repaired_and_judged("unsatisfied"), 12), (declining(), 0)] {
        let world = World::new(script, Shared::Under, Checks::Failing);
        world.seed(
            SHARED_BRANCH,
            &format!(
                "{SHARED_BODY}\n\n{ATTEMPTS_START}\nAttempts: {}\n<!-- fiddle-attempts:end -->",
                ATTEMPT_BOUND - 1
            ),
        );
        world.leased(SHORT_LEASE);
        let unreadable = world.stub.join("pulls_unreadable_after_a_patch");
        std::fs::write(&unreadable, "502").unwrap();
        let broke = world.observed("run", CAPABILITY, &selected());
        let paid = world.gateway.served();
        let unknown = |world: &World| {
            world
                .claims()
                .iter()
                .filter(|claim| claim["phase"] == json!("unknown"))
                .count()
        };
        let left = unknown(&world);
        std::fs::remove_file(&unreadable).unwrap();
        let (resumed, held) = world.after_the_lease(&selected());
        let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
        let once = left == 1
            && resumed.code == Some(settled)
            && unknown(&world) == 0
            && world.gateway.served() == paid
            && described.len() == 1
            && described[0].contains(&format!("{ATTEMPTS_START}\nAttempts: {ATTEMPT_BOUND}\n"));
        resolved.push(once);
        measured.insert(
            format!("settled_{settled}"),
            json!({
                "broke": broke.summary(),
                "resumed": resumed.summary(),
                "admission_held_retries": held,
                "unknown_after_break": left,
                "unknown_after_resume": unknown(&world),
                "paid": [paid, world.gateway.served()],
                "described": described,
            }),
        );
    }
    measured.insert("resolved".to_string(), json!(resolved));
    let mut changed = Vec::new();
    for (state, conclusion, exit, said) in [
        (
            "in_progress",
            Value::Null,
            11,
            "fiddle::factory::facts_unavailable",
        ),
        ("completed", json!("success"), 2, "attempt bound is reached"),
    ] {
        let world = World::new(
            repaired_and_judged("unsatisfied"),
            Shared::Under,
            Checks::Failing,
        );
        world.seed(
            SHARED_BRANCH,
            &format!(
                "{SHARED_BODY}\n\n{ATTEMPTS_START}\nAttempts: {}\n<!-- fiddle-attempts:end -->",
                ATTEMPT_BOUND - 1
            ),
        );
        world.leased(SHORT_LEASE);
        let unreadable = world.stub.join("pulls_unreadable_after_a_patch");
        std::fs::write(&unreadable, "502").unwrap();
        let broke = world.observed("run", CAPABILITY, &selected());
        let paid = world.gateway.served();
        std::fs::remove_file(&unreadable).unwrap();
        std::fs::write(
            world.stub.join("checks_seed"),
            json!([{
                "name": FAILED_CHECK,
                "status": state,
                "conclusion": conclusion,
                "head_sha": world.shared_head,
            }])
            .to_string(),
        )
        .unwrap();
        let (resumed, _) = world.after_the_lease(&selected());
        let unknown = world
            .claims()
            .iter()
            .filter(|claim| claim["phase"] == json!("unknown"))
            .count();
        let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
        let legacy = world.legacy();
        let held = resumed.code == Some(exit)
            && resumed.stderr.contains(said)
            && unknown == 1
            && world.gateway.served() == paid
            && described.len() == 1
            && legacy.code == Some(0)
            && legacy.payload()["disposition"]["reason"] == json!("attempt_bound_reached");
        changed.push(held);
        measured.insert(
            format!("changed_{state}"),
            json!({
                "broke": broke.summary(),
                "resumed": resumed.summary(),
                "legacy": legacy.summary(),
                "unknown_after_resume": unknown,
                "paid": [paid, world.gateway.served()],
                "described": described,
            }),
        );
    }
    measured.insert("changed_checks_pinned".to_string(), json!(changed));
    let lost = |world: &World| {
        world.seed(
            SHARED_BRANCH,
            &format!(
                "{SHARED_BODY}\n\n{ATTEMPTS_START}\nAttempts: {}\n<!-- fiddle-attempts:end -->",
                ATTEMPT_BOUND - 1
            ),
        );
        world.leased(SHORT_LEASE);
        let unreadable = world.stub.join("pulls_unreadable_after_a_patch");
        std::fs::write(&unreadable, "502").unwrap();
        let broke = world.observed("run", CAPABILITY, &selected());
        std::fs::remove_file(&unreadable).unwrap();
        (broke, world.gateway.served())
    };
    let unknown = |world: &World| {
        world
            .claims()
            .iter()
            .filter(|claim| claim["phase"] == json!("unknown"))
            .count()
    };
    let world = World::new(
        repaired_and_judged("unsatisfied"),
        Shared::Under,
        Checks::Failing,
    );
    let (broke, paid) = lost(&world);
    world.converse(&[
        (5001, "a-maintainer", "MEMBER", ENTITLED_SAYS),
        (5002, "a-passer-by", "NONE", UNENTITLED_SAYS),
        (5003, "another-passer-by", "NONE", LATER_UNENTITLED_SAYS),
    ]);
    let (resumed, _) = world.after_the_lease(&selected());
    let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
    let left = unknown(&world);
    let legacy = world.legacy();
    let outsider_pinned = resumed.code == Some(2)
        && resumed.stderr.contains("attempt bound is reached")
        && left == 1
        && world.gateway.served() == paid
        && described.len() == 1
        && legacy.code == Some(0)
        && legacy.payload()["disposition"]["reason"] == json!("attempt_bound_reached");
    measured.insert(
        "outsider".to_string(),
        json!({
            "broke": broke.summary(),
            "resumed": resumed.summary(),
            "legacy": legacy.summary(),
            "unknown_after_resume": left,
            "paid": [paid, world.gateway.served()],
            "described": described,
        }),
    );
    measured.insert("outsider_pinned".to_string(), json!(outsider_pinned));
    let world = World::new(
        repaired_and_judged("unsatisfied"),
        Shared::Under,
        Checks::Pending,
    );
    world.request_changes(ENTITLED_SAYS);
    let (broke, paid) = lost(&world);
    let (resumed, _) = world.after_the_lease(&selected());
    let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
    let asked_pending_resolved = broke.code != Some(2)
        && resumed.code == Some(12)
        && unknown(&world) == 0
        && world.gateway.served() == paid
        && described.len() == 1
        && described[0].contains(&format!("{ATTEMPTS_START}\nAttempts: {ATTEMPT_BOUND}\n"));
    measured.insert(
        "asked_pending".to_string(),
        json!({
            "broke": broke.summary(),
            "resumed": resumed.summary(),
            "paid": [paid, world.gateway.served()],
            "described": described,
        }),
    );
    measured.insert(
        "asked_pending_resolved".to_string(),
        json!(asked_pending_resolved),
    );
    let measured = Value::Object(measured);
    println!("{measured:#}");
    assert_eq!(measured["resolved"], json!([true, true]), "{measured:#}");
    assert_eq!(
        measured["changed_checks_pinned"],
        json!([true, true]),
        "{measured:#}"
    );
    assert_eq!(measured["outsider_pinned"], json!(true), "{measured:#}");
    assert_eq!(
        measured["asked_pending_resolved"],
        json!(true),
        "{measured:#}"
    );
}

#[test]
fn a_passing_shared_pull_request_with_nothing_asked_is_not_attempted() {
    let legacy = World::new(vec![], Shared::Under, Checks::Passing);
    let observed = World::new(vec![], Shared::Under, Checks::Passing);
    let before = legacy.legacy();
    let after = observed.observed("run", CAPABILITY, &selected());
    let legacy_quiet = before.code == Some(0)
        && legacy.gateway.served() == 0
        && legacy
            .forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"))
            .is_empty()
        && legacy.tracker.created().is_empty();
    let observed_quiet = after.code == Some(2)
        && after.stderr.contains("fiddle::factory::ineligible")
        && after.stderr.contains("blame nothing")
        && observed.gateway.served() == 0
        && observed
            .forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"))
            .is_empty()
        && observed.tracker.created().is_empty()
        && observed.record_refs().is_empty();
    let script: Vec<Answering> = repaired_and_judged("unsatisfied");
    let world = World::new(script, Shared::Under, Checks::Passing);
    world.request_changes(ENTITLED_SAYS);
    let asked = world.observed("run", CAPABILITY, &selected());
    let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
    let answered = asked.code == Some(12)
        && world.gateway.served() == 3
        && described.len() == 1
        && described[0].contains(&format!("{ATTEMPTS_START}\nAttempts: 1\n"));
    let measured = json!({
        "legacy": before.summary(),
        "legacy_reason": before.payload()["disposition"]["reason"],
        "observed": after.summary(),
        "asked": asked.summary(),
        "asked_paid": world.gateway.served(),
        "asked_described": described,
        "legacy_quiet": legacy_quiet,
        "observed_quiet": observed_quiet,
        "asked_answered": answered,
    });
    println!("{measured:#}");
    assert_eq!(
        [legacy_quiet, observed_quiet, answered],
        [true, true, true],
        "{measured:#}"
    );
}

#[test]
fn unsettled_or_unreadable_checks_stop_both_routes_before_paid_work() {
    for checks in [Checks::Pending, Checks::Unreadable] {
        let legacy = World::new(vec![], Shared::Under, checks);
        let observed = World::new(vec![], Shared::Under, checks);
        let before = legacy.legacy();
        let after = observed.observed("run", CAPABILITY, &selected());
        let (legacy_exit, legacy_reason) = match checks {
            Checks::Pending => (0, "nothing_to_do"),
            Checks::Unreadable => (11, "checks_unreadable"),
            Checks::Failing | Checks::FailingAndPending | Checks::Passing => unreachable!(),
        };
        assert_eq!(before.code, Some(legacy_exit), "{:?}", before.summary());
        assert_eq!(
            before.payload()["disposition"]["reason"],
            json!(legacy_reason)
        );
        assert_eq!(after.code, Some(11), "{:?}", after.summary());
        assert!(after.stderr.contains("facts_unavailable"));
        assert_eq!(legacy.gateway.served(), 0);
        assert_eq!(observed.gateway.served(), 0);
        assert!(legacy.tracker.created().is_empty());
        assert!(observed.tracker.created().is_empty());
        assert_eq!(legacy.shared_commits(), "0");
        assert_eq!(observed.shared_commits(), "0");
        assert!(observed.record_refs().is_empty());
    }
}

const QUESTION: &str =
    "should the bump also cover the indirect requirement, or only the direct one?";

fn asking() -> Vec<Answering> {
    vec![Answering::Always(said(
        &json!({
            "changed_files": [],
            "summary": "the advisory can be cleared two ways, and the request does not say which",
            "claimed_complete": false,
            "findings": [{"cve": SELECTED, "attempted": false, "note": "waiting on the question"}],
            "stopped_by_this_question": QUESTION,
        })
        .to_string(),
    ))]
}

#[test]
fn a_stopping_question_suspends_the_observed_run_as_needs_input_and_pushes_nothing() {
    let world = World::new(asking(), Shared::Under, Checks::Failing);
    let branches_before = world.remediation_branches();
    let run = world.observed("run", CAPABILITY, &selected());
    let payload = run.payload();

    assert_eq!(run.code, Some(10), "{:#}", run.summary());
    assert_eq!(
        payload["terminal"],
        json!("needs_input"),
        "{:#}",
        run.summary()
    );
    assert_eq!(
        payload["suspension"]["reason"],
        json!("needs_input"),
        "{:#}",
        run.summary()
    );
    assert!(
        world.stored_objects().contains(QUESTION),
        "the retained output in the record carries the question: {:#}",
        run.summary()
    );
    assert!(
        payload["suspension"]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains(QUESTION)),
        "the suspension names the question: {:#}",
        run.summary()
    );
    asked_on_the_pull_request(&world, &run);
    assert_eq!(world.forge_writes("/pulls"), 0, "no pull request is opened");
    assert_eq!(
        world.remediation_branches(),
        branches_before,
        "nothing is pushed"
    );
    assert!(world.tracker.created().is_empty(), "no ticket is filed");
    assert_eq!(world.gateway.served(), 1);
    assert!(!printed(&[&run]), "no secret is printed");
}

fn asked_on_the_pull_request(world: &World, run: &Launched) {
    let answered = world.forge_bodies("POST", &format!("/issues/{SHARED_PR}/comments"));
    assert_eq!(
        answered.len(),
        1,
        "the question is posted once on the shared pull request: {answered:?} {:#}",
        run.summary()
    );
    assert!(
        answered[0].contains(QUESTION)
            && answered[0].contains("<!-- fiddle:answered v1 reviews= comments=5001,5002 -->"),
        "the answer quotes the question and marks the conversation it answers: {}",
        answered[0]
    );
    let described = world.forge_bodies("PATCH", &format!("/pulls/{SHARED_PR}"));
    assert!(
        described.len() == 1
            && described[0].starts_with(SHARED_BODY)
            && described[0].contains(&format!("{ATTEMPTS_START}\nAttempts: 1\n")),
        "the question counts against the attempt bound: {described:?}"
    );
}

fn asking_with_a_change() -> Vec<Answering> {
    vec![
        usage(calls(
            "write_file",
            json!({"path": "go.mod", "contents": manifest(FIXED)}),
        )),
        said(
            &json!({
                "changed_files": ["go.mod"],
                "summary": "bumped the direct requirement, and the indirect one is still open",
                "claimed_complete": false,
                "findings": [{"cve": SELECTED, "attempted": true, "note": "waiting on the question"}],
                "stopped_by_this_question": QUESTION,
            })
            .to_string(),
        ),
    ]
    .into_iter()
    .map(Answering::Always)
    .collect()
}

#[test]
fn a_question_that_comes_with_a_change_suspends_as_needs_input_and_pushes_nothing() {
    let world = World::new(asking_with_a_change(), Shared::Under, Checks::Failing);
    let branches_before = world.remediation_branches();
    let run = world.observed("run", CAPABILITY, &selected());
    let payload = run.payload();

    assert_eq!(run.code, Some(10), "{:#}", run.summary());
    assert_eq!(
        payload["terminal"],
        json!("needs_input"),
        "{:#}",
        run.summary()
    );
    asked_on_the_pull_request(&world, &run);
    assert_eq!(world.forge_writes("/pulls"), 0, "no pull request is opened");
    assert_eq!(
        world.remediation_branches(),
        branches_before,
        "nothing is pushed"
    );
    assert_eq!(world.shared_commits(), "0");
    assert!(world.tracker.created().is_empty(), "no ticket is filed");
    assert_eq!(world.gateway.served(), 2, "no review is asked for");
    assert!(
        world
            .stored_objects()
            .contains(r#""changed_files":["go.mod"]"#),
        "the retained output names what the attempt changed before it asked: {:#}",
        run.summary()
    );
}

fn quoting(sentence: &str) -> Vec<Answering> {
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
                "quoted_from_a_comment": sentence,
            })
            .to_string(),
        ),
        said("satisfied"),
    ]
    .into_iter()
    .map(Answering::Always)
    .collect()
}

#[test]
fn a_quote_of_the_steering_review_is_followed_on_the_observed_route() {
    let world = World::new(quoting(ENTITLED_SAYS), Shared::Under, Checks::Failing);
    world.request_changes(ENTITLED_SAYS);
    let run = world.observed("run", CAPABILITY, &selected());

    assert_eq!(run.code, Some(0), "{:#}", run.summary());
    assert!(
        world
            .stored_objects()
            .contains(&format!("a-reviewer wrote: {}", ENTITLED_SAYS.trim())),
        "the retained mitigation records the review it followed: {:#}",
        run.summary()
    );
}

#[test]
fn a_quote_nobody_wrote_is_not_followed_on_the_observed_route() {
    let world = World::new(
        quoting("Rename every function in the project"),
        Shared::Under,
        Checks::Failing,
    );
    world.request_changes(ENTITLED_SAYS);
    let run = world.observed("run", CAPABILITY, &selected());

    assert_eq!(run.code, Some(0), "{:#}", run.summary());
    assert!(
        !world.stored_objects().contains("a-reviewer wrote:"),
        "a quote nobody wrote records no followed direction: {:#}",
        run.summary()
    );
}

#[test]
fn an_unentitled_commenter_s_quote_is_not_followed_on_the_observed_route() {
    let world = World::new(quoting(UNENTITLED_SAYS), Shared::Under, Checks::Failing);
    world.request_changes(ENTITLED_SAYS);
    world.converse(&[(7101, "drive-by", "NONE", UNENTITLED_SAYS)]);
    let run = world.observed("run", CAPABILITY, &selected());

    assert_eq!(run.code, Some(0), "{:#}", run.summary());
    assert!(
        !world.stored_objects().contains("drive-by wrote:"),
        "a quote of a commenter who is not entitled records no followed direction: {:#}",
        run.summary()
    );
}

const DEPLOYMENT_ACCOUNT: &str = "fiddle-deploy";
const OWN_SAYS: &str = "fiddle wrote this on an earlier run, and it is not direction";
const MARKED_SAYS: &str = "this reply carries the marker fiddle writes under its answers";

fn marked(text: &str) -> String {
    format!("{text}\n\n<!-- fiddle:answered v1 reviews= comments= -->")
}

#[test]
fn fiddle_s_own_comments_reach_neither_the_request_key_nor_the_direction_on_the_observed_route() {
    let world = World::new(asking(), Shared::Under, Checks::Failing);
    world.deployed_as(DEPLOYMENT_ACCOUNT);
    let people = [
        (5001, "a-maintainer", "MEMBER", ENTITLED_SAYS.to_string()),
        (5002, "a-passer-by", "NONE", UNENTITLED_SAYS.to_string()),
    ];
    let with_fiddle = [
        (5003, DEPLOYMENT_ACCOUNT, "MEMBER", OWN_SAYS.to_string()),
        (5004, "another-app", "MEMBER", marked(MARKED_SAYS)),
    ];
    let a_person = [(
        5005,
        "a-reviewer",
        "MEMBER",
        LATER_ENTITLED_SAYS.to_string(),
    )];
    let held = |comments: &[&[(u64, &str, &str, String)]]| {
        let listed: Vec<(u64, &str, &str, &str)> = comments
            .iter()
            .flat_map(|it| it.iter())
            .map(|(id, login, association, body)| (*id, *login, *association, body.as_str()))
            .collect();
        world.converse(&listed);
        world.generation(&selected())
    };

    let people_only = held(&[&people]);
    let fiddle_beside = held(&[&people, &with_fiddle]);
    let a_person_beside = held(&[&people, &with_fiddle, &a_person]);

    assert!(!people_only.is_null(), "inspect names a generation");
    assert_eq!(
        fiddle_beside, people_only,
        "fiddle's own comment and a marked comment do not move the request key"
    );
    assert_ne!(
        a_person_beside, fiddle_beside,
        "a person's comment beside fiddle's own still moves the request key"
    );

    let run = world.observed("run", CAPABILITY, &selected());
    assert_eq!(run.code, Some(10), "{:#}", run.summary());
    let prompts = world.prompts();
    let repair: Vec<&String> = prompts
        .iter()
        .filter(|body| !body.contains(VERDICT_NEEDLE))
        .collect();
    assert!(!repair.is_empty(), "the run asked the model");
    for body in &repair {
        let (direction, earlier) = framed(body);
        assert!(
            direction.contains(ENTITLED_SAYS) && direction.contains(LATER_ENTITLED_SAYS),
            "the people's comments beside fiddle's own reach the prompt as direction: {body}"
        );
        assert!(
            !direction.contains(OWN_SAYS) && !direction.contains(MARKED_SAYS),
            "fiddle's own comment and a marked comment are not direction: {body}"
        );
        assert!(
            earlier.contains(MARKED_SAYS) && !body.contains(OWN_SAYS),
            "a marked comment is earlier context, and an unmarked one of the account is not \
             sent: {body}"
        );
    }
}

fn asking_twice() -> Vec<Answering> {
    asking().into_iter().chain(asking()).collect()
}

fn asked_twice(world: &World) -> (Launched, Launched) {
    let first = world.observed("run", CAPABILITY, &selected());
    let second = world.observed("run", CAPABILITY, &selected());
    assert_eq!(first.code, Some(10), "{:#}", first.summary());
    let posted = world.forge_bodies("POST", &format!("/issues/{SHARED_PR}/comments"));
    assert_eq!(
        posted.len(),
        1,
        "two runs on one pull request post one question: {posted:?} {:#}",
        second.summary()
    );
    assert_eq!(
        generation(&second),
        generation(&first),
        "the second run continues the first run's generation: {:#}",
        second.summary()
    );
    (first, second)
}

#[test]
fn two_observed_runs_under_the_deployment_account_post_one_question() {
    let world = World::new(asking_twice(), Shared::Under, Checks::Failing);
    world.deployed_as(DEPLOYMENT_ACCOUNT);
    world.posting_as(DEPLOYMENT_ACCOUNT, "MEMBER", "User");
    let (_, second) = asked_twice(&world);
    assert!(!printed(&[&second]), "no secret is printed");
}

#[test]
fn two_observed_runs_under_an_unentitled_bot_post_one_question() {
    let world = World::new(asking_twice(), Shared::Under, Checks::Failing);
    world.posting_as("fiddle[bot]", "NONE", "Bot");
    let (_, second) = asked_twice(&world);
    assert!(!printed(&[&second]), "no secret is printed");
}

const ANSWER_SAYS: &str = "cover the indirect requirement too, in the same commit";

#[test]
fn a_person_s_answer_to_fiddle_s_question_is_read_with_the_direction_it_answers() {
    let world = World::new(asking_twice(), Shared::Under, Checks::Failing);
    world.deployed_as(DEPLOYMENT_ACCOUNT);
    world.posting_as(DEPLOYMENT_ACCOUNT, "MEMBER", "User");
    let first = world.observed("run", CAPABILITY, &selected());
    assert_eq!(first.code, Some(10), "{:#}", first.summary());
    world.converse(&[
        (5001, "a-maintainer", "MEMBER", ENTITLED_SAYS),
        (5002, "a-passer-by", "NONE", UNENTITLED_SAYS),
        (5006, "a-maintainer", "MEMBER", ANSWER_SAYS),
    ]);
    let second = world.observed("run", CAPABILITY, &selected());

    assert_ne!(
        generation(&second),
        generation(&first),
        "a person's answer moves the request key: {:#}",
        second.summary()
    );
    let unasked = World::new(asking(), Shared::Under, Checks::Failing);
    unasked.deployed_as(DEPLOYMENT_ACCOUNT);
    unasked.converse(&[
        (5001, "a-maintainer", "MEMBER", ENTITLED_SAYS),
        (5002, "a-passer-by", "NONE", UNENTITLED_SAYS),
        (5006, "a-maintainer", "MEMBER", ANSWER_SAYS),
    ]);
    assert_eq!(
        generation(&second),
        unasked.generation(&selected()),
        "fiddle's question beside the answer does not move the request key: {:#}",
        second.summary()
    );
    let prompts = world.prompts();
    assert_eq!(prompts.len(), 2, "each run asks the model once");
    let (direction, earlier) = framed(&prompts[1]);
    assert!(
        direction.contains(ANSWER_SAYS) && direction.contains(ENTITLED_SAYS),
        "the answer reaches the model as direction, with the direction it answers: {}",
        prompts[1]
    );
    assert!(
        earlier.contains(QUESTION),
        "fiddle's question reaches the model in the earlier frame: {}",
        prompts[1]
    );
    assert!(
        !direction.contains(QUESTION) && prompts[1].matches(QUESTION).count() == 1,
        "fiddle's question is not read back as current direction: {}",
        prompts[1]
    );
}

const DIRECTION_OPENS: &str = "People have written on the pull request this run is adding to.";
const EARLIER_OPENS: &str = "Before the direction above, this was written on the pull request";
const SCOPE_OPENS: &str = "Name every file you change";

fn framed(prompt: &str) -> (&str, &str) {
    let at = |needle: &str| {
        prompt
            .find(needle)
            .unwrap_or_else(|| panic!("the prompt holds `{needle}`: {prompt}"))
    };
    let (direction, earlier, scope) = (at(DIRECTION_OPENS), at(EARLIER_OPENS), at(SCOPE_OPENS));
    assert!(
        direction < earlier && earlier < scope,
        "the earlier frame follows the direction and precedes the scope rules: {prompt}"
    );
    (&prompt[direction..earlier], &prompt[earlier..scope])
}

const SWEEP: &str = "fiddle.cve_sweep";

impl World {
    fn swept(&self, input: &str) -> Launched {
        self.launch(&[
            "run",
            REFERENCE,
            "--capability",
            SWEEP,
            "--input",
            input,
            "--json",
        ])
    }

    fn reports(&self) -> std::path::PathBuf {
        self.dir.path().join("reports")
    }

    fn scan_file(&self, document: &Value) -> String {
        let at = self.dir.path().join("sweep-scan.json");
        std::fs::write(&at, document.to_string()).unwrap();
        json!({"scan": at}).to_string()
    }
}

#[test]
fn a_sweep_refuses_a_scan_it_cannot_read_before_any_run() {
    let world = World::new(
        repaired_and_judged("satisfied"),
        Shared::Under,
        Checks::Failing,
    );
    let missing = world.dir.path().join("no-such-scan.json");
    let run = world.swept(&json!({"scan": missing}).to_string());
    assert_eq!(run.code, Some(2), "{:#}", run.summary());
    assert!(
        run.stderr.contains("no-such-scan.json"),
        "{:#}",
        run.summary()
    );
    assert_eq!(world.gateway.served(), 0, "no unit asked the model");
    assert!(
        !world.reports().join("verdicts.json").exists(),
        "a refused sweep writes no report"
    );
    assert!(!printed(&[&run]), "no secret is printed");
}

#[test]
fn a_sweep_over_one_selected_advisory_runs_once_and_writes_no_row_for_its_fix() {
    let world = World::new(
        repaired_and_judged("satisfied"),
        Shared::Under,
        Checks::Failing,
    );
    let run = world.swept(&world.scan_file(&scan("HIGH")));
    let payload = run.payload();
    assert_eq!(
        payload["advisories"].as_array().map(Vec::len),
        Some(1),
        "{:#}",
        run.summary()
    );
    assert_eq!(
        payload["advisories"][0]["advisory"],
        json!(SELECTED),
        "{:#}",
        run.summary()
    );
    let verdicts: Value =
        serde_json::from_slice(&std::fs::read(world.reports().join("verdicts.json")).unwrap())
            .unwrap();
    assert_eq!(
        payload["advisories"][0]["settled"],
        json!("fixed"),
        "{:#}",
        run.summary()
    );
    assert_eq!(run.code, Some(0), "{:#}", run.summary());
    assert_eq!(
        verdicts,
        json!([]),
        "a fix that landed writes no row, as the legacy route writes none"
    );
    assert!(world.gateway.served() > 0, "the one unit asked the model");
    assert!(!printed(&[&run]), "no secret is printed");
}

#[test]
fn a_fixed_advisory_files_no_ticket_and_a_declined_one_files_its_legacy_ticket() {
    let fixed = World::new(
        repaired_and_judged("satisfied"),
        Shared::None,
        Checks::Failing,
    );
    let published = fixed.observed("run", CAPABILITY, &selected());
    let declined = World::new(declining(), Shared::None, Checks::Failing);
    let blocked = declined.observed("run", CAPABILITY, &selected());
    let refusing = World::new(
        repaired_and_judged("unsatisfied"),
        Shared::None,
        Checks::Failing,
    );
    let refused = refusing.observed("run", CAPABILITY, &selected());
    assert_eq!(refused.code, Some(12), "{:#}", refused.summary());
    assert!(
        filed_upstream_blocked(&refusing),
        "an advisory still open after its candidate is refused files its legacy ticket too: {:#}",
        json!(refusing.tracker.created())
    );
    assert_eq!(published.code, Some(0), "{:#}", published.summary());
    assert_eq!(
        published.payload()["terminal"],
        json!("finished"),
        "{:#}",
        published.summary()
    );
    assert_eq!(
        fixed.remediation_branches().len(),
        1,
        "the fix was published, so this run is about a fix that landed"
    );
    assert_eq!(
        fixed.tracker.created(),
        Vec::<Value>::new(),
        "a fix that landed files no ticket, as the legacy route files none"
    );
    assert_eq!(blocked.code, Some(0), "{:#}", blocked.summary());
    let created = declined.tracker.created();
    assert_eq!(created.len(), 1, "{:#}", blocked.summary());
    assert_eq!(
        labels_of(&created[0]),
        vec![UPSTREAM_BLOCKED.to_string(), marker()],
        "an advisory still open files its legacy ticket"
    );
    assert!(
        !printed(&[&published, &blocked, &refused]),
        "no secret is printed"
    );
}

fn without_optional_findings(shapes: &Value) -> Value {
    let mut shapes = shapes.clone();
    if let Some(scanned) = shapes["findings.json"]["scanned"].as_object_mut() {
        for key in UNKNOWN_TO_THE_SWEEP {
            scanned.remove(key);
        }
    }
    shapes
}

#[test]
fn an_advisory_whose_candidate_the_review_refuses_files_its_legacy_ticket_and_row() {
    let single = World::new(
        repaired_and_judged("unsatisfied"),
        Shared::None,
        Checks::Failing,
    );
    let refused = single.observed("run", CAPABILITY, &selected());
    assert_eq!(refused.code, Some(12), "{:#}", refused.summary());
    assert!(
        filed_upstream_blocked(&single),
        "an advisory still open after a refused candidate files the ticket legacy files for it: {:#}",
        json!(single.tracker.created())
    );

    let world = World::new(
        repaired_and_judged("unsatisfied"),
        Shared::None,
        Checks::Failing,
    );
    let run = world.swept(&world.scan_file(&scan("HIGH")));
    let observed = swept_case(&world, &run);
    println!("observed = {observed:#}");
    assert_eq!(
        run.code,
        Some(0),
        "a sweep whose refused advisory has its row and its ticket exits 0, as legacy: {:#}",
        run.summary()
    );
    assert_eq!(
        (&observed["rows"], &observed["tickets"]),
        (
            &json!([{"finding": 0, "legacy_label": "upstream-blocked", "attempted": true}]),
            &json!([{"finding": 0, "state": "filed"}]),
        ),
        "the refused advisory writes its legacy row and its filed ticket: {observed:#}"
    );
    assert_eq!(
        without_optional_findings(&observed["reports"]),
        without_optional_findings(&support::sweep_fixture("legacy-one-filed.json")),
        "the three reports have the shapes legacy writes for a refused repair with filing"
    );
    assert!(!printed(&[&refused, &run]), "no secret is printed");
}

const SECOND: &str = "CVE-2026-3333";

fn two_advisories_scan() -> Value {
    json!({
        "status": {"state": "SUCCESS"},
        "result": {
            "libraries": [{
                "name": PACKAGE,
                "version": CURRENT,
                "vulnerabilities": [
                    {"name": SELECTED, "severity": "HIGH", "fixedVersion": FIXED, "hasExploit": false},
                    {"name": SECOND, "severity": "HIGH", "fixedVersion": FIXED, "hasExploit": false},
                ],
            }],
            "osPackages": [],
        },
    })
}

fn repaired_group(dispositions: &[(&str, bool)], verdict: &str) -> Vec<Answering> {
    let report = said(
        &json!({
            "changed_files": ["go.mod"],
            "summary": FIXED_NOTE,
            "claimed_complete": dispositions.iter().all(|(_, attempted)| *attempted),
            "findings": dispositions
                .iter()
                .map(|(cve, attempted)| json!({
                    "cve": cve,
                    "attempted": attempted,
                    "note": match attempted {
                        true => FIXED_NOTE,
                        false => DECLINED_NOTE,
                    },
                }))
                .collect::<Vec<_>>(),
        })
        .to_string(),
    );
    [
        usage(calls(
            "write_file",
            json!({"path": "go.mod", "contents": manifest(FIXED)}),
        )),
        report,
        said(verdict),
    ]
    .into_iter()
    .map(Answering::Always)
    .collect()
}

const UNKNOWN_TO_THE_SWEEP: [&str; 2] = ["checks_already_failing", "checks_already_passing"];

fn without_optional_keys(case: &Value) -> Value {
    let mut case = case.clone();
    if let Some(scanned) = case["reports"]["findings.json"]["scanned"].as_object_mut() {
        for key in UNKNOWN_TO_THE_SWEEP {
            scanned.remove(key);
        }
    }
    case
}

fn advisories_settled(run: &Launched) -> Vec<(Value, Value)> {
    run.payload()["advisories"]
        .as_array()
        .map(|advisories| {
            advisories
                .iter()
                .map(|advisory| (advisory["advisory"].clone(), advisory["settled"].clone()))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_sweep_of_two_advisories_is_one_run_one_branch_and_one_pull_request() {
    let world = World::new(
        repaired_group(&[(SELECTED, true), (SECOND, true)], "satisfied"),
        Shared::None,
        Checks::Failing,
    );
    let run = world.swept(&world.scan_file(&two_advisories_scan()));
    let observed = swept_case(&world, &run);
    println!("observed = {observed:#}");
    assert_eq!(
        advisories_settled(&run),
        vec![
            (json!(SELECTED), json!("fixed")),
            (json!(SECOND), json!("fixed")),
        ],
        "{:#}",
        run.summary()
    );
    assert_eq!(
        world.gateway.served(),
        3,
        "one repair, one report, one review"
    );
    assert_eq!(world.remediation_branches().len(), 1, "one branch");
    assert_eq!(world.forge_writes("/pulls"), 1, "one pull request");
    assert_eq!(world.tracker.created(), Vec::<Value>::new(), "no ticket");
    assert_eq!(
        without_optional_keys(&observed),
        without_optional_keys(&support::sweep_fixture("legacy-two-fixed.json")),
        "the group writes what legacy writes when both advisories clear"
    );
    assert!(!printed(&[&run]), "no secret is printed");
}

#[test]
fn a_mixed_group_publishes_its_fix_and_files_every_advisory() {
    let world = World::new(
        repaired_group(&[(SELECTED, true), (SECOND, false)], "satisfied"),
        Shared::None,
        Checks::Failing,
    );
    let run = world.swept(&world.scan_file(&two_advisories_scan()));
    let observed = swept_case(&world, &run);
    println!("observed = {observed:#}");
    assert_eq!(
        advisories_settled(&run),
        vec![
            (json!(SELECTED), json!("open")),
            (json!(SECOND), json!("open")),
        ],
        "{:#}",
        run.summary()
    );
    assert_eq!(
        world.remediation_branches().len(),
        1,
        "the fix of the attempted advisory is published"
    );
    assert_eq!(world.forge_writes("/pulls"), 1, "on one pull request");
    assert_eq!(
        world.tracker.created().len(),
        2,
        "one ticket for each advisory"
    );
    assert_eq!(
        without_optional_keys(&observed),
        without_optional_keys(&support::sweep_fixture("legacy-two-mixed.json")),
        "the group writes the rows and tickets legacy writes for a needs-work group"
    );
    let body = world
        .forge_bodies("POST", "/pulls")
        .into_iter()
        .next()
        .unwrap_or_default();
    println!("pull request body = {body}");
    let row_of = |cve: &str| {
        body.lines()
            .find(|line| line.starts_with(&format!("| {cve} |")))
            .unwrap_or_default()
            .to_string()
    };
    assert!(
        row_of(SECOND).contains("declined") && !row_of(SECOND).contains("cleared by this change"),
        "the declined advisory's row names its real state: {body}"
    );
    assert!(
        !row_of(SELECTED).is_empty() && !row_of(SECOND).is_empty(),
        "the body holds a row for each advisory: {body}"
    );
    assert!(
        !row_of(SELECTED).contains("cleared by this change"),
        "as legacy, the whole group needs work, so no row says the change cleared it: {body}"
    );
    assert!(!printed(&[&run]), "no secret is printed");
}

#[test]
fn a_refused_group_files_every_advisory_and_publishes_nothing() {
    let world = World::new(
        repaired_group(&[(SELECTED, true), (SECOND, true)], "unsatisfied"),
        Shared::None,
        Checks::Failing,
    );
    let run = world.swept(&world.scan_file(&two_advisories_scan()));
    let observed = swept_case(&world, &run);
    println!("observed = {observed:#}");
    assert_eq!(
        run.payload()["outcome"],
        json!("completed"),
        "every refused advisory has its row and its ticket, so the sweep completes: {:#}",
        run.summary()
    );
    assert!(
        world.remediation_branches().is_empty(),
        "nothing is published"
    );
    assert_eq!(
        world.tracker.created().len(),
        2,
        "one ticket for each advisory"
    );
    assert_eq!(
        without_optional_keys(&observed),
        without_optional_keys(&support::sweep_fixture("legacy-two-refused.json")),
        "the group writes the exit, rows and tickets legacy writes when the check refuses the repair"
    );
    assert!(!printed(&[&run]), "no secret is printed");
}

fn without_the_filing_table(case: &Value) -> Value {
    let mut case = case.clone();
    if let Some(case) = case.as_object_mut() {
        case.remove("filing");
    }
    if let Some(reports) = case["reports"].as_object_mut() {
        reports.remove("filings.json");
    }
    if let Some(scanned) = case["reports"]["findings.json"]["scanned"].as_object_mut() {
        for key in UNKNOWN_TO_THE_SWEEP {
            scanned.remove(key);
        }
    }
    case
}

fn swept_case(world: &World, run: &Launched) -> Value {
    support::sweep_case(&world.reports(), run.code)
}

#[test]
fn a_sweep_at_the_attempt_bound_writes_what_the_legacy_sweep_writes() {
    let world = World::new(vec![], Shared::Under, Checks::Failing);
    world.seed(
        SHARED_BRANCH,
        &format!(
            "{SHARED_BODY}\n\n{ATTEMPTS_START}\nAttempts: {ATTEMPT_BOUND}\n\
             <!-- fiddle-attempts:end -->"
        ),
    );
    let run = world.swept(&world.scan_file(&two_advisories_scan()));
    let observed = swept_case(&world, &run);
    println!("observed = {observed:#}");
    assert_eq!(
        world.gateway.served(),
        0,
        "a sweep at the bound asks no model"
    );
    assert_eq!(
        advisories_settled(&run),
        vec![
            (json!(SELECTED), json!("at_the_bound")),
            (json!(SECOND), json!("at_the_bound")),
        ],
        "the bound holds for the one run over the shared pull request: {:#}",
        run.summary()
    );
    assert_eq!(observed["filing"], json!("attempted"), "{observed:#}");
    assert_eq!(
        without_the_filing_table(&observed),
        without_the_filing_table(&support::sweep_fixture("legacy-bound.json")),
        "the observed sweep writes the legacy exit, rows and reports at the bound"
    );
}

#[test]
fn a_sweep_on_an_unasked_pull_request_writes_what_the_legacy_sweep_writes() {
    let world = World::new(vec![], Shared::Under, Checks::Passing);
    let run = world.swept(&world.scan_file(&two_advisories_scan()));
    let observed = swept_case(&world, &run);
    println!("observed = {observed:#}");
    assert_eq!(world.gateway.served(), 0, "an unasked sweep asks no model");
    assert_eq!(
        advisories_settled(&run),
        vec![
            (json!(SELECTED), json!("in_progress")),
            (json!(SECOND), json!("in_progress")),
        ],
        "{:#}",
        run.summary()
    );
    assert_eq!(
        without_the_filing_table(&observed),
        without_the_filing_table(&support::sweep_fixture("legacy-unasked.json")),
        "the observed sweep writes the legacy exit, rows and reports on a pull request nothing blames"
    );
}

#[test]
fn a_sweep_over_an_unprojectable_scan_writes_what_the_legacy_sweep_writes() {
    let world = World::new(vec![], Shared::None, Checks::Failing);
    let run = world.swept(&world.scan_file(&json!({
        "status": {"state": "SUCCESS"},
        "result": {"libraries": 5, "osPackages": []},
    })));
    let observed = swept_case(&world, &run);
    println!("observed = {observed:#}");
    assert_eq!(world.gateway.served(), 0, "an unusable scan asks no model");
    assert_eq!(
        run.payload()["advisories"],
        json!([]),
        "{:#}",
        run.summary()
    );
    assert_eq!(
        without_the_filing_table(&observed),
        without_the_filing_table(&support::sweep_fixture("legacy-unusable.json")),
        "the observed sweep writes findings.json as unusable and exits 11, as legacy does"
    );
}

#[test]
fn a_sweep_refuses_a_scan_file_that_is_not_json_before_any_run() {
    let world = World::new(vec![], Shared::None, Checks::Failing);
    let at = world.dir.path().join("not-json-scan.json");
    std::fs::write(&at, "this is not a scan").unwrap();
    let run = world.swept(&json!({"scan": at}).to_string());
    assert_eq!(run.code, Some(2), "{:#}", run.summary());
    assert!(
        run.stderr.contains("not-json-scan.json"),
        "{:#}",
        run.summary()
    );
    assert_eq!(world.gateway.served(), 0, "no unit asked the model");
    assert!(
        !world.reports().join("verdicts.json").exists(),
        "a refused sweep writes no report"
    );
}

#[test]
fn a_sweep_runs_max_findings_advisories_and_counts_the_rest_deferred() {
    let world = World::new(
        repaired_and_judged("satisfied"),
        Shared::None,
        Checks::Failing,
    );
    let text = std::fs::read_to_string(&world.config).unwrap();
    let severities = "severities = [\"HIGH\", \"CRITICAL\"]\n";
    assert!(
        text.contains(severities),
        "the document names the severities"
    );
    std::fs::write(
        &world.config,
        text.replace(severities, &format!("{severities}max_findings = 1\n")),
    )
    .unwrap();
    let run = world.swept(&world.scan_file(&two_advisories_scan()));
    let payload = run.payload();
    assert_eq!(run.code, Some(0), "{:#}", run.summary());
    assert_eq!(
        (&payload["selected"], &payload["deferred"]),
        (&json!(1), &json!(1)),
        "2 selected advisories, a bound of 1: one unit, one deferred: {:#}",
        run.summary()
    );
    assert_eq!(
        payload["advisories"][0]["advisory"],
        json!(SELECTED),
        "{payload:#}"
    );
    assert_eq!(
        payload["advisories"][0]["settled"],
        json!("fixed"),
        "{payload:#}"
    );
}

#[test]
fn a_run_that_ends_in_an_error_leaves_every_advisory_unclear_and_named() {
    let script = vec![Answering::Always(support::refused(
        400,
        "Bad Request",
        json!({"error": {"message": "the gateway refused this request"}}),
    ))];
    let world = World::new(script, Shared::None, Checks::Failing);
    let run = world.swept(&world.scan_file(&two_advisories_scan()));
    let payload = run.payload();
    println!("run = {:#}", run.summary());
    assert_eq!(
        advisories_settled(&run),
        vec![
            (json!(SELECTED), json!("unclear")),
            (json!(SECOND), json!("unclear")),
        ],
        "an error leaves the fix state of every advisory unknown: {:#}",
        run.summary()
    );
    let named: Vec<Value> = payload["unclear"]
        .as_array()
        .map(|unclear| unclear.iter().map(|it| it["advisory"].clone()).collect())
        .unwrap_or_default();
    assert_eq!(named, vec![json!(SELECTED), json!(SECOND)], "{payload:#}");
    let verdicts: Value =
        serde_json::from_slice(&std::fs::read(world.reports().join("verdicts.json")).unwrap())
            .unwrap();
    assert_eq!(verdicts, json!([]), "an unknown fix state writes no row");
    assert_ne!(run.code, Some(0), "{:#}", run.summary());
}

const OTHER_PACKAGE: &str = "example.com/other";

fn repeated_scan() -> Value {
    json!({
        "status": {"state": "SUCCESS"},
        "result": {
            "libraries": [
                {
                    "name": PACKAGE,
                    "version": CURRENT,
                    "vulnerabilities": [{"name": SELECTED, "severity": "HIGH", "fixedVersion": FIXED, "hasExploit": false}],
                },
                {
                    "name": OTHER_PACKAGE,
                    "version": "v2.0.0",
                    "vulnerabilities": [{"name": SELECTED, "severity": "HIGH", "fixedVersion": "v2.0.1", "hasExploit": false}],
                },
            ],
            "osPackages": [],
        },
    })
}

fn asking_about(advisories: &[&str]) -> Vec<Answering> {
    vec![Answering::Always(said(
        &json!({
            "changed_files": [],
            "summary": "the advisories can be cleared two ways, and the request does not say which",
            "claimed_complete": false,
            "findings": advisories
                .iter()
                .map(|cve| json!({"cve": cve, "attempted": false, "note": "waiting on the question"}))
                .collect::<Vec<_>>(),
            "stopped_by_this_question": QUESTION,
        })
        .to_string(),
    ))]
}

fn matches_legacy(world: &World, run: &Launched, fixture: &str) {
    let observed = swept_case(world, run);
    println!("observed = {observed:#}");
    assert_eq!(
        without_optional_keys(&observed),
        without_optional_keys(&support::sweep_fixture(fixture)),
        "the sweep writes the exit, rows, tickets and reports of {fixture}"
    );
}

fn swept_again(world: &World, input: &str) -> Launched {
    let started = std::time::Instant::now();
    loop {
        let run = world.swept(input);
        let held =
            run.code == Some(11) && run.stdout.contains("another worker holds this generation");
        if !held || started.elapsed() > PATIENCE {
            return run;
        }
        std::thread::sleep(POLL);
    }
}

#[test]
fn one_advisory_in_two_packages_is_one_run_as_legacy() {
    let world = World::new(
        repaired_group(&[(SELECTED, true)], "satisfied"),
        Shared::None,
        Checks::Failing,
    );
    let run = world.swept(&world.scan_file(&repeated_scan()));
    assert_eq!(
        advisories_settled(&run),
        vec![
            (json!(SELECTED), json!("fixed")),
            (json!(SELECTED), json!("fixed")),
        ],
        "both findings of the one advisory are settled by the one run: {:#}",
        run.summary()
    );
    matches_legacy(&world, &run, "legacy-repeated-fixed.json");
}

#[test]
fn one_refused_advisory_in_two_packages_writes_two_rows_and_one_ticket_as_legacy() {
    let world = World::new(
        repaired_group(&[(SELECTED, true)], "unsatisfied"),
        Shared::None,
        Checks::Failing,
    );
    let run = world.swept(&world.scan_file(&repeated_scan()));
    assert_eq!(
        world.tracker.created().len(),
        1,
        "one ticket for the one advisory"
    );
    let verdicts: Value =
        serde_json::from_slice(&std::fs::read(world.reports().join("verdicts.json")).unwrap())
            .unwrap();
    let packages: Vec<Value> = verdicts
        .as_array()
        .map(|rows| rows.iter().map(|row| row["package"].clone()).collect())
        .unwrap_or_default();
    assert_eq!(
        packages,
        vec![json!(PACKAGE), json!(OTHER_PACKAGE)],
        "a row for each package of the one advisory: {verdicts:#}"
    );
    matches_legacy(&world, &run, "legacy-repeated-refused.json");
}

#[test]
fn a_group_that_stops_on_a_question_writes_no_row_and_exits_12_as_legacy() {
    let world = World::new(
        asking_about(&[SELECTED, SECOND]),
        Shared::None,
        Checks::Failing,
    );
    let run = world.swept(&world.scan_file(&two_advisories_scan()));
    assert_eq!(
        advisories_settled(&run),
        vec![
            (json!(SELECTED), json!("asked")),
            (json!(SECOND), json!("asked")),
        ],
        "{:#}",
        run.summary()
    );
    assert!(
        world.tracker.created().is_empty(),
        "a question files nothing"
    );
    let findings: Value =
        serde_json::from_slice(&std::fs::read(world.reports().join("findings.json")).unwrap())
            .unwrap();
    assert_eq!(
        findings["scanned"]["stopped_by_this_question"],
        json!(QUESTION),
        "{findings:#}"
    );
    assert_eq!(
        findings["scanned"]["question_unposted"],
        json!(["no open pull request holds this work, so the question is only in this report"]),
        "{findings:#}"
    );
    matches_legacy(&world, &run, "legacy-question.json");
}

#[test]
fn a_group_that_declines_every_advisory_files_each_as_legacy() {
    let world = World::new(
        repaired_group(&[(SELECTED, false), (SECOND, false)], "satisfied"),
        Shared::None,
        Checks::Failing,
    );
    let run = world.swept(&world.scan_file(&two_advisories_scan()));
    assert!(
        world.remediation_branches().is_empty(),
        "a declined group publishes nothing"
    );
    assert_eq!(
        world.tracker.created().len(),
        2,
        "one ticket for each advisory"
    );
    matches_legacy(&world, &run, "legacy-two-declined.json");
}

#[test]
fn a_clean_scan_is_nothing_to_do_as_legacy() {
    let world = World::new(vec![], Shared::None, Checks::Failing);
    let run = world.swept(&world.scan_file(&json!({
        "status": {"state": "SUCCESS"},
        "result": {"libraries": [], "osPackages": []},
    })));
    assert_eq!(world.gateway.served(), 0, "nothing to do asks no model");
    matches_legacy(&world, &run, "legacy-nothing-filed.json");
}

#[test]
fn a_run_interrupted_after_its_filings_reports_them_filed_when_it_resumes() {
    let world = World::new(
        repaired_group(&[(SELECTED, true), (SECOND, true)], "unsatisfied"),
        Shared::Under,
        Checks::Failing,
    );
    world.leased(SHORT_LEASE);
    let describe = world.stub.join("script").join(format!(
        "PATCH_repos_{}_pulls_{SHARED_PR}",
        REPOSITORY.replace('/', "_")
    ));
    std::fs::write(&describe, "429 1 normal").unwrap();
    let input = world.scan_file(&two_advisories_scan());
    let broke = world.swept(&input);
    assert_eq!(
        broke.code,
        Some(11),
        "the count after the filings broke: {:#}",
        broke.summary()
    );
    assert_eq!(
        world.tracker.created().len(),
        2,
        "both tickets were filed before the break"
    );
    std::fs::remove_file(&describe).unwrap();
    let resumed = swept_again(&world, &input);
    let observed = swept_case(&world, &resumed);
    println!("observed = {observed:#}");
    assert_eq!(resumed.code, Some(0), "{:#}", resumed.summary());
    assert_eq!(
        observed["tickets"],
        json!([{"finding": 0, "state": "filed"}, {"finding": 1, "state": "filed"}]),
        "the resumed run reads the receipts of the filings it reused: {observed:#}"
    );
    assert_eq!(
        world.tracker.created().len(),
        2,
        "and files no second ticket"
    );
}

#[test]
fn a_mixed_group_whose_push_fails_files_nothing_until_it_publishes() {
    let world = World::new(
        repaired_group(&[(SELECTED, true), (SECOND, false)], "satisfied"),
        Shared::None,
        Checks::Failing,
    );
    world.leased(SHORT_LEASE);
    let refusing = world.remote().join("hooks").join("pre-receive");
    std::fs::write(
        &refusing,
        "#!/bin/sh\nwhile read old new name; do\n  case \"$name\" in refs/heads/security/*) exit 1 ;; esac\ndone\n",
    )
    .unwrap();
    std::fs::set_permissions(
        &refusing,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let input = world.scan_file(&two_advisories_scan());
    let broke = world.swept(&input);
    assert_eq!(
        broke.code,
        Some(11),
        "the push failed: {:#}",
        broke.summary()
    );
    assert!(
        world.tracker.created().is_empty(),
        "a group files after it publishes, so a failed push leaves no ticket the report cannot name"
    );
    std::fs::remove_file(&refusing).unwrap();
    let resumed = swept_again(&world, &input);
    let observed = swept_case(&world, &resumed);
    println!("observed = {observed:#}");
    assert_eq!(
        world.remediation_branches().len(),
        1,
        "{:#}",
        resumed.summary()
    );
    assert_eq!(
        world.tracker.created().len(),
        2,
        "one ticket for each advisory"
    );
    assert_eq!(
        observed["tickets"],
        json!([{"finding": 0, "state": "filed"}, {"finding": 1, "state": "filed"}]),
        "{observed:#}"
    );
}

#[test]
fn a_rerun_in_another_order_or_with_one_more_advisory_files_no_second_ticket() {
    const THIRD: &str = "CVE-2026-4444";
    let script = repaired_group(&[(SELECTED, true), (SECOND, true)], "unsatisfied")
        .into_iter()
        .chain(repaired_group(
            &[(SECOND, true), (SELECTED, true)],
            "unsatisfied",
        ))
        .chain(repaired_group(
            &[(SELECTED, true), (SECOND, true), (THIRD, true)],
            "unsatisfied",
        ))
        .collect();
    let world = World::new(script, Shared::None, Checks::Failing);
    let vulnerable = |names: &[&str]| {
        json!({
            "status": {"state": "SUCCESS"},
            "result": {
                "libraries": [{
                    "name": PACKAGE,
                    "version": CURRENT,
                    "vulnerabilities": names
                        .iter()
                        .map(|name| json!({"name": name, "severity": "HIGH", "fixedVersion": FIXED, "hasExploit": false}))
                        .collect::<Vec<_>>(),
                }],
                "osPackages": [],
            },
        })
    };
    let first = world.swept(&world.scan_file(&vulnerable(&[SELECTED, SECOND])));
    assert_eq!(first.code, Some(0), "{:#}", first.summary());
    assert_eq!(world.tracker.created().len(), 2);
    let reversed = world.swept(&world.scan_file(&vulnerable(&[SECOND, SELECTED])));
    let observed = swept_case(&world, &reversed);
    assert_eq!(reversed.code, Some(0), "{:#}", reversed.summary());
    assert_eq!(
        world.tracker.created().len(),
        2,
        "the same two advisories in another order file no second ticket"
    );
    assert_eq!(
        observed["tickets"],
        json!([{"finding": 0, "state": "filed"}, {"finding": 1, "state": "filed"}]),
        "{observed:#}"
    );
    let grown = world.swept(&world.scan_file(&vulnerable(&[SELECTED, SECOND, THIRD])));
    assert_eq!(grown.code, Some(0), "{:#}", grown.summary());
    assert_eq!(
        world.tracker.created().len(),
        3,
        "one more advisory files one more ticket and no second one for the others"
    );
}

#[test]
fn a_question_post_that_does_not_resolve_keeps_its_own_reason() {
    let world = World::new(
        asking_about(&[SELECTED, SECOND]),
        Shared::Under,
        Checks::Failing,
    );
    let answered = world.stub.join("script").join(format!(
        "POST_repos_{}_issues_{SHARED_PR}_comments",
        REPOSITORY.replace('/', "_")
    ));
    std::fs::write(&answered, "201 1 commit_then_die").unwrap();
    let run = world.swept(&world.scan_file(&two_advisories_scan()));
    println!("run = {:#}", run.summary());
    assert_eq!(
        run.code,
        Some(10),
        "the post's unknown claim keeps the run waiting: {:#}",
        run.summary()
    );
    assert_eq!(
        run.payload()["outcome"],
        json!({"suspended": {"reason": "unresolved_effect"}}),
        "the sweep keeps the post step's own reason, not a settled question: {:#}",
        run.summary()
    );
}

fn phases(world: &World) -> Vec<Value> {
    world
        .claims()
        .iter()
        .map(|claim| claim["phase"].clone())
        .collect()
}

fn refused_single(write: Write, status: u16) -> (Value, World) {
    let world = World::new(declining(), Shared::None, Checks::Failing);
    world.leased(SHORT_LEASE);
    world.tracker.refuse(write, status, 0);
    let broke = world.observed("run", CAPABILITY, &selected());
    let after_break = phases(&world);
    world.tracker.heal();
    let (resumed, held) = world.after_the_lease(&selected());
    let measured = json!({
        "broke": broke.summary(),
        "phases_after_break": after_break,
        "resumed": resumed.summary(),
        "admission_held_retries": held,
        "phases_after_resume": phases(&world),
        "created": world.tracker.created().len(),
        "tracker": world.tracker.lines(),
    });
    (measured, world)
}

fn refused_group(status: u16) -> Value {
    let world = World::new(
        repaired_group(&[(SELECTED, true), (SECOND, false)], "satisfied"),
        Shared::None,
        Checks::Failing,
    );
    world.leased(SHORT_LEASE);
    world.tracker.refuse(Write::Create, status, 1);
    let input = world.scan_file(&two_advisories_scan());
    let broke = world.swept(&input);
    let after_break = phases(&world);
    let created_at_break = world.tracker.created().len();
    world.tracker.heal();
    for read in ["reviews", "issue-comments"] {
        let at = world.stub.join(read).join("pr-7");
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join("page-1.json"), "[]").unwrap();
    }
    let resumed = swept_again(&world, &input);
    json!({
        "broke": broke.summary(),
        "phases_after_break": after_break,
        "created_at_break": created_at_break,
        "resumed": resumed.summary(),
        "phases_after_resume": phases(&world),
        "created": world.tracker.created().len(),
        "tracker": world.tracker.lines(),
    })
}

#[test]
fn a_tracker_write_refused_before_any_issue_exists_is_not_sent_and_the_rerun_files_once() {
    let mut measured = serde_json::Map::new();
    let mut settled = Vec::new();
    for (write, status) in [
        (Write::Claim, 503),
        (Write::Claim, 400),
        (Write::Create, 400),
    ] {
        let (case, _) = refused_single(write, status);
        settled.push(
            case["broke"]["exit"] != json!(10)
                && case["phases_after_break"] == json!(["proven_not_sent"])
                && case["resumed"]["exit"] == json!(0)
                && case["phases_after_resume"] == json!(["committed"])
                && case["created"] == json!(1),
        );
        measured.insert(format!("{write:?}_{status}"), case);
    }
    let group = refused_group(400);
    settled.push(
        group["broke"]["exit"] != json!(10)
            && group["created_at_break"] == json!(1)
            && group["phases_after_break"]
                .as_array()
                .is_some_and(|held| held.last() == Some(&json!("proven_not_sent")))
            && group["resumed"]["exit"] == json!(0)
            && group["created"] == json!(2),
    );
    measured.insert("group_second_create_400".to_string(), group);
    let measured = Value::Object(measured);
    println!("{measured:#}");
    assert_eq!(settled, vec![true, true, true, true], "{measured:#}");
}

#[test]
fn a_create_answered_503_after_it_was_sent_stays_unknown_and_says_why() {
    let (single, _) = refused_single(Write::Create, 503);
    let group = refused_group(503);
    let measured = json!({"single": single, "group": group});
    println!("{measured:#}");
    for case in [&single, &group] {
        assert_eq!(case["broke"]["exit"], json!(10), "{measured:#}");
        assert_eq!(case["resumed"]["exit"], json!(10), "{measured:#}");
        assert_eq!(
            case["phases_after_resume"]
                .as_array()
                .and_then(|held| held.last()),
            Some(&json!("unknown")),
            "{measured:#}"
        );
    }
    assert!(
        single["broke"]
            .to_string()
            .contains("the create was sent and the site answered HTTP 503"),
        "the suspension names what is unknown and why: {measured:#}"
    );
    assert_eq!(single["created"], json!(0), "{measured:#}");
    assert_eq!(group["created"], json!(1), "{measured:#}");
}

const PAST_THE_BOUND_MS: u64 = 25 * 60 * 60 * 1000;

#[test]
fn a_create_answered_503_settles_by_absence_only_once_its_claim_is_past_the_bound() {
    let world = World::new(declining(), Shared::None, Checks::Failing);
    world.leased(SHORT_LEASE);
    world.tracker.refuse(Write::Create, 503, 0);
    let broke = world.observed("run", CAPABILITY, &selected());
    world.tracker.heal();
    let (younger, _) = world.after_the_lease(&selected());
    let younger_phases = phases(&world);
    world.tracker.age_claims(PAST_THE_BOUND_MS);
    let (aged, _) = world.after_the_lease(&selected());
    let measured = json!({
        "broke": broke.summary(),
        "younger": younger.summary(),
        "younger_phases": younger_phases,
        "aged": aged.summary(),
        "aged_phases": phases(&world),
        "created": world.tracker.created().len(),
        "tracker": world.tracker.lines(),
    });
    println!("{measured:#}");
    assert_eq!(broke.code, Some(10), "{measured:#}");
    assert_eq!(younger.code, Some(10), "{measured:#}");
    assert_eq!(younger_phases, vec![json!("unknown")], "{measured:#}");
    assert!(
        younger
            .stdout
            .contains("and its absence settles it as not sent from "),
        "a claim younger than the bound names when it becomes settleable: {measured:#}"
    );
    assert_eq!(aged.code, Some(0), "{measured:#}");
    assert_eq!(phases(&world), vec![json!("committed")], "{measured:#}");
    assert_eq!(
        world.tracker.created().len(),
        1,
        "a claim past the bound with no issue is filed once: {measured:#}"
    );
}

#[test]
fn a_claim_past_the_bound_whose_issue_exists_settles_as_filed_and_files_nothing() {
    let world = World::new(declining(), Shared::None, Checks::Failing);
    world.leased(SHORT_LEASE);
    world.tracker.lose_create_answer();
    let broke = world.observed("run", CAPABILITY, &selected());
    let broke_phases = phases(&world);
    world.tracker.age_claims(PAST_THE_BOUND_MS);
    let (aged, _) = world.after_the_lease(&selected());
    let measured = json!({
        "broke": broke.summary(),
        "broke_phases": broke_phases,
        "aged": aged.summary(),
        "aged_phases": phases(&world),
        "created": world.tracker.created().len(),
    });
    println!("{measured:#}");
    assert_eq!(broke_phases, vec![json!("unknown")], "{measured:#}");
    assert_eq!(aged.code, Some(0), "{measured:#}");
    assert_eq!(phases(&world), vec![json!("committed")], "{measured:#}");
    assert_eq!(
        world.tracker.created().len(),
        1,
        "the issue the lost answer created is the one filing: {measured:#}"
    );
}

#[test]
fn a_second_generation_extends_the_pull_request_the_first_opened() {
    let extended = [
        usage(calls(
            "write_file",
            json!({"path": "SECURITY.md", "contents": "the second generation's change\n"}),
        )),
        reported(&["SECURITY.md"], true, FIXED_NOTE),
        said("satisfied"),
    ];
    let script: Vec<Answering> = repaired_and_judged("satisfied")
        .into_iter()
        .chain(extended.into_iter().map(Answering::Always))
        .chain([Answering::Always(said("satisfied"))])
        .collect();
    let world = World::new(script, Shared::None, Checks::Failing);
    world.leased(SHORT_LEASE);
    let first = world.observed("run", CAPABILITY, &selected());
    let held = generation(&first);
    let claims_after_first = world.claims();
    let branches_after_first = world.remediation_branches();
    let paid_first = world.gateway.served();
    let opened_head = branches_after_first
        .first()
        .map(|(_, sha)| sha.clone())
        .unwrap_or_default();
    for (read, page) in [
        (
            "reviews",
            json!([{
                "id": 9101,
                "state": "CHANGES_REQUESTED",
                "body": ENTITLED_SAYS,
                "author_association": "MEMBER",
                "commit_id": opened_head,
                "submitted_at": "2026-10-21T00:00:00Z",
                "user": {"id": 9101, "login": "a-reviewer", "type": "User"},
            }]),
        ),
        ("issue-comments", json!([])),
    ] {
        let at = world.stub.join(read).join("pr-7");
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join("page-1.json"), page.to_string()).unwrap();
    }
    let later = asked(SELECTED, "CRITICAL");
    let (second, admission_held) = world.after_the_lease(&later);
    let pulls: Vec<Value> = world
        .forge_requests()
        .into_iter()
        .map(|request| request["argv"].to_string())
        .filter(|argv| argv.contains("/pulls") && (argv.contains("POST") || argv.contains("PATCH")))
        .map(Value::String)
        .collect();
    let measured = json!({
            "first": first.summary(),
            "first_generation": held,
            "claims_after_first": claims_after_first,
            "branches_after_first": branches_after_first,
            "paid_first": paid_first,
            "second": second.summary(),
            "second_generation": generation(&second),
            "admission_held_retries": admission_held,
            "claims_after_second": world.claims(),
            "branches_after_second": world.remediation_branches(),
            "paid": world.gateway.served(),
            "pull_request_writes": pulls,
    });
    println!("{measured:#}");
    let by = |claims: &Value, operation: &str| -> Vec<Value> {
        claims
            .as_array()
            .unwrap()
            .iter()
            .filter(|claim| claim["operation"] == json!(operation))
            .cloned()
            .collect()
    };
    assert_eq!(first.code, Some(0), "{measured:#}");
    assert_eq!(
        second.code,
        Some(0),
        "a later generation extends the pull request the first opened: {measured:#}"
    );
    assert_ne!(
        world.remediation_branches(),
        branches_after_first,
        "the branch moves to the second generation's candidate: {measured:#}"
    );
    assert_eq!(
        measured["pull_request_writes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|write| write.as_str().is_some_and(|argv| argv.contains("POST")))
            .count(),
        1,
        "pull request #7 is reused and never opened twice: {measured:#}"
    );
    let branch_claims = by(&measured["claims_after_second"], "ensure_branch_published");
    assert_eq!(
        branch_claims.len(),
        2,
        "the record keeps both generations' branch claims: {measured:#}"
    );
    assert!(
        branch_claims
            .iter()
            .all(|claim| claim["phase"] == json!("committed")),
        "{measured:#}"
    );
}

#[test]
fn a_created_issue_whose_key_could_not_be_recorded_is_unknown_and_never_filed_twice() {
    let world = World::new(declining(), Shared::None, Checks::Failing);
    world.leased(SHORT_LEASE);
    world.tracker.closes_after_the_create();
    let broke = world.observed("run", CAPABILITY, &selected());
    let broke_phases = phases(&world);
    let created_at_break = world.tracker.created().len();
    world.tracker.reopens();
    let (rerun, _) = world.after_the_lease(&selected());
    let measured = json!({
        "broke": broke.summary(),
        "broke_phases": broke_phases,
        "created_at_break": created_at_break,
        "rerun": rerun.summary(),
        "rerun_phases": phases(&world),
        "created": world.tracker.created().len(),
        "tracker": world.tracker.lines(),
    });
    println!("{measured:#}");
    assert_eq!(created_at_break, 1, "{measured:#}");
    assert_eq!(
        broke_phases,
        vec![json!("unknown")],
        "the create was answered 201 and its key was never recorded, so the claim is unknown: \
         {measured:#}"
    );
    assert!(
        broke.stdout.contains("was created and the claim on"),
        "the suspension names the created issue: {measured:#}"
    );
    assert_eq!(
        world.tracker.created().len(),
        1,
        "the rerun reads the issue the first run made and files nothing: {measured:#}"
    );
    assert_eq!(rerun.code, Some(0), "{measured:#}");
    assert_eq!(phases(&world), vec![json!("committed")], "{measured:#}");
}

#[test]
fn a_second_generation_finds_the_ticket_the_first_filed_and_files_nothing() {
    let script = declining().into_iter().chain(declining()).collect();
    let world = World::new(script, Shared::None, Checks::Failing);
    world.leased(SHORT_LEASE);
    let first = world.observed("run", CAPABILITY, &selected());
    let filed = world.tracker.created().len();
    let (second, _) = world.after_the_lease(&asked(SELECTED, "CRITICAL"));
    let measured = json!({
        "first": first.summary(),
        "filed_by_the_first": filed,
        "second": second.summary(),
        "claims": world.claims(),
        "created": world.tracker.created().len(),
        "tracker": world.tracker.lines(),
    });
    println!("{measured:#}");
    assert_eq!(first.code, Some(0), "{measured:#}");
    assert_eq!(filed, 1, "{measured:#}");
    assert_eq!(second.code, Some(0), "{measured:#}");
    assert_eq!(
        world.tracker.created().len(),
        1,
        "the second generation finds the ticket by its marker and files nothing: {measured:#}"
    );
}

#[test]
fn a_mixed_group_whose_filing_fails_after_the_push_claims_no_ticket_it_did_not_file() {
    let world = World::new(
        repaired_group(&[(SELECTED, true), (SECOND, false)], "satisfied"),
        Shared::None,
        Checks::Failing,
    );
    world.leased(SHORT_LEASE);
    world.tracker.down(true);
    let input = world.scan_file(&two_advisories_scan());
    let broke = world.swept(&input);
    let failed = swept_case(&world, &broke);
    println!("failed = {failed:#}");
    assert_eq!(
        broke.code,
        Some(11),
        "the tracker is down, so both creates are refused before they are sent and the tail is incomplete: {:#}",
        broke.summary()
    );
    assert_eq!(
        world.remediation_branches().len(),
        1,
        "the push ran before the filings"
    );
    assert!(
        world.tracker.created().is_empty(),
        "the tracker was down, so nothing was filed"
    );
    assert_eq!(
        failed["tickets"],
        json!([]),
        "the failing run claims no ticket it did not file: {failed:#}"
    );
    world.tracker.down(false);
    for read in ["reviews", "issue-comments"] {
        let at = world.stub.join(read).join("pr-7");
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join("page-1.json"), "[]").unwrap();
    }
    let resumed = swept_again(&world, &input);
    let observed = swept_case(&world, &resumed);
    println!("observed = {observed:#}");
    assert_eq!(resumed.code, Some(0), "{:#}", resumed.summary());
    assert_eq!(
        world.tracker.created().len(),
        2,
        "each ticket is filed once"
    );
    assert_eq!(
        observed["tickets"],
        json!([{"finding": 0, "state": "filed"}, {"finding": 1, "state": "filed"}]),
        "{observed:#}"
    );
}

impl World {
    fn observed_switched(&self, switch: Option<&str>) -> Launched {
        self.launch_switched(
            &[
                "run",
                REFERENCE,
                "--capability",
                CAPABILITY,
                "--input",
                &selected(),
                "--json",
            ],
            switch,
        )
    }

    fn transcript_lines(&self) -> Vec<Value> {
        let dir = self.dir.path().join("reports").join("transcript");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .flat_map(|entry| {
                std::fs::read_to_string(entry.path())
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

#[test]
fn an_observed_cve_run_records_its_transcript_unless_the_switch_is_off() {
    let recorded = World::new(
        repaired_and_judged("satisfied"),
        Shared::Under,
        Checks::Failing,
    );
    let run = recorded.observed_switched(None);
    let lines = recorded.transcript_lines();
    let kinds: std::collections::BTreeSet<&str> = lines
        .iter()
        .filter_map(|line| line["record"].as_str())
        .collect();
    println!(
        "{} transcript records over {} model requests",
        lines.len(),
        recorded.gateway.served()
    );
    assert!(recorded.gateway.served() > 0, "{:#}", run.summary());
    assert!(
        kinds.contains("brief") && kinds.contains("sent") && kinds.contains("tool"),
        "{kinds:?}"
    );
    for secret in SECRETS {
        assert!(
            lines.iter().all(|line| !line.to_string().contains(secret)),
            "no transcript record holds a secret"
        );
        assert!(
            !run.stderr.contains(secret),
            "no stderr line holds a secret"
        );
    }
    assert!(
        run.stderr.contains("fiddle wrote the model transcript"),
        "{:#}",
        run.summary()
    );

    let off = World::new(
        repaired_and_judged("satisfied"),
        Shared::Under,
        Checks::Failing,
    );
    let quiet = off.observed_switched(Some("0"));
    assert!(off.gateway.served() > 0, "{:#}", quiet.summary());
    assert!(
        off.transcript_lines().is_empty(),
        "0 turns the transcript off"
    );
    assert!(
        !quiet.stderr.contains("fiddle wrote the model transcript"),
        "{:#}",
        quiet.summary()
    );
}

#[test]
fn an_unknown_transcript_switch_is_refused_before_any_model_request() {
    let world = World::new(
        repaired_and_judged("satisfied"),
        Shared::Under,
        Checks::Failing,
    );
    let run = world.observed_switched(Some("true"));
    assert_eq!(run.code, Some(2), "{:#}", run.summary());
    assert!(
        run.stderr.contains(TRANSCRIPT_SWITCH),
        "{:#}",
        run.summary()
    );
    assert_eq!(world.gateway.served(), 0);
    assert!(world.transcript_lines().is_empty());
}

#[test]
fn a_model_key_the_agent_handles_is_redacted_in_the_transcript() {
    let script = std::iter::once(usage(calls("read_file", json!({"path": MODEL_KEY}))))
        .chain(repair_turns())
        .chain([said("satisfied")])
        .map(Answering::Always)
        .collect();
    let world = World::new(script, Shared::Under, Checks::Failing);
    let run = world.observed_switched(None);
    let lines = world.transcript_lines();
    let text: Vec<String> = lines.iter().map(Value::to_string).collect();
    println!(
        "{} transcript records, {} of them redacted, over {} model requests",
        text.len(),
        text.iter()
            .filter(|line| line.contains("[redacted]"))
            .count(),
        world.gateway.served()
    );
    assert!(world.gateway.served() > 0, "{:#}", run.summary());
    assert!(
        text.iter()
            .any(|line| line.contains("read_file") && line.contains("[redacted]")),
        "the tool call that carried the key is recorded with the key redacted: {:#}",
        run.summary()
    );
    assert!(
        text.iter().all(|line| !line.contains(MODEL_KEY)),
        "the model key is in no transcript record"
    );
    assert!(!run.stderr.contains(MODEL_KEY), "{:#}", run.summary());
}

#[test]
fn a_run_that_fails_after_the_editor_recorded_still_names_its_transcript() {
    let world = World::new(
        repaired_and_judged("satisfied"),
        Shared::None,
        Checks::Failing,
    );
    world.leased(SHORT_LEASE);
    let pulls = world
        .stub
        .join("script")
        .join(format!("POST_repos_{}_pulls", REPOSITORY.replace('/', "_")));
    std::fs::write(&pulls, "429 1 normal").unwrap();
    let run = world.observed_switched(None);
    let lines = world.transcript_lines();
    println!(
        "exit {:?}, {} transcript records over {} model requests",
        run.code,
        lines.len(),
        world.gateway.served()
    );
    assert_eq!(run.code, Some(11), "{:#}", run.summary());
    assert!(
        run.stderr.contains("fiddle::factory::tail_incomplete"),
        "{:#}",
        run.summary()
    );
    assert!(!lines.is_empty(), "{:#}", run.summary());
    assert!(
        run.stderr.contains("fiddle wrote the model transcript"),
        "a run that ends in an error still names the transcript it wrote: {:#}",
        run.summary()
    );
}

const LEDGER_TOKEN: &str = "fl-sweep-ledger-token-never-printed-7d2e";
const LEDGER_TOKEN_VARIABLE: &str = "FIDDLE_LEDGER_TOKEN_UNDER_TEST";

impl World {
    fn ledgered(&self, ledger: &support::Ledger) {
        let spool = self.dir.path().join("ledger-spool").join("fiddle.ndjson");
        let mut document = std::fs::read_to_string(&self.config).unwrap();
        document.push_str(&format!(
            "\n[ledger]\nendpoint = \"{}\"\ntoken = {{ env = \"{LEDGER_TOKEN_VARIABLE}\" }}\n\
             actor = \"fiddle-lane-agent\"\nspool = {}\n\n[ledger.outcomes]\n\
             finished = {{ outcome = \"done\", leaves = \"cve\" }}\n\
             broken = {{ outcome = \"failed\" }}\n\
             waiting = {{ outcome = \"waiting\", leaves = \"cve\" }}\n\
             handed_off = {{ outcome = \"rejected\", leaves = \"cve\" }}\n",
            ledger.url,
            toml_string(&spool),
        ));
        std::fs::write(&self.config, document).unwrap();
    }

    fn observed_ledgered(&self) -> Launched {
        self.launch_with(
            &[
                "run",
                REFERENCE,
                "--capability",
                CAPABILITY,
                "--input",
                &selected(),
                "--json",
            ],
            None,
            &[(LEDGER_TOKEN_VARIABLE, LEDGER_TOKEN)],
        )
    }

    fn swept_ledgered(&self, input: &str) -> Launched {
        self.launch_with(
            &[
                "run",
                REFERENCE,
                "--capability",
                SWEEP,
                "--input",
                input,
                "--json",
            ],
            None,
            &[(LEDGER_TOKEN_VARIABLE, LEDGER_TOKEN)],
        )
    }
}

#[test]
fn a_sweep_exports_its_one_run_once_with_that_run_s_own_outcome() {
    let ledger = support::Ledger::answering(support::Answers::Factory);
    let world = World::new(
        repaired_group(&[(SELECTED, true), (SECOND, true)], "unsatisfied"),
        Shared::None,
        Checks::Failing,
    );
    world.ledgered(&ledger);
    let run = world.swept_ledgered(&world.scan_file(&two_advisories_scan()));
    println!("run = {:#}", run.summary());
    assert_eq!(run.code, Some(0), "{:#}", run.summary());
    assert_eq!(
        run.payload()["outcome"],
        json!("completed"),
        "the sweep concludes the refused group: {:#}",
        run.summary()
    );
    assert_eq!(
        run.payload()["export"]["status"],
        json!("delivered"),
        "{:#}",
        run.summary()
    );
    let posted = ledger.posted();
    assert_eq!(posted.len(), 1, "one batch for the sweep's one run");
    let batch: Value = serde_json::from_slice(&posted[0]).unwrap();
    let records = batch["records"].as_array().unwrap();
    let finished: Vec<&Value> = records
        .iter()
        .filter(|record| record["type"] == "run.finished")
        .collect();
    assert_eq!(finished.len(), 1, "{batch:#}");
    assert_eq!(
        finished[0]["outcome"],
        json!("rejected"),
        "built from the run's own rejected outcome and not the sweep's completed conclusion: {batch:#}"
    );
    let served = world.gateway.served() as u64;
    assert!(served > 0);
    assert_eq!(finished[0]["usage"][0]["calls"], json!(served), "{batch:#}");
    let left: Vec<&Value> = records
        .iter()
        .filter(|record| record["type"] == "state.changed" && record["kind"] == "left_queue")
        .collect();
    assert_eq!(left.len(), 1, "{batch:#}");
    assert_eq!(
        left[0]["refs"]["derived_from"],
        json!([format!("advisory:{SELECTED}"), format!("advisory:{SECOND}")]),
        "the run names every advisory of its group: {batch:#}"
    );
    assert!(
        run.stderr.contains("fiddle wrote the model transcript"),
        "with FIDDLE_TRANSCRIPT unset the run records and says so: {:#}",
        run.summary()
    );
    assert!(
        !run.stdout.contains(LEDGER_TOKEN) && !run.stderr.contains(LEDGER_TOKEN),
        "the ledger token is printed nowhere"
    );
}

#[test]
fn a_plain_cve_run_exports_one_batch_that_names_its_advisory() {
    let ledger = support::Ledger::answering(support::Answers::Factory);
    let world = World::new(
        repaired_and_judged("unsatisfied"),
        Shared::None,
        Checks::Failing,
    );
    world.ledgered(&ledger);
    let run = world.observed_ledgered();
    println!("run = {:#}", run.summary());
    assert!(
        run.stderr.contains("export = delivered\n"),
        "a rejected run reports its export on stderr: {:#}",
        run.summary()
    );
    assert_eq!(run.code, Some(12), "{:#}", run.summary());
    let posted = ledger.posted();
    assert_eq!(posted.len(), 1, "one batch at the activation boundary");
    let batch: Value = serde_json::from_slice(&posted[0]).unwrap();
    let records = batch["records"].as_array().unwrap();
    let finished: Vec<&Value> = records
        .iter()
        .filter(|record| record["type"] == "run.finished")
        .collect();
    assert_eq!(finished.len(), 1, "{batch:#}");
    assert_eq!(finished[0]["outcome"], json!("rejected"), "{batch:#}");
    let served = world.gateway.served() as u64;
    assert!(served > 0);
    assert_eq!(
        finished[0]["usage"][0]["calls"],
        json!(served),
        "one call per served request: {batch:#}"
    );
    let left: Vec<&Value> = records
        .iter()
        .filter(|record| record["type"] == "state.changed" && record["kind"] == "left_queue")
        .collect();
    assert_eq!(left.len(), 1, "{batch:#}");
    assert_eq!(
        left[0]["refs"]["derived_from"],
        json!([format!("advisory:{SELECTED}")]),
        "{batch:#}"
    );
    assert!(!String::from_utf8_lossy(&posted[0]).contains(LEDGER_TOKEN));
    assert!(!run.stdout.contains(LEDGER_TOKEN) && !run.stderr.contains(LEDGER_TOKEN));
}

#[test]
fn a_sweep_refused_at_the_attempt_bound_exports_nothing_as_a_plain_run() {
    let ledger = support::Ledger::answering(support::Answers::Factory);
    let world = World::new(vec![], Shared::Under, Checks::Failing);
    world.seed(
        SHARED_BRANCH,
        &format!(
            "{SHARED_BODY}\n\n{ATTEMPTS_START}\nAttempts: {ATTEMPT_BOUND}\n\
             <!-- fiddle-attempts:end -->"
        ),
    );
    world.ledgered(&ledger);
    let swept = world.swept_ledgered(&world.scan_file(&two_advisories_scan()));
    assert_eq!(swept.code, Some(0), "{:#}", swept.summary());
    assert_eq!(world.gateway.served(), 0, "refused before any model call");
    assert!(
        ledger.posted().is_empty() && swept.payload().get("export").is_none(),
        "a run refused before work exports nothing: {:#}",
        swept.summary()
    );
    let plain = world.launch_with(
        &[
            "run",
            REFERENCE,
            "--capability",
            CAPABILITY,
            "--input",
            &selected(),
            "--json",
        ],
        None,
        &[(LEDGER_TOKEN_VARIABLE, LEDGER_TOKEN)],
    );
    assert_eq!(plain.code, Some(2), "{:#}", plain.summary());
    assert!(
        ledger.posted().is_empty(),
        "a plain run refused at the bound exports nothing either: {:#}",
        plain.summary()
    );
}

#[test]
fn a_sweep_refuses_a_reference_other_than_cve_before_any_work() {
    let world = World::new(vec![], Shared::None, Checks::Failing);
    let input = world.scan_file(&two_advisories_scan());
    let run = world.launch(&[
        "run",
        ANOTHER_REFERENCE,
        "--capability",
        SWEEP,
        "--input",
        &input,
        "--json",
    ]);
    assert_eq!(run.code, Some(2), "{:#}", run.summary());
    assert!(
        run.stderr.contains("fiddle::factory::ineligible"),
        "{:#}",
        run.summary()
    );
    assert_eq!(world.gateway.served(), 0, "no model call");
    assert!(
        !world.reports().join("verdicts.json").exists(),
        "a refused sweep writes no report"
    );
}
