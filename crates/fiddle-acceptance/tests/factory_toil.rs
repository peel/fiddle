mod support;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use support::{
    accepted, choosing, git, toml_string, Answering, Reply, Scenario, StubGateway, CREDENTIAL_VARS,
};

const TICKET: &str = "ISP-42";
const REFERENCE: &str = "jira:ISP-42";
const CAPABILITY: &str = "toil";
const TRIGGER_LABEL: &str = "fiddle/toil";
const TRIGGER_LABEL_RULE: &str = "the trigger label is present";
const SUMMARY: &str = "Rename the deprecated helper";
const DESCRIPTION: &str =
    "Rename the deprecated helper in src/lib.rs so the last index is one less than the length.";
const CHANGED_DESCRIPTION: &str = "Rename the deprecated helper in src/lib.rs so the last index \
     saturates at zero for an empty slice.";
const SITE: &str = "https://icecube.atlassian.net";
const REPO: &str = "acme/icecube";
const REVISION_SENT: &str = "2026-08-30T10:00:00.000+0000";
const REVISION_MOVED: &str = "2026-08-30T11:30:00.000+0000";
const RECORD_PREFIX: &str = "fiddle/meta";
const ORACLE_CHECK: &str = "fiddle/acceptance/toil.sh";
const VERDICT_NEEDLE: &str = "satisfied or unsatisfied";
const MARKER: &str = "fiddle-effect:";
const QUESTION: &str = "Which name should the helper take?";
const LEASE: &str = "5m";
const SHORT_LEASE: &str = "6s";
const LEASE_LAPSE: std::time::Duration = std::time::Duration::from_secs(7);

const MODEL_CREDENTIAL: &str = "LITELLM_API_KEY";
const FORGE_CREDENTIAL: &str = "FIDDLE_GITHUB_TOKEN";
const JIRA_USER: &str = "JIRA_USER_EMAIL";
const JIRA_TOKEN: &str = "JIRA_API_TOKEN";
const MODEL_SENTINEL: &str = "sk-observed-toil-sentinel-never-printed-5e1d";
const FORGE_SENTINEL: &str = "ghp_observed_toil_sentinel_never_printed_77ac";
const JIRA_SENTINEL: &str = "observed-toil-tracker-token-never-printed-c0de";
const SECRETS: [&str; 3] = [MODEL_SENTINEL, FORGE_SENTINEL, JIRA_SENTINEL];

const REPAIRED: &str = support::REPAIRED_FIXTURE;

struct Posted {
    body: String,
}

struct Held {
    status: String,
    description: String,
    labels: Vec<String>,
    revision: String,
}

struct Recorded {
    lines: Vec<String>,
    ticket: Option<Held>,
    comments: Vec<Posted>,
    comments_refused_with: Option<u16>,
}

struct Tracker {
    port: u16,
    state: Arc<Mutex<Recorded>>,
}

impl Tracker {
    fn start() -> Tracker {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(Recorded {
            lines: Vec::new(),
            ticket: None,
            comments: Vec::new(),
            comments_refused_with: None,
        }));
        let serving = Arc::clone(&state);
        std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                let _ = answer(stream, &serving);
            }
        });
        Tracker { port, state }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Recorded> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn holds(&self, labels: Vec<String>) {
        self.held().ticket = Some(Held {
            status: "Ready".to_string(),
            description: DESCRIPTION.to_string(),
            labels,
            revision: REVISION_SENT.to_string(),
        });
    }

    fn rewrites_the_description(&self) {
        let mut held = self.held();
        let ticket = held.ticket.as_mut().expect("a ticket this site holds");
        ticket.description = CHANGED_DESCRIPTION.to_string();
        ticket.revision = REVISION_MOVED.to_string();
    }

    fn refuses_comments_with(&self, status: Option<u16>) {
        self.held().comments_refused_with = status;
    }

    fn comments(&self) -> Vec<String> {
        self.held()
            .comments
            .iter()
            .map(|posted| posted.body.clone())
            .collect()
    }

    fn lines(&self) -> Vec<String> {
        self.held().lines.clone()
    }

    fn writes(&self) -> usize {
        self.lines()
            .iter()
            .filter(|line| !line.starts_with("GET "))
            .count()
    }
}

