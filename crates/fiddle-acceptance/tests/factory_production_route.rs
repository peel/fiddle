mod support;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use support::{
    accepted, capability_extension_binary, choosing, fiddle_binary, gh_stub_binary, git,
    toml_string, Answering, Reply, StubGateway, StubJira, CREDENTIAL_VARS, JIRA_ISSUE_KEY,
};

const CAPABILITY: &str = "fiddle.brief";
const UNLINKED: &str = "fiddle.unlinked";
const RECORD_PREFIX: &str = "fiddle/meta";
const REFERENCE: &str = "beans:brief-demo";
const WORK_ID: &str = "brief-demo";
const REPOSITORY: &str = "acme/r";
const PULL_REQUEST: u64 = 7;
const ORACLE_CHECK: &str = "fiddle/acceptance/brief.sh";
const MODEL: &str = "a-model";
const BRIEF_TEXT: &str = "the issue asks for a rename of the deprecated helper";
const PR_COMMENT: &str = "please keep the old name as an alias";
const REVIEW_NEEDLE: &str = "unsatisfied";

const MODEL_VARIABLE: &str = "LITELLM_API_KEY";
const JIRA_USER_VARIABLE: &str = "JIRA_USER_EMAIL";
const JIRA_TOKEN_VARIABLE: &str = "JIRA_API_TOKEN";
const FORGE_VARIABLE: &str = "FIDDLE_GITHUB_TOKEN";

const MODEL_KEY: &str = "sk-model-sentinel-production-route-must-never-be-printed-31d0";
const JIRA_USER: &str = "jira-user-production-route@example.com";
const JIRA_TOKEN: &str = "jira-token-sentinel-production-route-never-printed-6a1b";
const FORGE_TOKEN: &str = "ghp_forge_sentinel_production_route_never_printed_9e44";
const REMOTE_MARK: &str = "remote-mark-production-route-2f7a";
const CHECKOUT_MARK: &str = "checkout-mark-production-route-c812";
const SECRETS: [&str; 5] = [MODEL_KEY, JIRA_USER, JIRA_TOKEN, FORGE_TOKEN, REMOTE_MARK];

fn said(content: &str) -> Reply {
    let mut body = support::completion(json!({"role": "assistant", "content": content}), "stop");
    body["usage"] = json!({"prompt_tokens": 150, "completion_tokens": 20, "total_tokens": 170});
    accepted(body)
}

fn answering() -> Answering {
    choosing(vec![(REVIEW_NEEDLE, said("satisfied"))], said(BRIEF_TEXT))
}

fn input() -> String {
    briefed(JIRA_ISSUE_KEY)
}

fn briefed(issue: &str) -> String {
    json!({"issue": issue, "pull_request": PULL_REQUEST}).to_string()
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
}

struct World {
    dir: tempfile::TempDir,
    gateway: StubGateway,
    jira: StubJira,
    stub: PathBuf,
    state: PathBuf,
    config: PathBuf,
    clone: PathBuf,
}

impl World {
    fn new(factory: bool) -> World {
        World::with_calls(factory, 8)
    }

