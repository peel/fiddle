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
const DECIDER: &str = "70121:operator";
const GATE_POLICY: &str = "[github.policy]\n\"ensure_branch_published\" = \"require_human\"\n\n\
     [jira.decision]\nauthorized = [\"70121:operator\"]\n";
const SELF_ENTITLED_POLICY: &str =
    "[github.policy]\n\"ensure_branch_published\" = \"require_human\"\n\n\
     [jira.decision]\nauthorized = [\"70121:operator\", \"70121:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\"]\n";
const SELF_GATED_POLICY: &str =
    "[github.policy]\n\"ensure_branch_published\" = \"require_human\"\n\
     \"jira.comment_added\" = \"require_human\"\n\n\
     [jira.decision]\nauthorized = [\"70121:operator\"]\n";
const INTERPRETER_NEEDLE: &str = "QUESTION PUT TO THE PERSON:";
const GATE_ASKED: &str = "May fiddle make the effect named below? Answer approve, reject with a \
     reason, or say what to do instead.\n<!-- fiddle:decision -->";
const CLOSING_NEEDLE: &str = "fiddle will not make the effect it asked about";
const APPROVED: &str = r#"{"decision":"approve","redirect":null,"evidence":"approve"}"#;
const REFUSED: &str =
    r#"{"decision":"reject","redirect":null,"evidence":"not before the release freeze"}"#;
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
const LEDGER_TOKEN: &str = "fl-observed-ledger-token-never-printed-4b1c";
const LEDGER_TOKEN_VARIABLE: &str = "FIDDLE_LEDGER_TOKEN_UNDER_TEST";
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
        "human-gate" => json!({"exit": [20, 10], "notes": [[], [GATE_ASKED]]}),
        _ => json!({}),
    }
}

struct Posted {
    body: String,
    at: String,
    author: String,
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
    myself_refused_with: Option<u16>,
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
            myself_refused_with: None,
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
                        unbound(
                            sent["body"]["content"][0]["content"][0]["text"]
                                .as_str()
                                .unwrap_or_default(),
                        )
                    },
                )
            })
            .collect()
    }

    fn lines(&self) -> Vec<String> {
        self.held().lines.clone()
    }

    fn replies(&self, author: &str, text: &str) {
        let mut held = self.held();
        held.moved();
        let at = held
            .ticket
            .as_ref()
            .map(|ticket| ticket.revision.clone())
            .unwrap_or_default();
        held.comments.push(Posted {
            body: json!({"body": paragraph(text)}).to_string(),
            at,
            author: author.to_string(),
        });
    }

    fn questions(&self) -> usize {
        self.comments()
            .iter()
            .filter(|body| body.contains("fiddle:decision"))
            .count()
    }

    fn closings(&self) -> usize {
        self.comments()
            .iter()
            .filter(|body| body.contains(CLOSING_NEEDLE))
            .count()
    }

    fn cannot_say_who_it_is(&self, status: u16) {
        self.held().myself_refused_with = Some(status);
    }

    fn writes(&self) -> usize {
        self.lines()
            .iter()
            .filter(|line| !line.starts_with("GET "))
            .count()
    }
}