fn answer(mut stream: std::net::TcpStream, state: &Arc<Mutex<Recorded>>) -> std::io::Result<()> {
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
    let length = head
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
    let (status, body) = {
        let mut held = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        held.lines.push(line.clone());
        routed(&line, &sent, &mut held)
    };
    stream.write_all(
        format!(
            "HTTP/1.1 {status} Answered\r\ncontent-type: application/json\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len(),
        )
        .as_bytes(),
    )?;
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

fn unrouted() -> String {
    json!({"errorMessages": ["the site serves no resource at that path"], "errors": {}}).to_string()
}

fn routed(line: &str, sent: &str, held: &mut Recorded) -> (u16, String) {
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return (400, unrouted());
    };
    let path = target.split('?').next().unwrap_or(target);
    let read = format!("/rest/api/3/issue/{TICKET}");
    let write = format!("/rest/api/3/issue/{TICKET}/comment");
    let moves = format!("/rest/api/3/issue/{TICKET}/transitions");
    match (method, path) {
        ("GET", path) if path == moves => (
            200,
            json!({"transitions": [{"id": "31", "name": "Move to In Review", "to": {
                "id": "10004", "name": "In Review",
                "statusCategory": {"id": "4", "key": "indeterminate", "name": "In Progress"}}}]})
            .to_string(),
        ),
        ("POST", path) if path == moves => match held.ticket.as_mut() {
            None => (404, unrouted()),
            Some(ticket) => {
                ticket.status = "In Review".to_string();
                (204, String::new())
            }
        },
        ("GET", path) if path == read => match &held.ticket {
            None => (404, unrouted()),
            Some(ticket) => (200, issue_of(ticket, &held.comments, target)),
        },
        ("POST", path) if path == write => match held.comments_refused_with {
            Some(status) => (
                status,
                json!({"errorMessages": ["the site cannot take a comment now"], "errors": {}})
                    .to_string(),
            ),
            None => {
                held.comments.push(Posted {
                    body: sent.to_string(),
                });
                (
                    201,
                    json!({"id": format!("40{:03}", held.comments.len())}).to_string(),
                )
            }
        },
        _ => (404, unrouted()),
    }
}