    fn with_calls(factory: bool, calls: u64) -> World {
        let dir = tempfile::tempdir().unwrap();
        let gateway = StubGateway::deciding(vec![answering(), answering()]);
        let jira = StubJira::holding_the_issue();
        let stub = dir.path().join("gh-stub");
        std::fs::create_dir_all(stub.join("config")).unwrap();
        std::fs::create_dir_all(stub.join("script")).unwrap();
        std::fs::create_dir_all(stub.join("issue-comments")).unwrap();
        std::fs::write(
            stub.join("issue-comments").join("page-1.json"),
            json!([{
                "id": 4401,
                "body": PR_COMMENT,
                "created_at": "2026-10-27T00:00:00Z",
                "updated_at": "2026-10-27T00:00:00Z",
                "user": {"id": 505_401, "login": "a-person", "type": "User"},
            }])
            .to_string(),
        )
        .unwrap();
        let state = dir.path().join("stub-state");
        std::fs::create_dir_all(state.join("work")).unwrap();
        std::fs::create_dir_all(state.join("changes")).unwrap();
        std::fs::write(
            state.join("work").join(format!("{WORK_ID}.json")),
            format!("{{\"id\":\"{WORK_ID}\",\"status\":\"open\"}}"),
        )
        .unwrap();
        let world = World {
            config: dir.path().join("fiddle.toml"),
            clone: dir.path().join(CHECKOUT_MARK),
            dir,
            gateway,
            jira,
            stub,
            state: state.clone(),
        };
        git(
            world.dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&world.remote())],
        );
        let base = world.commit_rule();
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
        let document = world.document(&state, factory.then_some(base.as_str()), calls);
        std::fs::write(&world.config, document).unwrap();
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
        std::fs::write(&check, "grep -q '\"text\"' output.json\n").unwrap();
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

    fn document(&self, state: &Path, base: Option<&str>, calls: u64) -> String {
        let mut document = format!(
            "[project]\nname = \"icecube\"\n\n[stub]\nroot = {state}\n\n[report]\ndir = {report}\n\n\
             [agent]\nmodel = \"{MODEL}\"\nbase_url = \"{gateway}\"\n\
             api_key = {{ env = \"{MODEL_VARIABLE}\" }}\n\n\
             [jira]\nsite = \"https://icecube.atlassian.net\"\nproject = \"IDENT\"\n\
             user = {{ env = \"{JIRA_USER_VARIABLE}\" }}\ntoken = {{ env = \"{JIRA_TOKEN_VARIABLE}\" }}\n\
             base_url = \"{jira}\"\n\n\
             [github]\nrepo = \"{REPOSITORY}\"\nbase = \"main\"\n\
             token = {{ env = \"{FORGE_VARIABLE}\" }}\n\
             cli = {{ program = {gh}, args = [\"--stub-dir\", {stub}] }}\n\
             config_dir = {config_dir}\ntimeout = \"120s\"\n",
            state = toml_string(state),
            report = toml_string(&self.dir.path().join("reports")),
            gateway = self.gateway.base_url(),
            jira = self.jira.base_url(),
            gh = toml_string(gh_stub_binary()),
            stub = toml_string(&self.stub),
            config_dir = toml_string(&self.stub.join("config")),
        );
        if let Some(base) = base {
            document.push_str(&format!(
                "\n[factory]\nmode = \"observed\"\nrecord_prefix = \"{RECORD_PREFIX}\"\nlease = \"5m\"\n\
                 isolation_profile = \"trusted-host\"\nagent_profile = \"current\"\n\n\
                 [factory.budget]\nmax_calls = {calls}\nmax_processed_tokens = 1000000\n\
                 deadline = \"2h\"\nverification_calls = 1\nverification_tokens = 10000\n\n\
                 [factory.provider]\nprotocol = \"chat-completions\"\nreports_usage = true\n\
                 caps_output = true\n\n\
                 [factory.resources]\nmodel_requests = 3\ncommands = 2\nprovider_requests = 3\n\n\
                 [factory.context]\nmax_prompt_tokens = 32000\nmax_result_bytes = 16384\n\
                 max_repeated_queries = 3\n\n\
                 [factory.record]\nrepository = {clone}\nremote = {remote:?}\n\n\
                 [factory.acceptance]\nbase = \"{base}\"\n",
                clone = toml_string(&self.clone),
                remote = self.remote().display().to_string(),
            ));
        }
        document
    }

    fn launch(&self, args: &[&str]) -> Launched {
        self.launch_as(fiddle_binary(), args, &[])
    }

    fn launch_as(&self, binary: &Path, args: &[&str], unset: &[&str]) -> Launched {
        let mut command = std::process::Command::new(binary);
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(support::TRANSCRIPT_SWITCH);
        command
            .args(args)
            .args(["--config", self.config.to_str().unwrap()]);
        for (variable, value) in [
            (MODEL_VARIABLE, MODEL_KEY),
            (JIRA_USER_VARIABLE, JIRA_USER),
            (JIRA_TOKEN_VARIABLE, JIRA_TOKEN),
            (FORGE_VARIABLE, FORGE_TOKEN),
        ] {
            if !unset.contains(&variable) {
                command.env(variable, value);
            }
        }
        let out = command.output().unwrap();
        Launched {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn observed(&self, command: &str, capability: &str) -> Launched {
        self.observed_with(command, capability, &input())
    }

    fn observed_with(&self, command: &str, capability: &str, input: &str) -> Launched {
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

    fn without_tracker(&self) {
        let text = std::fs::read_to_string(&self.config).unwrap();
        let start = text.find("[jira]").unwrap();
        let end = text.find("[github]").unwrap();
        std::fs::write(&self.config, format!("{}{}", &text[..start], &text[end..])).unwrap();
    }

    fn unbuildable_forge(&self) {
        let blocker = self.dir.path().join("blocker");
        std::fs::write(&blocker, "a file where the gh config directory must go").unwrap();
        let text = std::fs::read_to_string(&self.config).unwrap();
        let held = format!("config_dir = {}", toml_string(&self.stub.join("config")));
        assert!(
            text.contains(&held),
            "the document names the gh config directory"
        );
        let blocked = format!("config_dir = {}", toml_string(&blocker.join("config")));
        std::fs::write(&self.config, text.replace(&held, &blocked)).unwrap();
    }

    fn stored_objects(&self) -> String {
        let out = std::process::Command::new("git")
            .args(["cat-file", "--batch-all-objects", "--batch"])
            .current_dir(self.remote())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn forge_requests(&self) -> Vec<Value> {
        support::walkdir_files(self.stub.join("requests"))
            .iter()
            .filter_map(|file| std::fs::read_to_string(file).ok())
            .filter_map(|text| serde_json::from_str(&text).ok())
            .collect()
    }

    fn requests(&self) -> usize {
        self.gateway.served() + self.jira.served() + self.forge_requests().len()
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

    fn checkout_refs(&self) -> String {
        said_by_git(
            &self.clone,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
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

fn printed(launched: &[&Launched]) -> bool {
    launched.iter().any(|launched| {
        SECRETS
            .iter()
            .any(|secret| launched.stdout.contains(secret) || launched.stderr.contains(secret))
    })
}

fn exercise(input: Value) -> Value {
    let cases: Vec<&str> = input["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut measured = serde_json::Map::new();
    let mut launched: Vec<Launched> = Vec::new();

    if cases.contains(&"inspect") || cases.contains(&"linked") {
        let world = World::new(true);
        let inspected = world.observed("inspect", CAPABILITY);
        let inspect_payload = inspected.payload();
        let inspect_reads_only = inspected.code == Some(0)
            && inspect_payload["schema"] == json!("fiddle.inspect.v1")
            && inspect_payload["capability"]["id"] == json!(CAPABILITY)
            && world.requests() == 0
            && world.record_refs().is_empty();
        measured.insert("inspect_reads_only".to_string(), json!(inspect_reads_only));
        measured.insert(
            "inspect".to_string(),
            json!({"exit": inspected.code, "stderr": inspected.stderr}),
        );

        let ran = world.observed("run", CAPABILITY);
        let payload = ran.payload();
        let refs = world.record_refs();
        let linked_runs = ran.code == Some(0)
            && payload["schema"] == json!("fiddle.run.v1")
            && payload["capability"] == json!(CAPABILITY)
            && payload["outcome"] == json!("retained")
            && payload["evaluation"].is_object()
            && payload["outputs"]
                .as_array()
                .is_some_and(|outputs| outputs.len() == 1)
            && refs.len() == 1
            && payload["record"]["ref"] == json!(refs[0]);
        measured.insert(
            "linked_runs_through_fiddle".to_string(),
            json!(linked_runs && inspect_reads_only),
        );
        let objects = world.stored_objects();
        measured.insert(
            "record_objects_hold_no_secret".to_string(),
            json!(
                !refs.is_empty()
                    && objects.contains(BRIEF_TEXT)
                    && !SECRETS.iter().any(|secret| objects.contains(secret))
            ),
        );
        measured.insert(
            "run".to_string(),
            json!({"exit": ran.code, "stderr": ran.stderr, "payload": payload, "refs": refs}),
        );

        let bearer = format!("authorization: bearer {MODEL_KEY}");
        let heads = world.gateway.request_heads();
        let bodies = world.gateway.request_bodies();
        let model_reached = heads.len() == 2
            && heads.iter().all(|head| {
                head.to_ascii_lowercase()
                    .contains(&bearer.to_ascii_lowercase())
            })
            && bodies.iter().all(|body| {
                serde_json::from_str::<Value>(body).is_ok_and(|sent| sent["model"] == json!(MODEL))
            })
            && bodies.iter().any(|body| body.contains(PR_COMMENT))
            && bodies.iter().any(|body| body.contains(REVIEW_NEEDLE));
        measured.insert(
            "model_requests_reach_configured_gateway".to_string(),
            json!(model_reached),
        );
        measured.insert(
            "model".to_string(),
            json!({"served": world.gateway.served(), "bodies": bodies}),
        );

        let issue_read = format!("GET /rest/api/3/issue/{JIRA_ISSUE_KEY}");
        let basic = format!(
            "Basic {}",
            base64(format!("{JIRA_USER}:{JIRA_TOKEN}").as_bytes())
        );
        let jira_lines = world.jira.request_lines();
        let tracker_used = !jira_lines.is_empty()
            && jira_lines.iter().all(|line| line.starts_with(&issue_read))
            && world.jira.the_only_authorization() == basic;
        let forge = world.forge_requests();
        let comments = format!("/repos/{REPOSITORY}/issues/{PULL_REQUEST}/comments");
        let forge_token = format!("GH_TOKEN={FORGE_TOKEN}");
        let forge_used = !forge.is_empty()
            && forge.iter().all(|request| {
                let argv = request["argv"].to_string();
                let env: Vec<&str> = request["env"]
                    .as_array()
                    .map(|env| env.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                argv.contains(&comments) && env.contains(&forge_token.as_str())
            });
        measured.insert(
            "tracker_and_forge_calls_use_configured_clients".to_string(),
            json!(tracker_used && forge_used),
        );
        measured.insert(
            "clients".to_string(),
            json!({"jira": jira_lines, "forge": forge.iter().map(|r| r["argv"].clone()).collect::<Vec<_>>()}),
        );
        launched.push(inspected);
        launched.push(ran);
    }

    if cases.contains(&"unlinked") {
        let world = World::new(true);
        let before = world.checkout_refs();
        let refused = world.observed("run", UNLINKED);
        let refused_early = refused.code == Some(2)
            && refused.stderr.contains("fiddle::factory::dispatch")
            && refused
                .stderr
                .contains(&format!("no linked capability is named `{UNLINKED}`"))
            && world.requests() == 0
            && world.record_refs().is_empty()
            && world.checkout_refs() == before;
        measured.insert(
            "unlinked_refused_before_any_request".to_string(),
            json!(refused_early),
        );
        measured.insert(
            "unlinked".to_string(),
            json!({"exit": refused.code, "stderr": refused.stderr, "requests": world.requests()}),
        );
        launched.push(refused);
    }

    if cases.contains(&"no-factory") {
        let world = World::new(false);
        let inspected = world.launch(&["inspect", REFERENCE, "--json"]);
        let ran = world.launch(&["run", REFERENCE, "--capability", CAPABILITY, "--json"]);
        let raised = world.launch(&[
            "budget",
            "raise",
            REFERENCE,
            "--capability",
            CAPABILITY,
            "--operator",
            "ops-on-call",
            "--reason",
            "no factory table",
            "--max-calls",
            "2",
        ]);
        let legacy = inspected.code == Some(0)
            && inspected.payload()["schema"] == json!("fiddle.inspect.v0")
            && ran.code == Some(2)
            && ran
                .stderr
                .contains(&format!("unknown capability `{CAPABILITY}`"))
            && !ran.stderr.contains("fiddle::factory")
            && raised.code == Some(2)
            && raised.stderr.contains("fiddle::factory::budget_unserved")
            && raised.stderr.contains("has no [factory] table")
            && world.requests() == 0
            && world.record_refs().is_empty();
        measured.insert(
            "legacy_route_unchanged_without_factory".to_string(),
            json!(legacy),
        );
        measured.insert(
            "legacy".to_string(),
            json!({"inspect": inspected.code, "inspect_stderr": inspected.stderr, "run": ran.code, "run_stderr": ran.stderr}),
        );
        measured.insert(
            "legacy_budget".to_string(),
            json!({"exit": raised.code, "stderr": raised.stderr}),
        );
        launched.push(inspected);
        launched.push(ran);
        launched.push(raised);
    }

    measured.insert(
        "secrets_printed".to_string(),
        json!(printed(&launched.iter().collect::<Vec<_>>())),
    );
    Value::Object(measured)
}

#[test]
fn run_linked_observed_capabilities_from_fiddle_with_deployment_clients() {
    let measured = exercise(json!({"cases":["linked","unlinked","no-factory","inspect"]}));
    assert_eq!(
        measured["linked_runs_through_fiddle"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["model_requests_reach_configured_gateway"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["tracker_and_forge_calls_use_configured_clients"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["unlinked_refused_before_any_request"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["legacy_route_unchanged_without_factory"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["secrets_printed"], json!(false), "{measured:#}");
    assert_eq!(
        measured["record_objects_hold_no_secret"],
        json!(true),
        "{measured:#}"
    );
}

fn rerun_footprint(first: &Launched, second: &Launched, recorded: bool, changed: bool) -> Value {
    json!({
        "first": first.code,
        "second": second.code,
        "recorded": recorded,
        "rerun_changed_anything": changed,
    })
}

fn record_work(world: &World) -> Value {
    world
        .record_refs()
        .iter()
        .map(|reference| {
            let record: Value = serde_json::from_str(&said_by_git(
                &world.remote(),
                &["show", &format!("{reference}:record.json")],
            ))
            .unwrap_or(Value::Null);
            json!({
                "outputs": record["outputs"],
                "claims": record["claims"],
                "generations": record["generations"],
            })
        })
        .collect()
}

#[test]
fn the_brief_does_the_mark_job_record_once_and_a_rerun_changes_nothing() {
    let legacy = World::new(false);
    let marker = legacy.state.join("changes").join(format!("{WORK_ID}.json"));
    let marked = legacy.launch(&["run", REFERENCE, "--capability", "stub_mark", "--json"]);
    let held = std::fs::read(&marker).ok();
    let remarked = legacy.launch(&["run", REFERENCE, "--capability", "stub_mark", "--json"]);
    let legacy_footprint = rerun_footprint(
        &marked,
        &remarked,
        held.is_some(),
        std::fs::read(&marker).ok() != held,
    );

    let observed = World::new(true);
    let briefed = observed.observed("run", CAPABILITY);
    let work = record_work(&observed);
    let served = observed.requests();
    let rebriefed = observed.observed("run", CAPABILITY);
    let observed_footprint = rerun_footprint(
        &briefed,
        &rebriefed,
        !observed.record_refs().is_empty(),
        record_work(&observed) != work || observed.requests() != served,
    );
    assert_eq!(
        rebriefed.payload()["budget"]["actual"]["calls"],
        briefed.payload()["budget"]["actual"]["calls"],
        "the rerun charged no call: {}",
        rebriefed.stdout
    );

    assert_eq!(
        observed_footprint,
        legacy_footprint,
        "fiddle.brief does stub_mark's job: {}",
        json!({"legacy": [marked.stderr, remarked.stderr], "observed": [briefed.stderr, rebriefed.stderr]})
    );
    assert_eq!(
        legacy_footprint,
        json!({"first": 0, "second": 0, "recorded": true, "rerun_changed_anything": false}),
        "the legacy job itself is as stub.rs states it"
    );
    assert!(!printed(&[&marked, &remarked, &briefed, &rebriefed]));
}

fn refusals() -> Value {
    let mut measured = serde_json::Map::new();
    let mut launched: Vec<Launched> = Vec::new();
    let quiet = |world: &World| world.requests() == 0 && world.record_refs().is_empty();
    let input = input();
    let brief_run = [
        "run",
        REFERENCE,
        "--capability",
        CAPABILITY,
        "--input",
        input.as_str(),
        "--json",
    ];

    let world = World::new(true);
    let unset = world.launch_as(fiddle_binary(), &brief_run, &[FORGE_VARIABLE]);
    measured.insert(
        "unset_forge_token_refused".to_string(),
        json!(
            unset.code == Some(2)
                && unset.stderr.contains("fiddle::factory::dispatch")
                && unset.stderr.contains(FORGE_VARIABLE)
                && quiet(&world)
        ),
    );
    measured.insert(
        "unset".to_string(),
        json!({"exit": unset.code, "stderr": unset.stderr, "requests": world.requests()}),
    );
    launched.push(unset);

    let world = World::new(true);
    world.without_tracker();
    let absent = world.launch(&brief_run);
    measured.insert(
        "absent_tracker_table_refused".to_string(),
        json!(
            absent.code == Some(2)
                && absent.stderr.contains("fiddle::factory::dispatch")
                && absent.stderr.contains("the document names no [jira] table")
                && quiet(&world)
        ),
    );
    measured.insert(
        "absent".to_string(),
        json!({"exit": absent.code, "stderr": absent.stderr, "requests": world.requests()}),
    );
    launched.push(absent);

    let world = World::new(true);
    let echo = json!({"text": "hello", "times": 2}).to_string();
    let extension = world.launch_as(
        capability_extension_binary(),
        &[
            "run",
            REFERENCE,
            "--capability",
            "fixture.echo",
            "--input",
            &echo,
            "--json",
        ],
        &[JIRA_TOKEN_VARIABLE],
    );
    measured.insert(
        "unresolved_table_refused_for_any_capability".to_string(),
        json!(
            extension.code == Some(2)
                && extension
                    .stderr
                    .contains("fiddle::factory::client_unresolved")
                && extension.stderr.contains(JIRA_TOKEN_VARIABLE)
                && quiet(&world)
        ),
    );
    measured.insert(
        "extension".to_string(),
        json!({"exit": extension.code, "stderr": extension.stderr, "requests": world.requests()}),
    );
    launched.push(extension);

    let world = World::new(true);
    world.unbuildable_forge();
    let unbuilt = world.launch(&brief_run);
    measured.insert(
        "unbuildable_tail_client_refused".to_string(),
        json!(
            unbuilt.code == Some(2)
                && unbuilt
                    .stderr
                    .contains("fiddle::factory::client_unresolved")
                && unbuilt
                    .stderr
                    .contains("the [github] client could not be built from the document")
                && quiet(&world)
        ),
    );
    measured.insert(
        "unbuilt".to_string(),
        json!({"exit": unbuilt.code, "stderr": unbuilt.stderr, "requests": world.requests()}),
    );
    launched.push(unbuilt);

    let world = World::new(true);
    let traversal = briefed("IDENT-1/../../../myself");
    let malformed = world.observed_with("run", CAPABILITY, &traversal);
    measured.insert(
        "malformed_issue_key_sends_no_request".to_string(),
        json!(
            malformed.code == Some(2)
                && malformed.stderr.contains("fiddle::factory::dispatch")
                && malformed.stderr.contains("names no Jira issue key")
                && quiet(&world)
        ),
    );
    measured.insert(
        "malformed".to_string(),
        json!({"exit": malformed.code, "stderr": malformed.stderr, "requests": world.requests()}),
    );
    launched.push(malformed);

    let world = World::new(true);
    let unread = world.observed_with("run", CAPABILITY, &briefed("IDENT-2"));
    measured.insert(
        "unread_issue_sends_no_model_request".to_string(),
        json!(
            unread.code.is_some_and(|code| code != 0)
                && unread.stderr.contains("HTTP 404")
                && world.jira.served() == 1
                && world.gateway.served() == 0
                && world.forge_requests().is_empty()
        ),
    );
    measured.insert(
        "unread".to_string(),
        json!({"exit": unread.code, "stderr": unread.stderr, "jira": world.jira.served()}),
    );
    launched.push(unread);

    measured.insert(
        "secrets_printed".to_string(),
        json!(printed(&launched.iter().collect::<Vec<_>>())),
    );
    Value::Object(measured)
}

#[test]
fn a_linked_capability_is_refused_before_any_request_when_its_clients_or_input_do_not_resolve() {
    let measured = refusals();
    for refusal in [
        "unset_forge_token_refused",
        "absent_tracker_table_refused",
        "unresolved_table_refused_for_any_capability",
        "unbuildable_tail_client_refused",
        "malformed_issue_key_sends_no_request",
        "unread_issue_sends_no_model_request",
    ] {
        assert_eq!(measured[refusal], json!(true), "{refusal}: {measured:#}");
    }
    assert_eq!(measured["secrets_printed"], json!(false), "{measured:#}");
}

const OPERATOR: &str = "ops-on-call";

const RAISE_REASON: &str = "one brief needs a call for the step and one for the review";

fn raised_budget() -> Value {
    let world = World::with_calls(true, 1);
    let input = input();
    let first = world.observed("run", CAPABILITY);
    let paid_first = world.gateway.served();
    let refs_first = world.record_refs();
    let raised = world.launch(&[
        "budget",
        "raise",
        REFERENCE,
        "--capability",
        CAPABILITY,
        "--input",
        &input,
        "--operator",
        OPERATOR,
        "--reason",
        RAISE_REASON,
        "--max-calls",
        "2",
        "--json",
    ]);
    let paid_raise = world.gateway.served();
    let rerun = world.observed("run", CAPABILITY);
    let raise_payload = raised.payload();
    let amendment = &raise_payload["budget"]["amendments"][0];
    let suspended = first.code == Some(10)
        && first.payload()["outcome"] == json!("suspended")
        && first.payload()["suspension"]["reason"] == json!("budget_exhausted")
        && paid_first == 0
        && refs_first.len() == 1;
    let amended = raised.code == Some(0)
        && raise_payload["schema"] == json!("fiddle.budget.v1")
        && amendment["operator"] == json!(OPERATOR)
        && amendment["reason"] == json!(RAISE_REASON)
        && amendment["limits"]["max_calls"] == json!(2)
        && paid_raise == 0;
    let retained = rerun.code == Some(0)
        && rerun.payload()["outcome"] == json!("retained")
        && world.gateway.served() == 2
        && world.record_refs() == refs_first;
    let launched = [&first, &raised, &rerun];
    json!({
        "suspended_on_budget": suspended,
        "raised_through_fiddle": amended,
        "rerun_retained": retained,
        "secrets_printed": printed(&launched),
        "first": {"exit": first.code, "stderr": first.stderr, "payload": first.payload()},
        "raise": {"exit": raised.code, "stderr": raised.stderr, "payload": raise_payload},
        "rerun": {"exit": rerun.code, "stderr": rerun.stderr, "outcome": rerun.payload()["outcome"]},
        "paid": world.gateway.served(),
    })
}

#[test]
fn a_brief_suspended_on_budget_is_raised_through_fiddle_and_reruns_to_retained() {
    let measured = raised_budget();
    for held in [
        "suspended_on_budget",
        "raised_through_fiddle",
        "rerun_retained",
    ] {
        assert_eq!(measured[held], json!(true), "{held}: {measured:#}");
    }
    assert_eq!(measured["secrets_printed"], json!(false), "{measured:#}");
}

const STUB_FACT_FILE: &str = "facts/fixture.text";

const RECITE: &str = "fixture.recite";

fn recited() -> Value {
    let world = World::new(true);
    let at = world.state.join(STUB_FACT_FILE);
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    std::fs::write(&at, "the text the node requires\n").unwrap();
    let input = json!({"text": "recited"}).to_string();
    let ran = world.launch_as(
        capability_extension_binary(),
        &[
            "run",
            REFERENCE,
            "--capability",
            RECITE,
            "--input",
            &input,
            "--json",
        ],
        &[],
    );
    let payload = ran.payload();
    json!({
        "node_with_stub_fact_runs": ran.code == Some(0)
            && payload["outcome"] == json!("retained")
            && payload["executed"] == json!(["read"])
            && payload["outputs"].as_array().is_some_and(|outputs| outputs.len() == 1)
            && world.record_refs().len() == 1,
        "exit": ran.code,
        "stderr": ran.stderr,
        "payload": payload,
    })
}

#[test]
fn a_node_that_requires_a_stub_fact_runs_from_the_cli() {
    let measured = recited();
    assert_eq!(
        measured["node_with_stub_fact_runs"],
        json!(true),
        "{measured:#}"
    );
}

const ECHO: &str = "fixture.echo";

#[test]
fn a_run_whose_stub_fact_is_absent_waits_for_it_before_any_request_or_record() {
    let world = World::new(true);
    let input = json!({"text": "echoed", "times": 2}).to_string();
    let ran = world.launch_as(
        capability_extension_binary(),
        &[
            "run",
            REFERENCE,
            "--capability",
            ECHO,
            "--input",
            &input,
            "--json",
        ],
        &[],
    );
    assert_eq!(
        json!({
            "exit": ran.code,
            "facts_unavailable": ran.stderr.contains("fiddle::factory::facts_unavailable"),
            "names_the_fact": ran.stderr.contains("fixture.text"),
            "paid": world.gateway.served(),
            "records": world.record_refs().len(),
        }),
        json!({
            "exit": 11,
            "facts_unavailable": true,
            "names_the_fact": true,
            "paid": 0,
            "records": 0,
        }),
        "stderr = {}",
        ran.stderr
    );
}

#[test]
fn budget_raise_over_a_missing_document_reports_the_read_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent").join("fiddle.toml");
    let mut command = std::process::Command::new(fiddle_binary());
    for name in CREDENTIAL_VARS {
        command.env_remove(name);
    }
    command.env_remove(support::TRANSCRIPT_SWITCH);
    let out = command
        .args([
            "budget",
            "raise",
            REFERENCE,
            "--capability",
            CAPABILITY,
            "--operator",
            "ops-on-call",
            "--reason",
            "a missing document",
            "--max-calls",
            "2",
            "--config",
            missing.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let measured = json!({
        "exit": out.status.code(),
        "stderr": stderr,
        "read_error_reported": out.status.code() == Some(2)
            && stderr.contains("fiddle::config::not_found")
            && !stderr.contains("budget_unserved"),
    });
    assert_eq!(measured["read_error_reported"], json!(true), "{measured:#}");
}