fn unbound(text: &str) -> String {
    let opening = "<!-- fiddle:decision";
    match text.find(opening) {
        Some(at) => match text[at..].find("-->") {
            Some(end) => format!("{}{opening} -->{}", &text[..at], &text[at + end + 3..]),
            None => text.to_string(),
        },
        None => text.to_string(),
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
        ("GET", "/rest/api/3/myself") => match held.myself_refused_with {
            Some(status) => refusal(status),
            None => (200, json!({"accountId": FIDDLE_ACCOUNT}).to_string()),
        },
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
                author: FIDDLE_ACCOUNT.to_string(),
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
                "author": {"accountId": posted.author, "displayName": "someone"},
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

fn gated_script(interpreted: &str) -> Vec<Answering> {
    (0..24)
        .map(|_| {
            choosing(
                vec![
                    (INTERPRETER_NEEDLE, said(interpreted)),
                    (AMBIGUITY_NEEDLE, said(&judgement("eligible").to_string())),
                    (VERDICT_NEEDLE, said(&observed_verdict("eligible"))),
                ],
                said(&observed_answer("eligible")),
            )
        })
        .collect()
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

    fn ledgered(&self, ledger: &support::Ledger) {
        let spool = self
            .scenario
            .dir()
            .join("ledger-spool")
            .join("fiddle.ndjson");
        let mut document = std::fs::read_to_string(&self.observed_config).unwrap();
        document.push_str(&format!(
            "\n[ledger]\nendpoint = \"{}\"\ntoken = {{ env = \"{LEDGER_TOKEN_VARIABLE}\" }}\n\
             actor = \"fiddle-lane-agent\"\nspool = {}\n\n[ledger.outcomes]\n\
             finished = {{ outcome = \"done\" }}\nbroken = {{ outcome = \"failed\" }}\n\
             waiting = {{ outcome = \"waiting\" }}\nhanded_off = {{ outcome = \"rejected\" }}\n",
            ledger.url,
            toml_string(&spool),
        ));
        std::fs::write(&self.observed_config, document).unwrap();
    }

    fn raise_ledgered(&self, calls: u64) -> Launched {
        let calls = calls.to_string();
        self.launch_with(
            &self.observed_config,
            &[
                "budget",
                "raise",
                REFERENCE,
                "--capability",
                CAPABILITY,
                "--input",
                "{}",
                "--operator",
                "an-operator",
                "--reason",
                "the run needs more calls",
                "--max-calls",
                &calls,
            ],
            &[(LEDGER_TOKEN_VARIABLE, LEDGER_TOKEN)],
        )
    }

    fn budgeted(&self, calls: u64) {
        let document = std::fs::read_to_string(&self.observed_config).unwrap();
        assert!(document.contains("max_calls = 12\n"));
        std::fs::write(
            &self.observed_config,
            document.replace("max_calls = 12\n", &format!("max_calls = {calls}\n")),
        )
        .unwrap();
    }

    fn run_ledgered_human(&self) -> Launched {
        self.launched(
            &self.observed_config,
            &[
                "run",
                REFERENCE,
                "--capability",
                CAPABILITY,
                "--input",
                "{}",
            ],
            &[(LEDGER_TOKEN_VARIABLE, LEDGER_TOKEN)],
            &[],
        )
    }

    fn run_ledgered(&self, token: &str) -> Launched {
        self.launch_with(
            &self.observed_config,
            &[
                "run",
                REFERENCE,
                "--capability",
                CAPABILITY,
                "--input",
                "{}",
            ],
            &[(LEDGER_TOKEN_VARIABLE, token)],
        )
    }

    fn launch(&self, config: &Path, args: &[&str]) -> Launched {
        self.launch_with(config, args, &[])
    }

    fn launch_with(&self, config: &Path, args: &[&str], extra: &[(&str, &str)]) -> Launched {
        self.launched(config, args, extra, &["--json"])
    }

    fn launched(
        &self,
        config: &Path,
        args: &[&str],
        extra: &[(&str, &str)],
        format: &[&str],
    ) -> Launched {
        let mut command = std::process::Command::new(support::fiddle_binary());
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(support::TRANSCRIPT_SWITCH);
        let out = command
            .args(args)
            .args(["--config", path(config)])
            .args(format)
            .env(MODEL_CREDENTIAL, MODEL_SENTINEL)
            .env(FORGE_CREDENTIAL, FORGE_SENTINEL)
            .env(JIRA_USER, "nobody@example.com")
            .env(JIRA_TOKEN, JIRA_SENTINEL)
            .envs(extra.iter().copied())
            .output()
            .unwrap();
        Launched {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn run(&self, route: Route) -> Launched {
        self.run_switched(route, None)
    }

    fn run_switched(&self, route: Route, switch: Option<&str>) -> Launched {
        let extra: Vec<(&str, &str)> = switch
            .map(|value| (support::TRANSCRIPT_SWITCH, value))
            .into_iter()
            .collect();
        match route {
            Route::Legacy => {
                self.launch_with(&self.scenario.config_path(), &["run", REFERENCE], &extra)
            }
            Route::Observed => self.launch_with(
                &self.observed_config,
                &[
                    "run",
                    REFERENCE,
                    "--capability",
                    CAPABILITY,
                    "--input",
                    "{}",
                ],
                &extra,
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
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/fiddle/records/fiddle/",
            ],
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

    fn record_claims(&self) -> Vec<String> {
        self.record_refs()
            .iter()
            .flat_map(|reference| {
                let record: Value = serde_json::from_str(&support::git_says(
                    &self.record_remote,
                    &["show", &format!("{reference}:record.json")],
                ))
                .unwrap_or(Value::Null);
                record["claims"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|claim| claim["operation"].as_str().unwrap_or_default().to_string())
                    .collect::<Vec<_>>()
            })
            .collect()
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
    let toil = "crates/fiddle-runtime/src/toil/factory.rs";
    let introduced = support::git_says(
        &root,
        &["log", "--diff-filter=A", "--format=%H", "--", toil],
    );
    let commit = introduced
        .lines()
        .last()
        .unwrap_or_else(|| panic!("refusing to measure core additions: no commit added {toil}"));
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
                additions.extend(
                    support::core_shape::added(&before, &after)
                        .into_iter()
                        .map(|shape| format!("{file}: {shape}")),
                );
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
    support::core_shape::core_shape(source).unwrap_or_else(|error| {
        panic!("refusing to measure core additions: cannot parse {file}: {error}")
    })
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

impl World {
    fn transcript_lines(&self) -> Vec<Value> {
        let dir = self.scenario.report_dir().join("transcript");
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

    fn transcript_records(&self, kind: &str) -> usize {
        self.transcript_lines()
            .iter()
            .filter(|line| line["record"] == json!(kind))
            .count()
    }
}

#[test]
fn an_observed_toil_run_records_one_sent_record_for_each_model_request() {
    let world = World::paired("eligible", Route::Observed);
    let run = world.run(Route::Observed);
    let served = world.gateway.served();
    let sent = world.transcript_records("sent");
    println!("{sent} sent records for {served} model requests");
    assert!(served > 0, "{:#}", run.summary());
    assert_eq!(
        sent,
        served,
        "every model request is in the transcript: {:#}",
        run.summary()
    );
    assert_eq!(world.transcript_records("spent"), served);
    let turns: Vec<u64> = world
        .transcript_lines()
        .iter()
        .filter(|line| line["record"] == json!("sent"))
        .filter_map(|line| line["turn"].as_u64())
        .collect();
    assert_eq!(
        turns,
        (1..=served as u64).collect::<Vec<_>>(),
        "the sent records count turns over the one file"
    );
    let text: Vec<String> = world
        .transcript_lines()
        .iter()
        .map(Value::to_string)
        .collect();
    for secret in SECRETS {
        assert!(
            text.iter().all(|line| !line.contains(secret)),
            "no secret in the transcript"
        );
    }
    assert!(
        run.stderr.contains("fiddle wrote the model transcript"),
        "{:#}",
        run.summary()
    );

    let off = World::paired("eligible", Route::Observed);
    let quiet = off.run_switched(Route::Observed, Some("0"));
    assert!(off.gateway.served() > 0, "{:#}", quiet.summary());
    assert_eq!(
        off.transcript_records("sent"),
        0,
        "0 turns the transcript off"
    );
}

#[test]
fn an_observed_toil_run_exports_one_run_with_one_usage_line_for_its_model() {
    let token = LEDGER_TOKEN;
    let ledger = support::Ledger::answering(support::Answers::Factory);
    let world = World::paired("eligible", Route::Observed);
    world.ledgered(&ledger);
    let run = world.run_ledgered(token);
    let served = world.gateway.served() as u64;
    let posted = ledger.posted();
    assert_eq!(
        posted.len(),
        1,
        "one batch at the activation boundary: {:#}",
        run.summary()
    );
    let batch: Value = serde_json::from_slice(&posted[0]).unwrap();
    let finished: Vec<&Value> = batch["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|record| record["type"] == "run.finished")
        .collect();
    assert_eq!(finished.len(), 1, "{batch:#}");
    let usage = &finished[0]["usage"];
    println!("usage {usage} over {served} model requests");
    assert!(served > 0);
    assert_eq!(usage.as_array().map(Vec::len), Some(1), "{batch:#}");
    assert_eq!(usage[0]["model"], json!("a-model"), "{batch:#}");
    assert_eq!(
        usage[0]["calls"],
        json!(served),
        "one call per served request: {batch:#}"
    );
    assert_eq!(usage[0]["input_tokens"], json!(150 * served), "{batch:#}");
    assert_eq!(
        run.payload()["export"]["status"],
        json!("delivered"),
        "{:#}",
        run.summary()
    );
    assert!(!run.stdout.contains(token) && !run.stderr.contains(token));
    assert!(!String::from_utf8_lossy(&posted[0]).contains(token));
}

fn batches(ledger: &support::Ledger) -> Vec<Value> {
    ledger
        .posted()
        .iter()
        .map(|batch| serde_json::from_slice(batch).unwrap())
        .collect()
}

fn finished_usage(batch: &Value) -> Value {
    batch["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["type"] == "run.finished")
        .map(|record| record["usage"].clone())
        .unwrap_or(Value::Null)
}

#[test]
fn a_suspended_run_and_its_resume_export_every_charged_call_once() {
    let ledger = support::Ledger::answering(support::Answers::Factory);
    let world = World::leasing("eligible");
    world.budgeted(3);
    world.ledgered(&ledger);
    let first = world.run_ledgered(LEDGER_TOKEN);
    assert_eq!(first.code, Some(10), "{:#}", first.summary());
    let suspended = world.gateway.served() as u64;
    assert!(suspended > 0, "the run spends before it suspends");
    std::thread::sleep(LEASE_LAPSE);
    let raised = world.raise_ledgered(12);
    assert_eq!(raised.code, Some(0), "{:#}", raised.summary());
    let resumed = world.run_ledgered(LEDGER_TOKEN);
    assert_eq!(resumed.code, Some(0), "{:#}", resumed.summary());
    let served = world.gateway.served() as u64;
    assert!(served > suspended, "the resume sends its own requests");
    let usage: Vec<Value> = batches(&ledger).iter().map(finished_usage).collect();
    println!("usage {usage:?} over {suspended} then {served} served requests");
    assert_eq!(usage.len(), 2, "one batch for each run: {usage:?}");
    assert_eq!(usage[0][0]["calls"], json!(suspended), "{usage:?}");
    assert_eq!(
        usage[0][0]["input_tokens"],
        json!(150 * suspended),
        "{usage:?}"
    );
    assert_eq!(usage[1][0]["calls"], json!(served - suspended), "{usage:?}");
    assert_eq!(
        usage[1][0]["input_tokens"],
        json!(150 * (served - suspended)),
        "{usage:?}"
    );
}

#[test]
fn a_rejected_observed_run_exports_the_calls_it_charged() {
    let ledger = support::Ledger::answering(support::Answers::Factory);
    let world = World::leasing("rejected");
    world.ledgered(&ledger);
    let run = world.run_ledgered(LEDGER_TOKEN);
    assert_eq!(run.code, Some(12), "{:#}", run.summary());
    let served = world.gateway.served() as u64;
    let posted = batches(&ledger);
    assert_eq!(posted.len(), 1, "{:#}", run.summary());
    let finished: Vec<&Value> = posted[0]["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|record| record["type"] == "run.finished")
        .collect();
    println!("{} over {served} served requests", finished[0]);
    assert_eq!(finished[0]["outcome"], json!("rejected"), "{:#}", posted[0]);
    assert_eq!(
        finished[0]["usage"][0]["calls"],
        json!(served),
        "{:#}",
        posted[0]
    );
    assert!(run.stderr.contains("export = delivered"), "{}", run.stderr);
    assert!(!run.stderr.contains(LEDGER_TOKEN) && !run.stdout.contains(LEDGER_TOKEN));
}

#[test]
fn a_rerun_with_no_new_request_exports_no_usage_and_counts_nothing_twice() {
    let ledger = support::Ledger::answering(support::Answers::Factory);
    let world = World::leasing("eligible");
    world.ledgered(&ledger);
    let first = world.run_ledgered(LEDGER_TOKEN);
    assert_eq!(first.code, Some(0), "{:#}", first.summary());
    let paid = world.gateway.served() as u64;
    std::thread::sleep(LEASE_LAPSE);
    world.clone_the_record();
    let rerun = world.run_ledgered(LEDGER_TOKEN);
    assert_eq!(rerun.code, Some(0), "{:#}", rerun.summary());
    assert_eq!(
        world.gateway.served() as u64,
        paid,
        "the rerun sends no request"
    );
    assert_eq!(
        rerun.payload()["export"]["status"],
        json!("delivered"),
        "{:#}",
        rerun.summary()
    );
    let usage: Vec<Value> = batches(&ledger).iter().map(finished_usage).collect();
    println!("usage {usage:?} after {paid} served requests");
    assert_eq!(usage.len(), 2, "{usage:?}");
    assert_eq!(usage[0][0]["calls"], json!(paid), "{usage:?}");
    assert_eq!(usage[1], json!([]), "the rerun charged nothing: {usage:?}");
}

#[test]
fn a_human_observed_run_prints_its_export() {
    let ledger = support::Ledger::answering(support::Answers::Factory);
    let world = World::leasing("eligible");
    world.ledgered(&ledger);
    let run = world.run_ledgered_human();
    assert_eq!(run.code, Some(0), "{:#}", run.summary());
    println!("{}", run.stdout);
    assert!(
        run.stdout.lines().any(|line| line == "export = delivered"),
        "{:#}",
        run.summary()
    );
    assert_eq!(ledger.posted().len(), 1);
    assert!(!run.stdout.contains(LEDGER_TOKEN) && !run.stderr.contains(LEDGER_TOKEN));
}

#[test]
fn a_charged_request_the_log_never_saw_refuses_the_export() {
    let ledger = support::Ledger::answering(support::Answers::Factory);
    let unanswered = (0..12)
        .map(|_| {
            choosing(
                vec![
                    (AMBIGUITY_NEEDLE, said(&judgement("eligible").to_string())),
                    (
                        VERDICT_NEEDLE,
                        support::refused(500, "Internal Server Error", json!({"error": "lost"})),
                    ),
                ],
                said(&observed_answer("eligible")),
            )
        })
        .collect();
    let world = World::built("eligible", unanswered, SHORT_LEASE, "");
    world.ledgered(&ledger);
    let run = world.run_ledgered(LEDGER_TOKEN);
    let served = world.gateway.served();
    println!("{:#} after {served} served requests", run.summary());
    assert!(served > 0);
    assert!(
        run.stderr.contains("export = unexported"),
        "{:#}",
        run.summary()
    );
    let unrecorded = format!(
        "{served} model calls were answered and the journal holds {}",
        served - 1
    );
    assert!(run.stderr.contains(&unrecorded), "{:#}", run.summary());
    assert!(ledger.posted().is_empty(), "nothing is posted");
}

fn repair_footprint(
    exit: Option<i32>,
    repaired: Option<String>,
    files: usize,
    source: String,
) -> Value {
    json!({
        "exit": exit,
        "result_passes_the_check": repaired.as_deref().is_some_and(|text| text.contains("len - 1")),
        "files_changed": files,
        "source_untouched": source.trim() == support::BROKEN_FIXTURE.trim(),
    })
}

#[test]
fn the_observed_editor_does_the_fixture_repair_job() {
    let gateway = StubGateway::serving(support::a_real_repair());
    let scenario = Scenario::new();
    scenario.write_work_item("fiddle-m1-demo", "open");
    let fixture = scenario.write_fixture_repo();
    scenario.append_config(&format!(
        "[agent]\nmodel = \"a-model\"\nbase_url = \"{}\"\napi_key = {{ env = \"{MODEL_CREDENTIAL}\" }}\n\
         max_turns = 4\nmax_tokens = 512\nmax_changed_files = 4\ndeadline = \"300s\"\n\
         tool_timeout = \"300s\"\n\n[workspace]\nroot = {}\nfixture = {}\n\
         check = {{ program = \"grep\", args = [\"-q\", \"len - 1\", \"src/lib.rs\"] }}\n\
         command_timeout = \"300s\"\n",
        gateway.base_url(),
        toml_string(&scenario.dir().join("workspaces")),
        toml_string(&fixture),
    ));
    let legacy = scenario
        .run_command("beans:fiddle-m1-demo")
        .args(["--capability", "fixture_repair", "--json"])
        .env(MODEL_CREDENTIAL, MODEL_SENTINEL)
        .output()
        .unwrap();
    let payload: Value = serde_json::from_slice(&legacy.stdout).unwrap_or(Value::Null);
    let repaired_files = payload["capability_executions"][0]["evidence"][0]
        .as_str()
        .and_then(|evidence| evidence.strip_prefix("repair:"))
        .and_then(|rest| rest.split(':').next())
        .and_then(|count| count.parse().ok())
        .unwrap_or(0);
    let legacy_footprint = repair_footprint(
        legacy.status.code(),
        (payload["outcome"] == json!("completed")).then(|| support::REPAIRED_FIXTURE.to_string()),
        repaired_files,
        std::fs::read_to_string(fixture.join("src/lib.rs")).unwrap(),
    );

    let world = World::paired("eligible", Route::Observed);
    let base = support::git_says(&world.record_remote, &["rev-parse", "refs/heads/main"]);
    let ran = world.run(Route::Observed);
    let forge = world.forge.join("remote.git");
    let head = world.published_branch();
    let repaired = head
        .as_ref()
        .map(|sha| support::git_says(&forge, &["show", &format!("{sha}:src/lib.rs")]));
    let files = head.as_ref().map_or(0, |sha| {
        support::git_says(&forge, &["diff", "--name-only", base.trim(), sha])
            .lines()
            .count()
    });
    let observed_footprint = repair_footprint(
        ran.code,
        repaired,
        files,
        support::git_says(
            &world.record_remote,
            &["show", "refs/heads/main:src/lib.rs"],
        ),
    );
    assert_eq!(
        observed_footprint,
        legacy_footprint,
        "the observed editor does fixture_repair's job: {}",
        json!({"legacy": String::from_utf8_lossy(&legacy.stderr), "observed": ran.summary()})
    );
    assert_eq!(legacy_footprint["result_passes_the_check"], json!(true));
}

#[test]
fn an_approval_on_the_ticket_releases_the_gated_effect_once() {
    let world = World::built("eligible", gated_script(APPROVED), LEASE, GATE_POLICY);
    let observe = |ran: &Launched| {
        json!({
            "exit": ran.code,
            "questions": world.tracker.questions(),
            "branch": world.published_branch().is_some(),
            "pull_requests": world.pull_requests(),
            "interpreted": world.requests(INTERPRETER_NEEDLE),
        })
    };
    let asked = world.run(Route::Observed);
    let footprint_asked = observe(&asked);
    let writes_asked = world.tracker.writes();
    let waited = world.run(Route::Observed);
    let footprint_waited = observe(&waited);
    let writes_waited = world.tracker.writes();
    let edits_before_answer = world.requests(OBSERVED_EDIT_NEEDLE);
    world.tracker.replies(DECIDER, "approve");
    let approved = world.run(Route::Observed);
    let mut footprint_approved = observe(&approved);
    footprint_approved["links"] = json!(world.tracker.links());
    let edits_after_answer = world.requests(OBSERVED_EDIT_NEEDLE);
    let writes = world.tracker.writes();
    let again = world.run(Route::Observed);
    assert_eq!(
        json!([footprint_asked, footprint_waited, footprint_approved]),
        json!([
            {"exit": 10, "questions": 1, "branch": false, "pull_requests": 0, "interpreted": 0},
            {"exit": 10, "questions": 1, "branch": false, "pull_requests": 0, "interpreted": 0},
            {"exit": 0, "questions": 1, "branch": true, "pull_requests": 1, "interpreted": 1, "links": 1},
        ]),
        "asked once, waited without asking, and approved once: {}",
        json!([asked.summary(), waited.summary(), approved.summary()])
    );
    assert_eq!(
        (writes_waited, edits_after_answer),
        (writes_asked, edits_before_answer),
        "a rerun with no answer writes nothing on the ticket, and the answer does not edit again"
    );
    assert_eq!(again.code, Some(0), "{}", again.summary());
    assert_eq!(
        (world.tracker.writes(), world.pull_requests()),
        (writes, 1),
        "a rerun after the approval writes nothing on the ticket and opens no second pull request"
    );
    assert!(
        !printed(&[asked, waited, approved, again]),
        "no secret is printed"
    );
}

#[test]
fn an_approve_written_by_fiddles_own_account_approves_nothing() {
    let world = World::built(
        "eligible",
        gated_script(APPROVED),
        LEASE,
        SELF_ENTITLED_POLICY,
    );
    let asked = world.run(Route::Observed);
    world.tracker.replies(FIDDLE_ACCOUNT, "approve");
    let echoed = world.run(Route::Observed);
    assert_eq!(
        json!({
            "exits": [asked.code, echoed.code],
            "branch": world.published_branch().is_some(),
            "interpreted": world.requests(INTERPRETER_NEEDLE),
        }),
        json!({"exits": [10, 10], "branch": false, "interpreted": 0}),
        "a reply from the account fiddle writes as is never an answer, even when that account \
         is entitled: {}",
        json!([asked.summary(), echoed.summary()])
    );
}

#[test]
fn a_rejection_on_the_ticket_ends_rejected_and_closes_the_question_once() {
    let world = World::built("eligible", gated_script(REFUSED), LEASE, GATE_POLICY);
    let asked = world.run(Route::Observed);
    world
        .tracker
        .replies(DECIDER, "reject: not before the release freeze");
    let rejected = world.run(Route::Observed);
    let again = world.run(Route::Observed);
    let still = world.run(Route::Observed);
    assert_eq!(
        json!({
            "exits": [asked.code, rejected.code, again.code, still.code],
            "questions": world.tracker.questions(),
            "closings": world.tracker.closings(),
            "branch": world.published_branch().is_some(),
            "pull_requests": world.pull_requests(),
            "interpreted": world.requests(INTERPRETER_NEEDLE),
        }),
        json!({
            "exits": [10, 12, 12, 12],
            "questions": 1,
            "closings": 1,
            "branch": false,
            "pull_requests": 0,
            "interpreted": 1,
        }),
        "an entitled rejection ends the run rejected, later runs end the same way from the \
         record, and the question is closed once: {}",
        json!([
            asked.summary(),
            rejected.summary(),
            again.summary(),
            still.summary()
        ])
    );
}

#[test]
fn a_ticket_whose_writer_cannot_be_named_is_retried_and_written_to_by_nobody() {
    let world = World::built("eligible", gated_script(APPROVED), LEASE, GATE_POLICY);
    let asked = world.run(Route::Observed);
    world.tracker.replies(DECIDER, "approve");
    world.tracker.cannot_say_who_it_is(503);
    let writes = world.tracker.writes();
    let unnamed = world.run(Route::Observed);
    assert_eq!(
        json!({
            "exits": [asked.code, unnamed.code],
            "writes": world.tracker.writes() - writes,
            "branch": world.published_branch().is_some(),
            "interpreted": world.requests(INTERPRETER_NEEDLE),
        }),
        json!({"exits": [10, 11], "writes": 0, "branch": false, "interpreted": 0}),
        "with the account fiddle writes as unreadable, the ticket is unavailable and the run \
         ends retryable before it reads an answer: {}",
        json!([asked.summary(), unnamed.summary()])
    );
    assert!(
        unnamed.stderr.contains("`jira.issue` cannot be read now"),
        "the ticket fact is the refusal, not the gate: {}",
        unnamed.stderr
    );
}

#[test]
fn a_policy_that_gates_the_gate_question_is_refused_before_any_work() {
    let world = World::built("eligible", gated_script(APPROVED), LEASE, SELF_GATED_POLICY);
    let refused = world.run(Route::Observed);
    assert_eq!(
        json!({
            "exit": refused.code,
            "writes": world.tracker.writes(),
            "edited": world.requests(OBSERVED_EDIT_NEEDLE),
        }),
        json!({"exit": 2, "writes": 0, "edited": 0}),
        "{}",
        refused.summary()
    );
    assert!(
        refused.stderr.contains("jira.comment_added"),
        "the refusal names the effect the gate asks with: {}",
        refused.stderr
    );
}

fn publish_footprint(branch: bool, pull_requests: usize, checks_requested: usize) -> Value {
    json!({
        "branch_published": branch,
        "pull_requests": pull_requests,
        "checks_requested": checks_requested,
    })
}

fn dispatches(forge: &Path) -> usize {
    std::fs::read_to_string(forge.join("world"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| {
            entry["key"]
                .as_str()
                .is_some_and(|key| key.starts_with("POST") && key.contains("dispatches"))
        })
        .count()
}

fn with_workflow(config: &Path) {
    let document = std::fs::read_to_string(config).unwrap();
    std::fs::write(
        config,
        document.replace(
            "git = \"git\"\n",
            "git = \"git\"\nworkflow = \"verify.yml\"\n",
        ),
    )
    .unwrap();
}

#[test]
fn the_toil_tail_does_the_publish_change_job() {
    let legacy = World::paired("eligible", Route::Legacy);
    let work = legacy.scenario.dir().join("fixture");
    legacy.scenario.write_work_item("fiddle-m0-demo", "open");
    let document = std::fs::read_to_string(legacy.scenario.config_path()).unwrap();
    std::fs::write(
        legacy.scenario.config_path(),
        document.replace(
            "git = \"git\"\n",
            &format!(
                "git = \"git\"\nwork = {}\nworkflow = \"verify.yml\"\n",
                toml_string(&work)
            ),
        ),
    )
    .unwrap();
    let published = legacy.launch(
        &legacy.scenario.config_path(),
        &[
            "run",
            "beans:fiddle-m0-demo",
            "--capability",
            "publish_change",
        ],
    );
    let legacy_footprint = publish_footprint(
        !support::git_says(
            &legacy.forge.join("remote.git"),
            &["for-each-ref", "refs/heads/"],
        )
        .is_empty(),
        legacy.pull_requests(),
        dispatches(&legacy.forge),
    );

    let observed = World::paired("eligible", Route::Observed);
    with_workflow(&observed.observed_config);
    let ran = observed.run(Route::Observed);
    let observed_footprint = publish_footprint(
        observed.published_branch().is_some(),
        observed.pull_requests(),
        dispatches(&observed.forge),
    );

    assert_eq!(
        observed_footprint,
        legacy_footprint,
        "the toil tail does publish_change's job: {}",
        json!({"legacy": published.summary(), "observed": ran.summary()})
    );
    assert_eq!(
        legacy_footprint,
        json!({"branch_published": true, "pull_requests": 1, "checks_requested": 1}),
        "the legacy job itself is as publish.rs states it: {}",
        published.summary()
    );
}

const CHECK_EFFECT: &str = "ensure_check_requested";

const DISPATCH_SCRIPT: &str = "POST_repos_acme_icecube_actions_workflows_verify.yml_dispatches";

const NAMED_WORKFLOW: &str = "git = \"git\"\nworkflow = \"verify.yml\"\n";

fn without_workflow(config: &Path) {
    let document = std::fs::read_to_string(config).unwrap();
    assert!(document.contains(NAMED_WORKFLOW), "{document}");
    std::fs::write(config, document.replace(NAMED_WORKFLOW, "git = \"git\"\n")).unwrap();
}

fn names_a_workflow(config: &Path) -> bool {
    std::fs::read_to_string(config)
        .unwrap()
        .contains(NAMED_WORKFLOW)
}

fn stage_nodes(ran: &Launched) -> Vec<String> {
    ran.payload()["effects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|stage| stage["node"].as_str().map(str::to_string))
        .collect()
}

fn check_stages(ran: &Launched) -> usize {
    stage_nodes(ran)
        .iter()
        .filter(|node| node.ends_with("/check"))
        .count()
}

#[test]
fn a_deployment_with_no_workflow_leaves_no_trace_of_the_check_step() {
    let world = World::paired("eligible", Route::Observed);
    let ran = world.run(Route::Observed);
    assert_eq!(ran.code, Some(0), "{:#}", ran.summary());
    assert!(!names_a_workflow(&world.observed_config));
    assert_eq!(dispatches(&world.forge), 0, "no check run is requested");
    let nodes = stage_nodes(&ran);
    assert!(
        nodes.iter().any(|node| node.ends_with("/pull-request")),
        "the other tail steps ran: {nodes:?}"
    );
    assert_eq!(check_stages(&ran), 0, "no check stage: {nodes:?}");
    let claims = world.record_claims();
    assert!(
        claims
            .iter()
            .any(|claim| claim == "ensure_branch_published"),
        "the other tail steps claimed: {claims:?}"
    );
    assert!(
        !claims.iter().any(|claim| claim == CHECK_EFFECT),
        "no check claim is recorded: {claims:?}"
    );
}

#[test]
fn a_policy_with_no_rule_for_the_check_still_runs_without_a_workflow() {
    let world = World::built(
        "eligible",
        observed_script("eligible"),
        LEASE,
        "[github.policy]\n\"ensure_branch_published\" = \"allow\"\n",
    );
    let ran = world.run(Route::Observed);
    assert_eq!(ran.code, Some(0), "{:#}", ran.summary());
    assert!(world.published_branch().is_some());
    assert_eq!(world.pull_requests(), 1);
    assert_eq!(dispatches(&world.forge), 0);
    assert_eq!(check_stages(&ran), 0, "{:?}", stage_nodes(&ran));
}

#[test]
fn a_plan_made_with_a_workflow_requests_the_check_after_the_workflow_is_removed() {
    let world = World::leasing("eligible");
    with_workflow(&world.observed_config);
    let refused = world.forge.join("script").join(DISPATCH_SCRIPT);
    std::fs::write(&refused, "403 1 normal").unwrap();
    let first = world.run(Route::Observed);
    assert_eq!(first.code, Some(11), "{:#}", first.summary());
    assert_eq!(dispatches(&world.forge), 0);
    std::fs::remove_file(&refused).unwrap();
    without_workflow(&world.observed_config);
    std::thread::sleep(LEASE_LAPSE);
    world.clone_the_record();
    let resumed = world.run(Route::Observed);
    assert_eq!(resumed.code, Some(0), "{:#}", resumed.summary());
    assert_eq!(
        dispatches(&world.forge),
        1,
        "the plan named a workflow, so the check is requested"
    );
    assert_eq!(check_stages(&resumed), 1, "{:?}", stage_nodes(&resumed));
    let claims = world.record_claims();
    assert!(
        claims.iter().any(|claim| claim == CHECK_EFFECT),
        "{claims:?}"
    );
}

#[test]
fn a_plan_made_without_a_workflow_requests_no_check_after_one_is_added() {
    let world = World::leasing("eligible");
    world.tracker.refuses_transitions_with(Some(429));
    let first = world.run(Route::Observed);
    assert_eq!(first.code, Some(11), "{:#}", first.summary());
    world.tracker.refuses_transitions_with(None);
    with_workflow(&world.observed_config);
    assert!(names_a_workflow(&world.observed_config));
    std::thread::sleep(LEASE_LAPSE);
    world.clone_the_record();
    let resumed = world.run(Route::Observed);
    assert_eq!(resumed.code, Some(0), "{:#}", resumed.summary());
    assert_eq!(
        dispatches(&world.forge),
        0,
        "the plan named no workflow, so no check is requested"
    );
    assert_eq!(check_stages(&resumed), 0, "{:?}", stage_nodes(&resumed));
    assert!(
        !world
            .record_claims()
            .iter()
            .any(|claim| claim == CHECK_EFFECT),
        "{:?}",
        world.record_claims()
    );
}

#[test]
fn a_deny_rule_refuses_the_check_before_it_is_requested() {
    let world = World::built(
        "eligible",
        observed_script("eligible"),
        LEASE,
        "[github.policy]\n\"ensure_check_requested\" = \"deny\"\n",
    );
    with_workflow(&world.observed_config);
    let ran = world.run(Route::Observed);
    assert_eq!(ran.code, Some(20), "{:#}", ran.summary());
    assert!(ran.stderr.contains(CHECK_EFFECT), "{:#}", ran.summary());
    assert_eq!(world.pull_requests(), 1, "the steps before it ran");
    assert_eq!(dispatches(&world.forge), 0, "nothing was dispatched");
    assert!(
        world.published_branch().is_some(),
        "the steps before it ran"
    );
}