fn paragraph(text: &str) -> Value {
    json!({"type": "doc", "version": 1, "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]})
}

fn status_named(name: &str) -> Value {
    match name {
        "Ready" => {
            json!({"id": "10002", "name": name, "statusCategory": {"id": "2", "key": "new", "name": "To Do"}})
        }
        _ => {
            json!({"id": "10004", "name": name, "statusCategory": {"id": "4", "key": "indeterminate", "name": "In Progress"}})
        }
    }
}

fn issue_of(ticket: &Held, comments: &[Posted], target: &str) -> String {
    let asked: Vec<&str> = target
        .split_once("fields=")
        .map(|(_, asked)| {
            asked
                .split('&')
                .next()
                .unwrap_or_default()
                .split(',')
                .collect()
        })
        .unwrap_or_default();
    let listed: Vec<Value> = comments
        .iter()
        .enumerate()
        .map(|(at, posted)| {
            json!({
                "id": format!("40{:03}", at + 1),
                "author": {"accountId": "70121:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "displayName": "fiddle"},
                "body": serde_json::from_str::<Value>(&posted.body)
                    .ok()
                    .and_then(|sent| sent.get("body").cloned())
                    .unwrap_or_else(|| json!(posted.body)),
                "created": REVISION_SENT,
                "updated": REVISION_SENT,
            })
        })
        .collect();
    let fields = [
        ("updated", json!(ticket.revision)),
        ("summary", json!(SUMMARY)),
        ("issuetype", json!({"id": "10001", "name": "Task"})),
        ("status", status_named(&ticket.status)),
        ("labels", json!(ticket.labels)),
        ("description", paragraph(&ticket.description)),
        (
            "comment",
            json!({"comments": listed, "total": listed.len(), "maxResults": listed.len(), "startAt": 0}),
        ),
    ];
    let fields: serde_json::Map<String, Value> = fields
        .into_iter()
        .filter(|(name, _)| asked.is_empty() || asked.contains(name))
        .map(|(name, value)| (name.to_string(), value))
        .collect();
    json!({"id": "10000", "key": TICKET, "fields": fields}).to_string()
}

fn said(content: &str) -> Reply {
    let mut body = support::completion(json!({"role": "assistant", "content": content}), "stop");
    body["usage"] = json!({"prompt_tokens": 150, "completion_tokens": 20, "total_tokens": 170});
    accepted(body)
}

fn legacy_review() -> Reply {
    accepted(support::reports(json!({
        "verdict": "asks_for_a_change",
        "quoting": DESCRIPTION,
        "certainty": 0.92,
    })))
}

fn legacy_write() -> Reply {
    accepted(support::calls(
        "write_file",
        json!({"path": "src/lib.rs", "contents": REPAIRED}),
    ))
}

fn legacy_report() -> Reply {
    accepted(support::reports(json!({
        "changed_files": ["src/lib.rs"],
        "commit_message": {"title": "Correct the off-by-one the ticket names", "previously": "Previously the function returned one past the end.", "now": "Now it returns the last element."},
        "summary": "corrected the off-by-one the ticket named",
        "claimed_complete": true,
    })))
}

fn legacy_verdict(verdict: &str) -> Reply {
    accepted(support::reports(match verdict {
        "accepted" => json!({"verdict": "accepted"}),
        _ => json!({"verdict": "rejected", "findings": ["the change renames nothing"]}),
    }))
}

fn legacy_script(case: &str) -> Vec<Reply> {
    match case {
        "eligible" => vec![
            legacy_review(),
            legacy_write(),
            legacy_report(),
            legacy_verdict("accepted"),
        ],
        "rejected" => vec![
            legacy_review(),
            legacy_write(),
            legacy_report(),
            legacy_verdict("rejected"),
        ],
        "no-change" => vec![
            legacy_review(),
            accepted(support::reports(json!({
                "changed_files": [],
                "summary": "the helper already carries the name the ticket asks for",
                "claimed_complete": true,
            }))),
            legacy_verdict("accepted"),
        ],
        "needs-input" => vec![
            legacy_review(),
            accepted(support::reports(json!({
                "changed_files": [],
                "summary": "the ticket names an option it does not specify, so this attempt wrote nothing",
                "claimed_complete": false,
                "stopped_by_this_question": QUESTION,
            }))),
        ],
        _ => vec![],
    }
}

fn terminal(kind: &str, payload: Value) -> String {
    json!({"terminal": kind, "payload": payload}).to_string()
}

fn observed_answer(case: &str) -> String {
    match case {
        "no-change" => terminal(
            "no_change",
            json!({"reason": "the helper already carries the name the ticket asks for"}),
        ),
        "needs-input" => terminal("needs_input", json!({"reason": QUESTION})),
        _ => terminal(
            "finished",
            json!({
                "summary": "corrected the off-by-one the ticket named",
                "files": [{"path": "src/lib.rs", "contents": REPAIRED}],
            }),
        ),
    }
}

fn observed_script(case: &str) -> Vec<Answering> {
    let verdict = match case {
        "rejected" => "unsatisfied: the change renames nothing",
        _ => "satisfied",
    };
    (0..8)
        .map(|_| {
            choosing(
                vec![(VERDICT_NEEDLE, said(verdict))],
                said(&observed_answer(case)),
            )
        })
        .collect()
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

struct World {
    scenario: Scenario,
    tracker: Tracker,
    gateway: StubGateway,
    forge: PathBuf,
    record_remote: PathBuf,
    record_clone: PathBuf,
    observed_config: PathBuf,
}

impl World {
    fn legacy(case: &str) -> World {
        World::built(case, false, LEASE)
    }

    fn observed(case: &str) -> World {
        World::built(case, true, LEASE)
    }

    fn observed_leasing(case: &str, lease: &str) -> World {
        World::built(case, true, lease)
    }

    fn built(case: &str, observed: bool, lease: &str) -> World {
        let scenario = Scenario::new();
        let fixture = scenario.write_fixture_repo();
        let forge = scenario.dir().join("gh-stub");
        std::fs::create_dir_all(forge.join("script")).unwrap();
        std::fs::create_dir_all(forge.join("config")).unwrap();
        for collection in ["reviews", "issue-comments"] {
            std::fs::create_dir_all(forge.join(collection)).unwrap();
            std::fs::write(forge.join(collection).join("page-1.json"), "[]").unwrap();
        }
        let remote = forge.join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare", "."]);
        git(
            &fixture,
            &["remote", "add", "origin", &remote.display().to_string()],
        );
        ship_the_workflow(scenario.dir());
        let tracker = Tracker::start();
        tracker.holds(match case {
            "ineligible" => vec!["backend".to_string()],
            _ => vec![TRIGGER_LABEL.to_string()],
        });
        let gateway = match observed {
            false => StubGateway::serving(legacy_script(case)),
            true => StubGateway::deciding(observed_script(case)),
        };
        let world = World {
            record_remote: scenario.dir().join("record.git"),
            record_clone: scenario.dir().join("record-checkout"),
            observed_config: scenario.dir().join("observed.toml"),
            scenario,
            tracker,
            gateway,
            forge,
        };
        let tables = world.tables(&fixture);
        world.scenario.append_config(&tables);
        if observed {
            let base = world.record_base();
            world.clone_the_record();
            let document = format!(
                "{}\n{}",
                world.scenario.config_text(),
                world.factory(&base, lease)
            );
            std::fs::write(&world.observed_config, document).unwrap();
        }
        world
    }

    fn tables(&self, fixture: &Path) -> String {
        format!(
            "[github]\nrepo = \"{REPO}\"\nbase = \"main\"\n\
             token = {{ env = \"{FORGE_CREDENTIAL}\" }}\n\
             cli = {{ program = {gh}, args = [\"--stub-dir\", {stub}] }}\n\
             git = \"git\"\nconfig_dir = {config_dir}\ntimeout = \"120s\"\n\n\
             [agent]\nmodel = \"a-model\"\nbase_url = \"{gateway}\"\n\
             api_key = {{ env = \"{MODEL_CREDENTIAL}\" }}\nmax_turns = 4\nmax_tokens = 512\n\
             max_changed_files = 4\ndeadline = \"300s\"\ntool_timeout = \"300s\"\n\n\
             [workspace]\nroot = {workspaces}\nfixture = {fixture}\n\
             check = {{ program = \"true\" }}\ncommand_timeout = \"300s\"\n\n\
             [jira]\nsite = \"{SITE}\"\nproject = \"ISP\"\n\
             user = {{ env = \"{JIRA_USER}\" }}\ntoken = {{ env = \"{JIRA_TOKEN}\" }}\n\
             base_url = \"{jira}\"\ntimeout = \"30s\"\n\n\
             [jira.labels]\ntoil_trigger = \"{TRIGGER_LABEL}\"\n",
            gh = toml_string(support::gh_stub_binary()),
            stub = toml_string(&self.forge),
            config_dir = toml_string(&self.forge.join("config")),
            gateway = self.gateway.base_url(),
            workspaces = toml_string(&self.scenario.dir().join("workspaces")),
            fixture = toml_string(fixture),
            jira = self.tracker.base_url(),
        )
    }

    fn factory(&self, base: &str, lease: &str) -> String {
        format!(
            "[factory]\nmode = \"observed\"\nrecord_prefix = \"{RECORD_PREFIX}\"\nlease = \"{lease}\"\n\
             isolation_profile = \"trusted-host\"\nagent_profile = \"current\"\n\n\
             [factory.budget]\nmax_calls = 8\nmax_processed_tokens = 1000000\n\
             deadline = \"2h\"\nverification_calls = 1\nverification_tokens = 10000\n\n\
             [factory.provider]\nprotocol = \"chat-completions\"\nreports_usage = true\n\
             caps_output = true\n\n\
             [factory.resources]\nmodel_requests = 3\ncommands = 2\nprovider_requests = 3\n\n\
             [factory.context]\nmax_prompt_tokens = 32000\nmax_result_bytes = 16384\n\
             max_repeated_queries = 3\n\n\
             [factory.record]\nrepository = {clone}\nremote = {remote}\n\n\
             [factory.acceptance]\nbase = \"{base}\"\n",
            clone = toml_string(&self.record_clone),
            remote = toml_string(&self.record_remote),
        )
    }

    fn record_base(&self) -> String {
        git(
            self.scenario.dir(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                path(&self.record_remote),
            ],
        );
        let seed = self.scenario.dir().join("record-seed");
        git(
            self.scenario.dir(),
            &["clone", "-q", path(&self.record_remote), path(&seed)],
        );
        for (file, contents) in [
            ("src/lib.rs", support::BROKEN_FIXTURE),
            (".gitignore", "target/\nCargo.lock\n"),
            (ORACLE_CHECK, "grep -q 'len - 1' src/lib.rs\n"),
        ] {
            let at = seed.join(file);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, contents).unwrap();
        }
        git(&seed, &["add", "-A"]);
        git(
            &seed,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "the project and its approved acceptance rule",
            ],
        );
        git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        support::git_says(&seed, &["rev-parse", "HEAD"])
    }

    fn clone_the_record(&self) {
        if self.record_clone.exists() {
            std::fs::remove_dir_all(&self.record_clone).unwrap();
        }
        git(
            self.scenario.dir(),
            &[
                "clone",
                "-q",
                "--no-local",
                "--single-branch",
                "--branch",
                "main",
                path(&self.record_remote),
                path(&self.record_clone),
            ],
        );
        git(&self.record_clone, &["config", "maintenance.auto", "false"]);
    }

    fn launch(&self, config: &Path, args: &[&str]) -> Launched {
        let mut command = std::process::Command::new(support::fiddle_binary());
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        let out = command
            .args(args)
            .args(["--config", path(config), "--json"])
            .env(MODEL_CREDENTIAL, MODEL_SENTINEL)
            .env(FORGE_CREDENTIAL, FORGE_SENTINEL)
            .env(JIRA_USER, "nobody@example.com")
            .env(JIRA_TOKEN, JIRA_SENTINEL)
            .output()
            .unwrap();
        Launched {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn run_legacy(&self) -> Launched {
        self.launch(&self.scenario.config_path(), &["run", REFERENCE])
    }

    fn run_observed(&self) -> Launched {
        self.launch(
            &self.observed_config,
            &[
                "run",
                REFERENCE,
                "--capability",
                CAPABILITY,
                "--input",
                "{}",
            ],
        )
    }

    fn inspect_observed(&self) -> Launched {
        self.launch(
            &self.observed_config,
            &[
                "inspect",
                REFERENCE,
                "--capability",
                CAPABILITY,
                "--input",
                "{}",
            ],
        )
    }

    fn reached_the_gateway_with_its_key(&self) -> bool {
        let bearer = format!("authorization: bearer {MODEL_SENTINEL}").to_ascii_lowercase();
        let heads = self.gateway.request_heads();
        !heads.is_empty()
            && heads
                .iter()
                .all(|head| head.to_ascii_lowercase().contains(&bearer))
    }

    fn reviewer_read_the_diff(&self) -> bool {
        let added = format!("+{}", REPAIRED.trim_end());
        self.gateway
            .request_bodies()
            .iter()
            .any(|body| body.contains(VERDICT_NEEDLE) && body.contains(&added))
    }

    fn record_refs(&self) -> Vec<String> {
        if !self.record_remote.exists() {
            return Vec::new();
        }
        support::git_says(
            &self.record_remote,
            &["for-each-ref", "--format=%(refname)", "refs/heads/fiddle/"],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn pull_requests(&self) -> usize {
        std::fs::read_to_string(self.forge.join("world"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| {
                entry["key"]
                    .as_str()
                    .is_some_and(|key| key.starts_with("POST") && key.contains("pulls"))
            })
            .count()
    }

    fn tracker_notes(&self) -> Vec<String> {
        self.tracker
            .comments()
            .into_iter()
            .filter(|body| body.contains(MARKER))
            .collect()
    }
}

fn ship_the_workflow(into: &Path) {
    let from = support::repo_root().join("workflows");
    let to = into.join("workflows");
    std::fs::create_dir_all(to.join("prompts")).unwrap();
    std::fs::copy(from.join("toil.toml"), to.join("toil.toml")).unwrap();
    std::fs::copy(from.join("checks.toml"), to.join("checks.toml")).unwrap();
    for prompt in support::walkdir_files(from.join("prompts")) {
        let name = prompt.file_name().expect("a prompt is a file");
        std::fs::copy(&prompt, to.join("prompts").join(name)).unwrap();
    }
}

fn path(at: &Path) -> &str {
    at.to_str().unwrap()
}

fn printed(launched: &[&Launched]) -> bool {
    launched.iter().any(|launched| {
        SECRETS
            .iter()
            .any(|secret| launched.stdout.contains(secret) || launched.stderr.contains(secret))
    })
}

const LEGACY_EXITS: [(&str, i32); 5] = [
    ("eligible", 0),
    ("ineligible", 2),
    ("no-change", 20),
    ("rejected", 12),
    ("needs-input", 12),
];

fn core_files_changed_since_toil() -> Vec<String> {
    let root = support::repo_root();
    let introduced = support::git_says(
        &root,
        &[
            "log",
            "--diff-filter=A",
            "--format=%H",
            "--",
            "crates/fiddle-runtime/src/toil/factory.rs",
        ],
    );
    let since = match introduced.lines().last() {
        Some(commit) => format!("{commit}^"),
        None => "HEAD".to_string(),
    };
    let changed = support::git_says(
        &root,
        &[
            "diff",
            "--no-ext-diff",
            "--name-only",
            &since,
            "--",
            "crates/fiddle-core",
        ],
    );
    changed.lines().map(str::to_string).collect()
}

fn exercise(input: Value) -> Value {
    let cases: Vec<String> = input["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let mut measured = serde_json::Map::new();
    let mut launched: Vec<Launched> = Vec::new();
    let mut legacy_unchanged = true;
    let mut gates_preserved = true;
    let mut ineligible_paid = 0;
    let mut inspect_reads_only = true;

    for case in &cases {
        let legacy = World::legacy(case);
        let ran = legacy.run_legacy();
        let pinned = LEGACY_EXITS
            .iter()
            .find(|(named, _)| named == case)
            .map(|(_, code)| *code);
        let legacy_held = ran.code == pinned
            && legacy.record_refs().is_empty()
            && !ran.stdout.contains("fiddle.run.v1")
            && match case.as_str() {
                "eligible" => legacy.pull_requests() == 1 && legacy.tracker_notes().len() == 1,
                _ => legacy.pull_requests() == 0,
            };
        legacy_unchanged &= legacy_held;
        if case == "ineligible" {
            ineligible_paid += legacy.gateway.served();
        }

        let observed = World::observed(case);
        let inspected = observed.inspect_observed();
        let inspection = inspected.payload();
        let fact = &inspection["facts"][0];
        let inspect_held = inspected.code == Some(0)
            && inspection["schema"] == json!("fiddle.inspect.v1")
            && fact["fact"] == json!("jira.issue")
            && fact["state"] == json!("bound")
            && observed.gateway.served() == 0
            && observed.record_refs().is_empty()
            && observed.tracker.writes() == 0
            && match case.as_str() {
                "ineligible" => {
                    inspection["execution"]["available"] == json!(false)
                        && inspection["execution"]["reason"]
                            .as_str()
                            .is_some_and(|reason| reason.contains(TRIGGER_LABEL_RULE))
                }
                _ => inspection["execution"]["available"] == json!(true),
            };
        inspect_reads_only &= inspect_held;
        let tracked = observed.run_observed();
        let payload = tracked.payload();
        let paid = observed.gateway.served();
        let notes = observed.tracker_notes();
        let v1 = payload["schema"] == json!("fiddle.run.v1");
        let observed_held = match case.as_str() {
            "eligible" => {
                tracked.code == Some(0)
                    && v1
                    && payload["evaluation"].is_object()
                    && notes.len() == 1
                    && notes[0].contains(TICKET)
                    && observed.record_refs().len() == 1
                    && paid == 2
                    && observed.reached_the_gateway_with_its_key()
                    && observed.reviewer_read_the_diff()
                    && payload["identities"]["generation"] == inspection["identities"]["generation"]
            }
            "ineligible" => {
                tracked.code == Some(2)
                    && tracked.stderr.contains(TRIGGER_LABEL_RULE)
                    && ran.stderr.contains(TRIGGER_LABEL_RULE)
                    && paid == 0
                    && observed.record_refs().is_empty()
                    && observed.tracker.writes() == 0
            }
            "no-change" => {
                tracked.code == Some(0)
                    && v1
                    && payload["terminal"] == json!("no_change")
                    && notes.is_empty()
                    && paid == 1
            }
            "rejected" => {
                tracked.code == Some(12) && notes.is_empty() && observed.tracker.writes() == 0
            }
            "needs-input" => {
                tracked.code == Some(10)
                    && v1
                    && payload["outcome"] == json!("suspended")
                    && notes.is_empty()
                    && paid == 1
            }
            _ => false,
        };
        gates_preserved &= observed_held;
        if case == "ineligible" {
            ineligible_paid += paid;
        }
        measured.insert(
            case.clone(),
            json!({
                "legacy": ran.summary(),
                "legacy_held": legacy_held,
                "legacy_paid": legacy.gateway.served(),
                "inspected": inspected.summary(),
                "inspect_held": inspect_held,
                "observed": tracked.summary(),
                "observed_held": observed_held,
                "observed_paid": paid,
                "observed_notes": notes.len(),
                "observed_tracker": observed.tracker.lines(),
            }),
        );
        launched.push(ran);
        launched.push(inspected);
        launched.push(tracked);
    }

    let bounded = World::observed("eligible");
    let text = std::fs::read_to_string(&bounded.observed_config).unwrap();
    std::fs::write(
        &bounded.observed_config,
        format!("{text}\n[orchestration.toil]\nmax_diff_lines = 1\n"),
    )
    .unwrap();
    let beyond = bounded.run_observed();
    let scope_held = beyond.code.is_some_and(|code| code != 0)
        && beyond.stderr.contains("max_diff_lines")
        && bounded.gateway.served() == 1
        && bounded.tracker_notes().is_empty()
        && bounded.tracker.writes() == 0;
    measured.insert(
        "scope_control".to_string(),
        json!({"held": scope_held, "run": beyond.summary(), "paid": bounded.gateway.served()}),
    );
    gates_preserved &= scope_held;
    launched.push(beyond);

    if input["tail_retry"] == json!(true) {
        let world = World::observed_leasing("eligible", SHORT_LEASE);
        world.tracker.refuses_comments_with(Some(429));
        let failed = world.run_observed();
        let paid_before = world.gateway.served();
        world.tracker.refuses_comments_with(None);
        std::thread::sleep(LEASE_LAPSE);
        world.clone_the_record();
        let retried = world.run_observed();
        let paid_after = world.gateway.served();
        let tail_retry_held = failed.code == Some(11)
            && paid_before == 2
            && retried.code == Some(0)
            && world.tracker_notes().len() == 1
            && retried.payload()["reused"]
                .as_array()
                .is_some_and(|reused| !reused.is_empty());
        measured.insert(
            "tail_repeat_model_calls".to_string(),
            json!(paid_after - paid_before),
        );
        world.tracker.rewrites_the_description();
        world.clone_the_record();
        let invalidated = world.run_observed();
        let reran = world.gateway.served() - paid_after;
        measured.insert(
            "invalidation_control".to_string(),
            json!({
                "exit": invalidated.code,
                "model_calls": reran,
                "reran": invalidated.code == Some(0) && reran == 2,
                "stderr": invalidated.stderr,
            }),
        );
        measured.insert(
            "tail_retry".to_string(),
            json!({
                "held": tail_retry_held,
                "failed": failed.summary(),
                "retried": retried.summary(),
                "tracker": world.tracker.lines(),
            }),
        );
        gates_preserved &= tail_retry_held && reran == 2;
        launched.push(failed);
        launched.push(retried);
        launched.push(invalidated);
    }

    let core = core_files_changed_since_toil();
    measured.insert("core_files".to_string(), json!(core));
    measured.insert("core_domain_additions".to_string(), json!(core.len()));
    measured.insert(
        "legacy_behavior_unchanged".to_string(),
        json!(legacy_unchanged),
    );
    measured.insert(
        "observed_gates_preserved".to_string(),
        json!(gates_preserved),
    );
    measured.insert("ineligible_paid_calls".to_string(), json!(ineligible_paid));
    measured.insert("inspect_reads_only".to_string(), json!(inspect_reads_only));
    measured.insert(
        "secrets_printed".to_string(),
        json!(printed(&launched.iter().collect::<Vec<_>>())),
    );
    Value::Object(measured)
}

#[test]
fn compose_toil_through_the_observed_runtime() {
    let measured = exercise(
        json!({"cases":["eligible","ineligible","no-change","rejected","needs-input"],"tail_retry":true}),
    );
    assert_eq!(
        measured["legacy_behavior_unchanged"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["observed_gates_preserved"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["tail_repeat_model_calls"],
        json!(0),
        "{measured:#}"
    );
    assert_eq!(measured["ineligible_paid_calls"], json!(0), "{measured:#}");
    assert_eq!(measured["core_domain_additions"], json!(0), "{measured:#}");
    assert_eq!(measured["inspect_reads_only"], json!(true), "{measured:#}");
    assert_eq!(measured["secrets_printed"], json!(false), "{measured:#}");
}
