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
const ASKS_FOR_A_CHANGE_RULE: &str = "the ticket asks for a change and not a product decision";
const SUMMARY: &str = "Rename the deprecated helper";
const DESCRIPTION: &str =
    "Rename the deprecated helper in src/lib.rs so the last index is one less than the length.";
const CHANGED_DESCRIPTION: &str = "Rename the deprecated helper in src/lib.rs so the last index \
     saturates at zero for an empty slice.";
const FIDDLE_ACCOUNT: &str = "70121:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
const SITE: &str = "https://icecube.atlassian.net";
const REPO: &str = "acme/icecube";
const BRANCH: &str = "refs/heads/fiddle/ISP-42";
const REVISION_SENT: &str = "2026-08-30T10:00:00.000+0000";
const REVISION_MOVED: &str = "2026-08-30T11:30:00.000+0000";
const RECORD_PREFIX: &str = "fiddle/meta";
const ORACLE_CHECK: &str = "fiddle/acceptance/toil.sh";
const AMBIGUITY_NEEDLE: &str = "deciding which of two things it amounts to";
const LEGACY_EDIT_NEEDLE: &str = "Make the one change a ticket asked for";
const OBSERVED_EDIT_NEEDLE: &str = "Make the change the ticket below asks for";
const VERDICT_NEEDLE: &str = "\\\"satisfied\\\" or \\\"unsatisfied\\\"";
const LINK_NEEDLE: &str = "pull request acme/icecube#";
const QUESTION: &str = "Which name should the helper take?";
const LINK_POLICY: &str = "[github.policy]\n\"jira.pull_request_linked\" = \"require_human\"\n";
const LEASE: &str = "5m";
const SHORT_LEASE: &str = "15s";
const LEASE_LAPSE: std::time::Duration = std::time::Duration::from_secs(16);

const MODEL_CREDENTIAL: &str = "LITELLM_API_KEY";
const FORGE_CREDENTIAL: &str = "FIDDLE_GITHUB_TOKEN";
const JIRA_USER: &str = "JIRA_USER_EMAIL";
const JIRA_TOKEN: &str = "JIRA_API_TOKEN";
const MODEL_SENTINEL: &str = "sk-observed-toil-sentinel-never-printed-5e1d";
const FORGE_SENTINEL: &str = "ghp_observed_toil_sentinel_never_printed_77ac";
const JIRA_SENTINEL: &str = "observed-toil-tracker-token-never-printed-c0de";
const SECRETS: [&str; 3] = [MODEL_SENTINEL, FORGE_SENTINEL, JIRA_SENTINEL];

const REPAIRED: &str = support::REPAIRED_FIXTURE;

const PAIRED: [&str; 8] = [
    "eligible",
    "ineligible",
    "ambiguous",
    "no-change",
    "rejected",
    "needs-input",
    "human-gate",
    "out-of-scope",
];

const SCOPE_LIMIT: &str = "[orchestration.toil]\nmax_diff_lines = 1\n";

fn allowed(case: &str) -> Value {
    match case {
        "ambiguous" => json!({"exit": [2, 12]}),
        "no-change" => json!({"exit": [20, 0]}),
        "human-gate" => json!({"exit": [20, 10]}),
        _ => json!({}),
    }
}

struct Posted {
    body: String,
    at: String,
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
    comment_answer_lost: bool,
    transitions_refused_with: Option<u16>,
    transition_answer_lost: bool,
    comments_keep_the_revision: bool,
    moves: u32,
}

impl Recorded {
    fn moved(&mut self) {
        self.moves += 1;
        let at = format!("2026-08-30T12:{:02}:00.000+0000", self.moves);
        if let Some(ticket) = self.ticket.as_mut() {
            ticket.revision = at;
        }
    }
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
            comment_answer_lost: false,
            transitions_refused_with: None,
            transition_answer_lost: false,
            comments_keep_the_revision: false,
            moves: 0,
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

    fn touches_an_unread_field(&self) {
        self.held().moved();
    }

    fn revision(&self) -> String {
        self.held()
            .ticket
            .as_ref()
            .map(|ticket| ticket.revision.clone())
            .unwrap_or_default()
    }

    fn status(&self) -> String {
        self.held()
            .ticket
            .as_ref()
            .map(|ticket| ticket.status.clone())
            .unwrap_or_default()
    }

    fn loses_the_next_comment_answer(&self) {
        self.held().comment_answer_lost = true;
    }

    fn keeps_the_revision_on_comments(&self) {
        self.held().comments_keep_the_revision = true;
    }

    fn loses_the_next_transition_answer(&self) {
        self.held().transition_answer_lost = true;
    }

    fn refuses_transitions_with(&self, status: Option<u16>) {
        self.held().transitions_refused_with = status;
    }

    fn comments(&self) -> Vec<String> {
        self.held()
            .comments
            .iter()
            .map(|posted| posted.body.clone())
            .collect()
    }

    fn links(&self) -> usize {
        self.comments()
            .iter()
            .filter(|body| body.contains(LINK_NEEDLE))
            .count()
    }

    fn notes(&self) -> Vec<String> {
        self.comments()
            .iter()
            .filter(|body| !body.contains(LINK_NEEDLE))
            .map(|body| {
                serde_json::from_str::<Value>(body).ok().map_or_else(
                    || body.clone(),
                    |sent| {
                        sent["body"]["content"][0]["content"][0]["text"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string()
                    },
                )
            })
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

fn refusal(status: u16) -> (u16, String) {
    (
        status,
        json!({"errorMessages": ["the site cannot take this write now"], "errors": {}}).to_string(),
    )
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
        ("GET", "/rest/api/3/myself") => (200, json!({"accountId": FIDDLE_ACCOUNT}).to_string()),
        ("GET", path) if path == moves => (
            200,
            json!({"transitions": [{"id": "31", "name": "Move to In Review", "to": {
                "id": "10004", "name": "In Review",
                "statusCategory": {"id": "4", "key": "indeterminate", "name": "In Progress"}}}]})
            .to_string(),
        ),
        ("POST", path) if path == moves => match held.transitions_refused_with {
            Some(status) => refusal(status),
            None => match held.ticket.as_mut() {
                None => (404, unrouted()),
                Some(ticket) => {
                    ticket.status = "In Review".to_string();
                    held.moved();
                    match std::mem::take(&mut held.transition_answer_lost) {
                        true => refusal(502),
                        false => (204, String::new()),
                    }
                }
            },
        },
        ("GET", path) if path == read => match &held.ticket {
            None => (404, unrouted()),
            Some(ticket) => (200, issue_of(ticket, &held.comments, target)),
        },
        ("POST", path) if path == write => {
            if !held.comments_keep_the_revision {
                held.moved();
            }
            let at = held
                .ticket
                .as_ref()
                .map(|ticket| ticket.revision.clone())
                .unwrap_or_default();
            held.comments.push(Posted {
                body: sent.to_string(),
                at,
            });
            match std::mem::take(&mut held.comment_answer_lost) {
                true => refusal(502),
                false => (
                    201,
                    json!({"id": format!("40{:03}", held.comments.len())}).to_string(),
                ),
            }
        }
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
                "author": {"accountId": FIDDLE_ACCOUNT, "displayName": "fiddle"},
                "body": serde_json::from_str::<Value>(&posted.body)
                    .ok()
                    .and_then(|sent| sent.get("body").cloned())
                    .unwrap_or_else(|| json!(posted.body)),
                "created": posted.at,
                "updated": posted.at,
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

fn judgement(case: &str) -> Value {
    match case {
        "ambiguous" => json!({
            "verdict": "needs_a_product_decision",
            "quoting": SUMMARY,
            "certainty": 0.81,
        }),
        _ => json!({
            "verdict": "asks_for_a_change",
            "quoting": SUMMARY,
            "certainty": 0.92,
        }),
    }
}

fn legacy_review(case: &str) -> Reply {
    accepted(support::reports(judgement(case)))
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
        "eligible" | "human-gate" | "legacy-present" | "out-of-scope" => vec![
            legacy_review(case),
            legacy_write(),
            legacy_report(),
            legacy_verdict("accepted"),
        ],
        "ambiguous" => vec![legacy_review(case)],
        "rejected" => vec![
            legacy_review(case),
            legacy_write(),
            legacy_report(),
            legacy_verdict("rejected"),
        ],
        "no-change" => vec![
            legacy_review(case),
            accepted(support::reports(json!({
                "changed_files": [],
                "summary": "the helper already carries the name the ticket asks for",
                "claimed_complete": true,
            }))),
            legacy_verdict("accepted"),
        ],
        "needs-input" => vec![
            legacy_review(case),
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

fn observed_verdict(case: &str) -> String {
    match case {
        "rejected" => json!({"verdict": "unsatisfied", "uncertainty": "medium", "rationale": "the change renames nothing"}),
        _ => json!({"verdict": "satisfied", "uncertainty": "low", "rationale": "the helper is renamed"}),
    }
    .to_string()
}

fn observed_script(case: &str) -> Vec<Answering> {
    (0..12)
        .map(|_| {
            choosing(
                vec![
                    (AMBIGUITY_NEEDLE, said(&judgement(case).to_string())),
                    (VERDICT_NEEDLE, said(&observed_verdict(case))),
                ],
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

#[derive(Clone, Copy, PartialEq)]
enum Route {
    Legacy,
    Observed,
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
    fn built(case: &str, script: Vec<Answering>, lease: &str, extra: &str) -> World {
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
        let world = World {
            record_remote: scenario.dir().join("record.git"),
            record_clone: scenario.dir().join("record-checkout"),
            observed_config: scenario.dir().join("observed.toml"),
            scenario,
            tracker,
            gateway: StubGateway::deciding(script),
            forge,
        };
        let tables = world.tables(&fixture, extra);
        world.scenario.append_config(&tables);
        let base = world.record_base();
        world.clone_the_record();
        let document = format!(
            "{}\n{}",
            world.scenario.config_text(),
            world.factory(&base, lease)
        );
        std::fs::write(&world.observed_config, document).unwrap();
        world
    }

    fn paired(case: &str, route: Route) -> World {
        let script = match route {
            Route::Legacy => legacy_script(case)
                .into_iter()
                .map(Answering::Always)
                .collect(),
            Route::Observed => observed_script(case),
        };
        let extra = match case {
            "human-gate" => LINK_POLICY,
            "out-of-scope" => SCOPE_LIMIT,
            _ => "",
        };
        World::built(case, script, LEASE, extra)
    }

    fn leasing(case: &str) -> World {
        World::built(case, observed_script(case), SHORT_LEASE, "")
    }

    fn tables(&self, fixture: &Path, extra: &str) -> String {
        format!(
            "[github]\nrepo = \"{REPO}\"\nbase = \"main\"\n\
             token = {{ env = \"{FORGE_CREDENTIAL}\" }}\n\
             cli = {{ program = {gh}, args = [\"--stub-dir\", {stub}] }}\n\
             git = \"git\"\nconfig_dir = {config_dir}\ntimeout = \"120s\"\n\n\
             {extra}\n\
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
             [factory.budget]\nmax_calls = 12\nmax_processed_tokens = 1000000\n\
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

    fn run(&self, route: Route) -> Launched {
        match route {
            Route::Legacy => self.launch(&self.scenario.config_path(), &["run", REFERENCE]),
            Route::Observed => self.launch(
                &self.observed_config,
                &[
                    "run",
                    REFERENCE,
                    "--capability",
                    CAPABILITY,
                    "--input",
                    "{}",
                ],
            ),
        }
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

    fn requests(&self, needle: &str) -> usize {
        self.gateway
            .request_bodies()
            .iter()
            .filter(|body| body.contains(needle))
            .count()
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
        support::git_says(
            &self.record_remote,
            &["for-each-ref", "--format=%(refname)", "refs/heads/fiddle/"],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn published_branch(&self) -> Option<String> {
        let sha = support::git_says(
            &self.forge.join("remote.git"),
            &["for-each-ref", "--format=%(objectname)", BRANCH],
        );
        Some(sha.trim().to_string()).filter(|sha| !sha.is_empty())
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

    fn record_holds(&self, text: &str) -> bool {
        support::git_says(
            &self.record_remote,
            &["cat-file", "--batch-all-objects", "--batch"],
        )
        .contains(text)
    }

    fn pull_request_opening(&self) -> Option<String> {
        let world = std::fs::read_to_string(self.forge.join("world")).unwrap_or_default();
        let scenario = self.scenario.dir().display().to_string();
        world
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| {
                entry["key"]
                    .as_str()
                    .is_some_and(|key| key.starts_with("POST") && key.contains("pulls"))
            })
            .find_map(|entry| {
                let sent: Value = serde_json::from_str(entry["body"].as_str()?).ok()?;
                let body = sent["body"].as_str()?.replace(&scenario, "<scenario>");
                Some(body.lines().take(3).collect::<Vec<_>>().join("\n"))
            })
    }

    fn footprint(&self, route: Route, ran: &Launched) -> Value {
        let edit = match route {
            Route::Legacy => LEGACY_EDIT_NEEDLE,
            Route::Observed => OBSERVED_EDIT_NEEDLE,
        };
        json!({
            "exit": ran.code,
            "ambiguity_reviewed": self.requests(AMBIGUITY_NEEDLE) > 0,
            "edited": self.requests(edit) > 0,
            "branch_published": self.published_branch().is_some(),
            "pull_requests": self.pull_requests(),
            "links": self.tracker.links(),
            "status": self.tracker.status(),
            "notes": self.tracker.notes(),
            "pull_request_opening": self.pull_request_opening(),
        })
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

fn printed(launched: &[Launched]) -> bool {
    launched.iter().any(|launched| {
        SECRETS
            .iter()
            .any(|secret| launched.stdout.contains(secret) || launched.stderr.contains(secret))
    })
}

struct CoreChanges {
    files: Vec<String>,
    additions: Vec<String>,
}

fn core_changes_since_toil() -> CoreChanges {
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
    let commit = introduced.lines().last().unwrap_or_else(|| {
        panic!("refusing to measure core additions: no commit added crates/fiddle-runtime/src/toil/factory.rs")
    });
    let since = support::git_says(&root, &["rev-parse", "--verify", &format!("{commit}^")]);
    let changed = support::git_says(
        &root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-renames",
            "--name-status",
            &since,
            "--",
            "crates/fiddle-core",
        ],
    );
    let mut files = Vec::new();
    let mut additions = Vec::new();
    for line in changed.lines() {
        let (status, file) = line.split_once('\t').unwrap_or_else(|| {
            panic!("refusing to measure core additions: unreadable diff line {line:?}")
        });
        files.push(file.to_string());
        match status {
            "A" => additions.push(format!("{file}: new file")),
            "M" if file.ends_with(".rs") => {
                let before = core_shape(
                    file,
                    &support::git_says(&root, &["show", &format!("{since}:{file}")]),
                );
                let after = core_shape(
                    file,
                    &std::fs::read_to_string(root.join(file)).unwrap_or_else(|source| {
                        panic!("refusing to measure core additions: cannot read {file}: {source}")
                    }),
                );
                for (shape, count) in after {
                    let added = count.saturating_sub(before.get(&shape).copied().unwrap_or(0));
                    additions.extend((0..added).map(|_| format!("{file}: {shape}")));
                }
            }
            "M" | "D" => {}
            other => {
                panic!("refusing to measure core additions: unexpected status {other} for {file}")
            }
        }
    }
    let untracked = support::git_says(
        &root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--",
            "crates/fiddle-core",
        ],
    );
    for file in untracked.lines() {
        files.push(file.to_string());
        additions.push(format!("{file}: new file"));
    }
    CoreChanges { files, additions }
}

fn core_shape(file: &str, source: &str) -> std::collections::BTreeMap<String, usize> {
    let parsed = syn::parse_file(source).unwrap_or_else(|error| {
        panic!("refusing to measure core additions: cannot parse {file}: {error}")
    });
    let mut shape = CoreShape::default();
    syn::visit::visit_file(&mut shape, &parsed);
    shape.counts
}

#[derive(Default)]
struct CoreShape {
    counts: std::collections::BTreeMap<String, usize>,
    scope: Vec<String>,
}

impl CoreShape {
    fn count(&mut self, shape: String) {
        *self.counts.entry(shape).or_default() += 1;
    }

    fn within(&self) -> String {
        if self.scope.is_empty() {
            "file scope".to_string()
        } else {
            format!("fn {}", self.scope.join("::"))
        }
    }

    fn count_let(&mut self, pattern: &syn::Pat) {
        let mut names = Vec::new();
        named_patterns(pattern, &mut names);
        for name in names {
            let shape = format!("let pattern in {} on {name}", self.within());
            self.count(shape);
        }
    }

    fn scoped(&mut self, name: String, visit: impl FnOnce(&mut Self)) {
        self.scope.push(name);
        visit(self);
        self.scope.pop();
    }
}

impl<'ast> syn::visit::Visit<'ast> for CoreShape {
    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        for variant in &item.variants {
            self.count(format!("enum variant {}::{}", item.ident, variant.ident));
        }
        syn::visit::visit_item_enum(self, item);
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        self.count(format!("const {}", item.ident));
        syn::visit::visit_item_const(self, item);
    }

    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        self.count(format!("const {}", item.ident));
        syn::visit::visit_impl_item_const(self, item);
    }

    fn visit_trait_item_const(&mut self, item: &'ast syn::TraitItemConst) {
        self.count(format!("const {}", item.ident));
        syn::visit::visit_trait_item_const(self, item);
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        self.count(format!("static {}", item.ident));
        syn::visit::visit_item_static(self, item);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.scoped(item.sig.ident.to_string(), |shape| {
            syn::visit::visit_item_fn(shape, item)
        });
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        self.scoped(rendered(&item.self_ty), |shape| {
            syn::visit::visit_item_impl(shape, item)
        });
    }

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        self.scoped(item.ident.to_string(), |shape| {
            syn::visit::visit_item_trait(shape, item)
        });
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.scoped(item.sig.ident.to_string(), |shape| {
            syn::visit::visit_impl_item_fn(shape, item)
        });
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.scoped(item.sig.ident.to_string(), |shape| {
            syn::visit::visit_trait_item_fn(shape, item)
        });
    }

    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        if matches!(expr.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_)) {
            let mut names: Vec<String> = [&*expr.left, &*expr.right]
                .into_iter()
                .filter_map(named_operand)
                .collect();
            names.sort();
            if !names.is_empty() {
                let shape = format!(
                    "name comparison in {} against {}",
                    self.within(),
                    names.join(" and ")
                );
                self.count(shape);
            }
        }
        syn::visit::visit_expr_binary(self, expr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if mac
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "matches")
            && names_a_name(mac.tokens.clone())
        {
            let shape = format!("matches! in {}: {}", self.within(), mac.tokens);
            self.count(shape);
        }
        syn::visit::visit_macro(self, mac);
    }

    fn visit_expr_let(&mut self, expr: &'ast syn::ExprLet) {
        self.count_let(&expr.pat);
        syn::visit::visit_expr_let(self, expr);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if local
            .init
            .as_ref()
            .is_some_and(|init| init.diverge.is_some())
        {
            self.count_let(&local.pat);
        }
        syn::visit::visit_local(self, local);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        let mut names = Vec::new();
        named_patterns(&arm.pat, &mut names);
        for name in names {
            let shape = format!("match arm in {} on {name}", self.within());
            self.count(shape);
        }
        if let Some((_, guard)) = arm
            .guard
            .as_ref()
            .filter(|(_, guard)| names_a_name(quote::ToTokens::to_token_stream(&**guard)))
        {
            let shape = format!("match guard in {}: if {}", self.within(), rendered(guard));
            self.count(shape);
        }
        syn::visit::visit_arm(self, arm);
    }
}

fn rendered(tokens: &impl quote::ToTokens) -> String {
    tokens.to_token_stream().to_string()
}

fn names_a_name(tokens: proc_macro2::TokenStream) -> bool {
    tokens.into_iter().any(|token| match token {
        proc_macro2::TokenTree::Group(group) => names_a_name(group.stream()),
        proc_macro2::TokenTree::Ident(ident) => const_name(&ident),
        proc_macro2::TokenTree::Literal(literal) => {
            let text = literal.to_string();
            text.starts_with('"') || text.starts_with("r\"") || text.starts_with("r#")
        }
        proc_macro2::TokenTree::Punct(_) => false,
    })
}

fn const_path(path: &syn::Path) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| const_name(&segment.ident))
}

fn const_name(ident: &syn::Ident) -> bool {
    let name = ident.to_string();
    name.chars().any(|c| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn named_operand(expr: &syn::Expr) -> Option<String> {
    match expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(name),
            ..
        }) => Some(format!("{:?}", name.value())),
        syn::Expr::Path(path) if const_path(&path.path) => Some(rendered(path).replace(' ', "")),
        syn::Expr::Field(field) => {
            named_operand(&field.base).map(|base| format!("{base}.{}", rendered(&field.member)))
        }
        syn::Expr::MethodCall(call) => named_operand(&call.receiver),
        syn::Expr::Reference(inner) => named_operand(&inner.expr),
        syn::Expr::Paren(inner) => named_operand(&inner.expr),
        _ => None,
    }
}

fn named_patterns(pattern: &syn::Pat, names: &mut Vec<String>) {
    match pattern {
        syn::Pat::Lit(syn::PatLit {
            lit: syn::Lit::Str(name),
            ..
        }) => names.push(format!("{:?}", name.value())),
        syn::Pat::Path(path) if const_path(&path.path) => {
            names.push(rendered(path).replace(' ', ""))
        }
        syn::Pat::Ident(binding) => match &binding.subpat {
            Some((_, inner)) => named_patterns(inner, names),
            None if const_name(&binding.ident) => names.push(binding.ident.to_string()),
            None => {}
        },
        syn::Pat::Struct(structure) => structure
            .fields
            .iter()
            .for_each(|field| named_patterns(&field.pat, names)),
        syn::Pat::Or(alternatives) => alternatives
            .cases
            .iter()
            .for_each(|case| named_patterns(case, names)),
        syn::Pat::Paren(inner) => named_patterns(&inner.pat, names),
        syn::Pat::Reference(inner) => named_patterns(&inner.pat, names),
        syn::Pat::Tuple(tuple) => tuple
            .elems
            .iter()
            .for_each(|element| named_patterns(element, names)),
        syn::Pat::TupleStruct(tuple) => tuple
            .elems
            .iter()
            .for_each(|element| named_patterns(element, names)),
        syn::Pat::Slice(slice) => slice
            .elems
            .iter()
            .for_each(|element| named_patterns(element, names)),
        _ => {}
    }
}

fn differences(legacy: &Value, observed: &Value) -> Value {
    let fields = legacy.as_object().expect("a footprint is an object");
    fields
        .iter()
        .filter(|(field, value)| observed.get(field.as_str()) != Some(value))
        .map(|(field, value)| {
            (
                field.clone(),
                json!([
                    value,
                    observed.get(field.as_str()).cloned().unwrap_or(Value::Null)
                ]),
            )
        })
        .collect::<serde_json::Map<String, Value>>()
        .into()
}

struct Measured {
    fields: serde_json::Map<String, Value>,
    launched: Vec<Launched>,
}

fn pair(case: &str) -> Measured {
    let legacy = World::paired(case, Route::Legacy);
    let legacy_ran = legacy.run(Route::Legacy);
    let legacy_footprint = legacy.footprint(Route::Legacy, &legacy_ran);

    let observed = World::paired(case, Route::Observed);
    let inspected = observed.inspect_observed();
    let inspection = inspected.payload();
    let inspect_held = inspected.code == Some(0)
        && inspection["schema"] == json!("fiddle.inspect.v1")
        && inspection["facts"][0]["fact"] == json!("jira.issue")
        && inspection["facts"][0]["state"] == json!("bound")
        && observed.gateway.served() == 0
        && observed.record_refs().is_empty()
        && observed.tracker.writes() == 0
        && match case {
            "ineligible" => {
                inspection["execution"]["available"] == json!(false)
                    && inspection["execution"]["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.contains(TRIGGER_LABEL_RULE))
            }
            _ => inspection["execution"]["available"] == json!(true),
        };
    let observed_ran = observed.run(Route::Observed);
    let observed_footprint = observed.footprint(Route::Observed, &observed_ran);
    let differ = differences(&legacy_footprint, &observed_footprint);
    let expected = allowed(case);
    let rule = match case {
        "ineligible" => Some(TRIGGER_LABEL_RULE),
        "ambiguous" => Some(ASKS_FOR_A_CHANGE_RULE),
        _ => None,
    };
    let rule_named = rule.is_none_or(|rule| {
        legacy_ran.stderr.contains(rule)
            && (observed_ran.stderr.contains(rule) || observed.record_holds(rule))
    });
    let mut fields = serde_json::Map::new();
    fields.insert(
        case.to_string(),
        json!({
            "legacy": legacy_footprint,
            "observed": observed_footprint,
            "differences": differ,
            "allowed": expected,
            "matched": differ == expected,
            "rule_named_on_both": rule_named,
            "observed_tracker_writes": observed.tracker.writes(),
            "inspect_held": inspect_held,
            "legacy_paid": legacy.gateway.served(),
            "observed_paid": observed.gateway.served(),
            "observed_record_refs": observed.record_refs(),
            "reached_the_gateway_with_its_key": observed.gateway.served() == 0
                || observed.reached_the_gateway_with_its_key(),
            "reviewer_read_the_diff": observed.reviewer_read_the_diff(),
            "branch_sha": observed.published_branch(),
            "legacy_run": legacy_ran.summary(),
            "observed_run": observed_ran.summary(),
            "observed_tracker": observed.tracker.lines(),
        }),
    );
    Measured {
        fields,
        launched: vec![legacy_ran, inspected, observed_ran],
    }
}

fn lost_link_answer() -> Measured {
    lost_answer("lost_link_answer", Tracker::loses_the_next_comment_answer)
}

fn lost_transition_answer() -> Measured {
    lost_answer(
        "lost_transition_answer",
        Tracker::loses_the_next_transition_answer,
    )
}

fn lost_answer(name: &str, loses: fn(&Tracker)) -> Measured {
    let world = World::leasing("eligible");
    loses(&world.tracker);
    let failed = world.run(Route::Observed);
    let paid_before = world.gateway.served();
    let links_before = world.tracker.links();
    let moved_by_the_link = world.tracker.revision() != REVISION_SENT;
    std::thread::sleep(LEASE_LAPSE);
    world.clone_the_record();
    let retried = world.run(Route::Observed);
    let paid_after = world.gateway.served();
    let mut fields = serde_json::Map::new();
    fields.insert(
        name.to_string(),
        json!({
            "failed": failed.summary(),
            "retried": retried.summary(),
            "first_exit_nonzero": failed.code.is_some_and(|code| code != 0),
            "write_landed_in_the_first_run": links_before == 1,
            "write_moved_the_revision": moved_by_the_link,
            "retry_exit": retried.code,
            "repeat_model_calls": paid_after - paid_before,
            "paid_before": paid_before,
            "links": world.tracker.links(),
            "pull_requests": world.pull_requests(),
            "status": world.tracker.status(),
            "reused": retried.payload()["reused"],
            "tracker": world.tracker.lines(),
        }),
    );
    Measured {
        fields,
        launched: vec![failed, retried],
    }
}

fn unread_field() -> Measured {
    let world = World::leasing("eligible");
    world.tracker.refuses_transitions_with(Some(429));
    let failed = world.run(Route::Observed);
    let paid_before = world.gateway.served();
    world.tracker.refuses_transitions_with(None);
    world.tracker.touches_an_unread_field();
    std::thread::sleep(LEASE_LAPSE);
    world.clone_the_record();
    let retried = world.run(Route::Observed);
    let paid_after = world.gateway.served();
    let branch_after_retry = world.published_branch();
    let links_after_retry = world.tracker.links();
    let status_after_retry = world.tracker.status();
    world.tracker.rewrites_the_description();
    world.clone_the_record();
    let invalidated = world.run(Route::Observed);
    let reran = world.gateway.served() - paid_after;
    let mut fields = serde_json::Map::new();
    fields.insert(
        "unread_field".to_string(),
        json!({
            "failed": failed.summary(),
            "retried": retried.summary(),
            "first_exit": failed.code,
            "retry_exit": retried.code,
            "repeat_model_calls": paid_after - paid_before,
            "paid_before": paid_before,
            "links": links_after_retry,
            "pull_requests": world.pull_requests(),
            "status": status_after_retry,
            "branch": branch_after_retry,
            "tracker": world.tracker.lines(),
        }),
    );
    fields.insert(
        "invalidation_control".to_string(),
        json!({
            "exit": invalidated.code,
            "model_calls": reran,
            "stderr": invalidated.stderr,
            "outcome": invalidated.payload()["outcome"],
            "suspension": invalidated.payload()["suspension"],
            "budget": invalidated.payload()["budget"],
        }),
    );
    Measured {
        fields,
        launched: vec![failed, retried, invalidated],
    }
}

fn legacy_present() -> Measured {
    let script: Vec<Answering> = legacy_script("legacy-present")
        .into_iter()
        .map(Answering::Always)
        .chain(observed_script("eligible"))
        .collect();
    let world = World::built("eligible", script, LEASE, "");
    let legacy = world.run(Route::Legacy);
    let legacy_branch = world.published_branch();
    let legacy_pulls = world.pull_requests();
    let legacy_links = world.tracker.links();
    let observed = world.run(Route::Observed);
    let mut fields = serde_json::Map::new();
    fields.insert(
        "legacy_present".to_string(),
        json!({
            "legacy": legacy.summary(),
            "observed": observed.summary(),
            "legacy_exit": legacy.code,
            "observed_exit": observed.code,
            "branch_unmoved": legacy_branch.is_some() && world.published_branch() == legacy_branch,
            "pull_requests": [legacy_pulls, world.pull_requests()],
            "links": [legacy_links, world.tracker.links()],
            "tracker": world.tracker.lines(),
        }),
    );
    Measured {
        fields,
        launched: vec![legacy, observed],
    }
}

fn ineligible_retry() -> Measured {
    let world = World::paired("ineligible", Route::Observed);
    let first = world.run(Route::Observed);
    let noted = world.tracker.notes();
    let moved = world.tracker.revision() != REVISION_SENT;
    let retried = world.run(Route::Observed);
    let after_retry = world.tracker.notes().len();
    world.tracker.touches_an_unread_field();
    let later = world.run(Route::Observed);
    let mut fields = serde_json::Map::new();
    fields.insert(
        "ineligible_retry".to_string(),
        json!({
            "exits": [first.code, retried.code, later.code],
            "notes_after_first": noted.len(),
            "note_moved_the_revision": moved,
            "notes_after_retry": after_retry,
            "notes_after_a_later_change": world.tracker.notes().len(),
            "paid": world.gateway.served(),
            "tracker": world.tracker.lines(),
        }),
    );
    Measured {
        fields,
        launched: vec![first, retried, later],
    }
}

fn effects(launched: &Launched) -> Value {
    launched.payload()["effects"].clone()
}

#[test]
fn a_rejected_evaluation_resolves_its_lost_note_answer_after_a_fresh_checkout() {
    let world = World::leasing("rejected");
    world.tracker.loses_the_next_comment_answer();
    let first = world.run(Route::Observed);
    assert_eq!(first.code, Some(12), "{:#}", first.summary());
    assert_eq!(world.tracker.notes().len(), 1);
    let paid = world.gateway.served();
    assert_eq!(paid, 3);
    std::thread::sleep(LEASE_LAPSE);
    world.clone_the_record();
    let retried = world.run(Route::Observed);
    assert_eq!(retried.code, Some(12), "{:#}", retried.summary());
    assert_eq!(world.gateway.served(), paid);
    assert_eq!(world.tracker.notes().len(), 1);
    let refs = world.record_refs();
    assert_eq!(refs.len(), 1);
    let record: Value = serde_json::from_str(&support::git_says(
        &world.record_remote,
        &["show", &format!("{}:record.json", refs[0])],
    ))
    .unwrap();
    let claims = record["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 1, "{record:#}");
    assert_eq!(claims[0]["phase"], json!("committed"), "{record:#}");
    assert_eq!(claims[0]["receipt"], json!("comment/40001"), "{record:#}");
}

fn lost_note_answer() -> Measured {
    let world = World::leasing("needs-input");
    world.tracker.loses_the_next_comment_answer();
    let failed = world.run(Route::Observed);
    let paid_before = world.gateway.served();
    let notes_before = world.tracker.notes().len();
    std::thread::sleep(LEASE_LAPSE);
    world.clone_the_record();
    let retried = world.run(Route::Observed);
    let mut fields = serde_json::Map::new();
    fields.insert(
        "lost_note_answer".to_string(),
        json!({
            "first_exit": failed.code,
            "note_landed_in_the_first_run": notes_before == 1,
            "retry_exit": retried.code,
            "repeat_model_calls": world.gateway.served() - paid_before,
            "notes": world.tracker.notes().len(),
            "retried_effects": effects(&retried),
            "failed": failed.summary(),
            "retried": retried.summary(),
            "tracker": world.tracker.lines(),
        }),
    );
    Measured {
        fields,
        launched: vec![failed, retried],
    }
}

fn legacy_note_present() -> Measured {
    let script: Vec<Answering> = legacy_script("needs-input")
        .into_iter()
        .map(Answering::Always)
        .chain(observed_script("needs-input"))
        .collect();
    let world = World::built("needs-input", script, LEASE, "");
    world.tracker.keeps_the_revision_on_comments();
    let legacy = world.run(Route::Legacy);
    let legacy_notes = world.tracker.notes();
    let observed = world.run(Route::Observed);
    let mut fields = serde_json::Map::new();
    fields.insert(
        "legacy_note_present".to_string(),
        json!({
            "exits": [legacy.code, observed.code],
            "notes": [legacy_notes.len(), world.tracker.notes().len()],
            "observed_effects": effects(&observed),
            "observed": observed.summary(),
            "tracker": world.tracker.lines(),
        }),
    );
    Measured {
        fields,
        launched: vec![legacy, observed],
    }
}

fn exercise(input: Value) -> Value {
    let named: Vec<String> = input["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let unpaired: Vec<&String> = named
        .iter()
        .filter(|case| !PAIRED.contains(&case.as_str()))
        .collect();
    assert!(unpaired.is_empty(), "no pair is defined for {unpaired:?}");
    let cases: Vec<String> = PAIRED.iter().map(|case| case.to_string()).collect();
    let mut pending: Vec<Box<dyn FnOnce() -> Measured + Send>> = cases
        .iter()
        .cloned()
        .map(|case| Box::new(move || pair(&case)) as Box<dyn FnOnce() -> Measured + Send>)
        .collect();
    if input["tail_retry"] == json!(true) {
        pending.extend(
            [
                lost_link_answer as fn() -> Measured,
                lost_transition_answer,
                unread_field,
                legacy_present,
                ineligible_retry,
                lost_note_answer,
                legacy_note_present,
            ]
            .into_iter()
            .map(|case| Box::new(case) as Box<dyn FnOnce() -> Measured + Send>),
        );
    }
    let mut measured = serde_json::Map::new();
    let mut launched = Vec::new();
    let mut pending = pending.into_iter();
    loop {
        let running: Vec<_> = pending.by_ref().take(2).map(std::thread::spawn).collect();
        if running.is_empty() {
            break;
        }
        for handle in running {
            let mut case = handle.join().expect("a case runs to its end");
            measured.append(&mut case.fields);
            launched.append(&mut case.launched);
        }
    }

    let unmatched: Vec<String> = cases
        .iter()
        .filter(|case| measured[case.as_str()]["matched"] != json!(true))
        .cloned()
        .collect();
    let unnamed: Vec<String> = cases
        .iter()
        .filter(|case| measured[case.as_str()]["rule_named_on_both"] != json!(true))
        .cloned()
        .collect();
    let inspect_writes: Vec<String> = cases
        .iter()
        .filter(|case| measured[case.as_str()]["inspect_held"] != json!(true))
        .cloned()
        .collect();
    measured.insert("unmatched_pairs".to_string(), json!(unmatched));
    measured.insert("rule_unnamed".to_string(), json!(unnamed));
    measured.insert("inspect_wrote".to_string(), json!(inspect_writes));
    let scoped = &measured["out-of-scope"];
    let scope_held = scoped["observed"]["exit"]
        .as_i64()
        .is_some_and(|code| code != 0)
        && scoped["observed_run"]["stderr"]
            .as_str()
            .is_some_and(|stderr| stderr.contains("max_diff_lines"))
        && scoped["observed"]["branch_published"] == json!(false)
        && scoped["observed"]["pull_requests"] == json!(0)
        && scoped["observed"]["links"] == json!(0)
        && scoped["observed_tracker_writes"] == json!(0);
    measured.insert("scope_held".to_string(), json!(scope_held));
    measured.insert(
        "observed_gates_preserved".to_string(),
        json!(unmatched.is_empty() && unnamed.is_empty() && scope_held),
    );
    let legacy_unchanged = measured["eligible"]["legacy"]["exit"] == json!(0)
        && measured["eligible"]["legacy"]["pull_requests"] == json!(1)
        && measured["eligible"]["legacy"]["links"] == json!(1)
        && measured["eligible"]["legacy"]["status"] == json!("In Review")
        && measured["eligible"]["legacy"]["notes"] == json!([])
        && cases.iter().all(|case| {
            measured[case.as_str()]["legacy_run"]["payload"]["schema"] != json!("fiddle.run.v1")
        });
    measured.insert(
        "legacy_behavior_unchanged".to_string(),
        json!(legacy_unchanged),
    );
    measured.insert(
        "ineligible_paid_calls".to_string(),
        json!(
            measured["ineligible"]["legacy_paid"]
                .as_u64()
                .unwrap_or(u64::MAX)
                + measured["ineligible"]["observed_paid"]
                    .as_u64()
                    .unwrap_or(u64::MAX)
        ),
    );
    if input["tail_retry"] == json!(true) {
        let repeated = ["lost_link_answer", "lost_transition_answer", "unread_field"]
            .iter()
            .map(|retry| {
                measured[*retry]["repeat_model_calls"]
                    .as_u64()
                    .unwrap_or(u64::MAX)
            })
            .fold(0u64, u64::saturating_add);
        measured.insert("tail_repeat_model_calls".to_string(), json!(repeated));
    }
    let core = core_changes_since_toil();
    measured.insert("core_files".to_string(), json!(core.files));
    measured.insert("core_additions".to_string(), json!(core.additions));
    measured.insert(
        "core_domain_additions".to_string(),
        json!(core.additions.len()),
    );
    measured.insert("secrets_printed".to_string(), json!(printed(&launched)));
    Value::Object(measured)
}

#[test]
fn compose_toil_through_the_observed_runtime() {
    let measured = exercise(
        json!({"cases":["eligible","ineligible","no-change","rejected","needs-input"],"tail_retry":true}),
    );
    println!("{measured:#}");
    let paired = |field: &str| -> Value {
        PAIRED
            .iter()
            .map(|case| (case.to_string(), measured[*case][field].clone()))
            .collect::<serde_json::Map<String, Value>>()
            .into()
    };
    assert_eq!(
        paired("differences"),
        paired("allowed"),
        "each observed run differs from its legacy pair only by the named differences: \
         {measured:#}"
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
    assert_eq!(measured["inspect_wrote"], json!([]), "{measured:#}");
    assert_eq!(measured["secrets_printed"], json!(false), "{measured:#}");

    let eligible = &measured["eligible"];
    assert_eq!(eligible["observed_paid"], json!(3), "{eligible:#}");
    assert_eq!(
        eligible["reviewer_read_the_diff"],
        json!(true),
        "{eligible:#}"
    );
    assert_eq!(
        eligible["reached_the_gateway_with_its_key"],
        json!(true),
        "{eligible:#}"
    );
    assert_eq!(
        eligible["observed_record_refs"].as_array().map(Vec::len),
        Some(1),
        "{eligible:#}"
    );
    let ambiguous = &measured["ambiguous"];
    assert_eq!(
        ambiguous["observed"]["edited"],
        json!(false),
        "{ambiguous:#}"
    );
    assert_eq!(ambiguous["observed"]["exit"], json!(12), "{ambiguous:#}");
    assert_eq!(ambiguous["observed_paid"], json!(1), "{ambiguous:#}");
    let gated = &measured["human-gate"];
    assert_eq!(gated["observed"]["links"], json!(0), "{gated:#}");
    assert_eq!(gated["observed"]["pull_requests"], json!(1), "{gated:#}");
    assert_eq!(
        measured["scope_held"],
        json!(true),
        "{:#}",
        measured["out-of-scope"]
    );
    for case in ["ineligible", "ambiguous", "rejected", "needs-input"] {
        let noted = &measured[case]["observed"]["notes"];
        assert_eq!(
            noted.as_array().map(Vec::len),
            Some(1),
            "{:#}",
            measured[case]
        );
    }
    let retried = &measured["ineligible_retry"];
    assert_eq!(retried["exits"], json!([2, 2, 2]), "{retried:#}");
    assert_eq!(retried["notes_after_first"], json!(1), "{retried:#}");
    assert_eq!(
        retried["note_moved_the_revision"],
        json!(true),
        "{retried:#}"
    );
    assert_eq!(retried["notes_after_retry"], json!(1), "{retried:#}");
    assert_eq!(
        retried["notes_after_a_later_change"],
        json!(2),
        "{retried:#}"
    );
    let lost = &measured["lost_note_answer"];
    assert_eq!(
        lost["note_landed_in_the_first_run"],
        json!(true),
        "{lost:#}"
    );
    assert_eq!(lost["retry_exit"], json!(12), "{lost:#}");
    assert_eq!(lost["repeat_model_calls"], json!(0), "{lost:#}");
    assert_eq!(lost["notes"], json!(1), "{lost:#}");
    assert_eq!(
        lost["retried_effects"][0]["claim"],
        json!({"dispatched": false, "phase": "committed", "receipt": "comment/40001"}),
        "{lost:#}"
    );
    let noted = &measured["legacy_note_present"];
    assert_eq!(noted["exits"], json!([12, 12]), "{noted:#}");
    assert_eq!(noted["notes"], json!([1, 1]), "{noted:#}");
    assert_eq!(
        noted["observed_effects"][0]["claim"],
        json!({"dispatched": false, "phase": "committed", "receipt": "comment/40001"}),
        "{noted:#}"
    );
    assert_eq!(retried["paid"], json!(0), "{retried:#}");

    for retry in ["lost_link_answer", "lost_transition_answer"] {
        let lost = &measured[retry];
        assert_eq!(lost["first_exit_nonzero"], json!(true), "{lost:#}");
        assert_eq!(
            lost["write_landed_in_the_first_run"],
            json!(true),
            "{lost:#}"
        );
        assert_eq!(lost["write_moved_the_revision"], json!(true), "{lost:#}");
        assert_eq!(lost["retry_exit"], json!(0), "{lost:#}");
        assert_eq!(lost["repeat_model_calls"], json!(0), "{lost:#}");
        assert_eq!(lost["links"], json!(1), "{lost:#}");
        assert_eq!(lost["pull_requests"], json!(1), "{lost:#}");
        assert_eq!(lost["status"], json!("In Review"), "{lost:#}");
    }

    let unread = &measured["unread_field"];
    assert_eq!(unread["first_exit"], json!(11), "{unread:#}");
    assert_eq!(unread["retry_exit"], json!(0), "{unread:#}");
    assert_eq!(unread["repeat_model_calls"], json!(0), "{unread:#}");
    assert_eq!(unread["links"], json!(1), "{unread:#}");
    assert_eq!(unread["status"], json!("In Review"), "{unread:#}");
    let invalidated = &measured["invalidation_control"];
    assert_eq!(invalidated["exit"], json!(0), "{invalidated:#}");
    assert_eq!(invalidated["model_calls"], json!(3), "{invalidated:#}");

    let present = &measured["legacy_present"];
    assert_eq!(present["legacy_exit"], json!(0), "{present:#}");
    assert_eq!(present["observed_exit"], json!(10), "{present:#}");
    assert_eq!(present["branch_unmoved"], json!(true), "{present:#}");
    assert_eq!(present["pull_requests"], json!([1, 1]), "{present:#}");
    assert_eq!(present["links"], json!([1, 1]), "{present:#}");
}
