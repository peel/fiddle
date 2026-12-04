mod support;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use support::{accepted, capability_extension_binary, git, toml_string, Reply, StubGateway};

const CAPABILITY: &str = "fixture.metered";
const RECORD_PREFIX: &str = "fiddle/meta";
const ORACLE_CHECK: &str = "tests/acceptance/check.sh";
const TRACKER: &str = "tracker";
const TRACKER_LINKS: &str = "links";

const MODEL_URL: &str = "CAPABILITY_EXTENSION_MODEL";
const REVIEWER_URL: &str = "CAPABILITY_EXTENSION_REVIEWER";
const TOKEN: &str = "CAPABILITY_EXTENSION_TOKEN";

const EXHAUSTED_REF: &str = "beans:metered-exhausted";
const TERMINAL_REFS: [(&str, &str); 4] = [
    ("finished", "beans:metered-finished"),
    ("no_change", "beans:metered-no-change"),
    ("needs_input", "beans:metered-needs-input"),
    ("rejected", "beans:metered-rejected"),
];
const UNAVAILABLE_REF: &str = "beans:metered-unavailable";
const DENIED_REF: &str = "beans:metered-denied";
const MISMATCHED_REF: &str = "beans:metered-mismatched";

const BRIEF: &str = "answer the brief";
const SENSORS: [&str; 2] = ["draft-check", "style-check"];
const DEVELOP_ACCEPTANCE: &str = "develop/acceptance";
const OPERATOR: &str = "ops-on-call";
const RAISE_REASON: &str = "approved one more call for the brief";
const RAISED_CALLS: u64 = 3;

const SENTINEL: &str = "sk-sentinel-budget-profiles-must-never-be-printed-5b2e";
const REMOTE_MARK: &str = "remote-mark-budget-profiles-0c41";
const CHECKOUT_MARK: &str = "checkout-mark-budget-profiles-77ad";
const REPORT_MARK: &str = "report-mark-budget-profiles-e310";
const STUB_MARK: &str = "stub-mark-budget-profiles-9f26";
const BODY_MARK: &str = "model-body-mark-budget-profiles-4c8d";
const MARKS: [&str; 6] = [
    SENTINEL,
    REMOTE_MARK,
    CHECKOUT_MARK,
    REPORT_MARK,
    STUB_MARK,
    BODY_MARK,
];

fn said(content: &str) -> Reply {
    let mut body = support::completion(json!({"role": "assistant", "content": content}), "stop");
    body["usage"] = json!({"prompt_tokens": 150, "completion_tokens": 20, "total_tokens": 170});
    accepted(body)
}

fn terminal(kind: &str) -> Reply {
    let payload = match kind {
        "finished" => json!({"answer": "42"}),
        _ => json!({"reason": BODY_MARK}),
    };
    said(&json!({"terminal": kind, "payload": payload}).to_string())
}

fn brief() -> String {
    json!({ "text": BRIEF }).to_string()
}

struct World {
    dir: tempfile::TempDir,
    stub: PathBuf,
    checks: PathBuf,
    sensed: PathBuf,
    base: String,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join(STUB_MARK);
        std::fs::create_dir_all(stub.join(TRACKER)).unwrap();
        let checks = dir.path().join("logs").join("checks.log");
        let sensed = dir.path().join("logs").join("sensed.log");
        std::fs::create_dir_all(checks.parent().unwrap()).unwrap();
        let mut world = World {
            dir,
            stub,
            checks,
            sensed,
            base: String::new(),
        };
        let remote = world.remote();
        git(
            world.dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&remote)],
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
                "echo checked >> '{}'\ngrep -q '\"answer\":\"42\"' output.json\n{extra}",
                self.checks.display()
            ),
        )
        .unwrap();
        for sensor in SENSORS {
            std::fs::write(
                check.with_file_name(format!("sense-{sensor}.sh")),
                format!(
                    "echo {sensor} >> '{}'\ngrep -q '\"answer\"' output.json\n",
                    self.sensed.display()
                ),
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

    fn links(&self) -> usize {
        std::fs::read_to_string(self.stub.join(TRACKER).join(TRACKER_LINKS))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn sensed(&self) -> Vec<String> {
        std::fs::read_to_string(&self.sensed)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn history(&self, record_ref: &str) -> Vec<Value> {
        let listed = std::process::Command::new("git")
            .args(["rev-list", "--first-parent", record_ref, "--"])
            .current_dir(self.remote())
            .output()
            .unwrap();
        String::from_utf8_lossy(&listed.stdout)
            .lines()
            .map(|revision| self.record(revision))
            .collect()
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

    fn checks(&self) -> usize {
        std::fs::read_to_string(&self.checks)
            .unwrap_or_default()
            .lines()
            .count()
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
    calls: u64,
    protocol: &'a str,
    remote: Option<PathBuf>,
    policy: &'a str,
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
        let remote = settings.remote.clone().unwrap_or_else(|| world.remote());
        let config = dir.path().join("fiddle.toml");
        let document = format!(
            "[project]\nname = \"icecube\"\n\n[stub]\nroot = {stub}\n\n[report]\ndir = {report}\n\n\
             [factory]\nmode = \"observed\"\nrecord_prefix = \"{RECORD_PREFIX}\"\nlease = \"5m\"\n\
             isolation_profile = \"trusted-host\"\nagent_profile = \"{profile}\"\n\n\
             [factory.budget]\nmax_calls = {calls}\nmax_processed_tokens = 1000000\n\
             deadline = \"2h\"\nverification_calls = 1\nverification_tokens = 10000\n\n\
             [factory.provider]\nprotocol = \"{protocol}\"\nreports_usage = true\ncaps_output = true\n\n\
             [factory.resources]\nmodel_requests = 3\ncommands = 2\nprovider_requests = 3\n\n\
             [factory.context]\nmax_prompt_tokens = 32000\nmax_result_bytes = 16384\n\
             max_repeated_queries = 3\n\n\
             [factory.record]\nrepository = {clone}\nremote = {remote:?}\npolicy = \"{policy}\"\n\n\
             [factory.acceptance]\nbase = \"{base}\"\n",
            stub = toml_string(&world.stub),
            report = toml_string(&dir.path().join(REPORT_MARK)),
            calls = settings.calls,
            profile = settings.profile,
            protocol = settings.protocol,
            clone = toml_string(&clone),
            remote = remote.display().to_string(),
            policy = settings.policy,
            base = settings.base,
        );
        std::fs::write(&config, document).unwrap();
        Checkout { _dir: dir, config }
    }

    fn launch(&self, args: &[&str], model: &StubGateway, reviewer: &StubGateway) -> Launched {
        let mut command = std::process::Command::new(capability_extension_binary());
        for name in support::CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(support::TRANSCRIPT_SWITCH);
        command
            .args(args)
            .args(["--json", "--config", self.config.to_str().unwrap()])
            .env(TOKEN, SENTINEL)
            .env(MODEL_URL, model.base_url())
            .env(REVIEWER_URL, reviewer.base_url());
        Launched::from(command.output().unwrap())
    }

    fn run(&self, reference: &str, gateways: &Gateways) -> Launched {
        let input = brief();
        self.launch(
            &[
                "run",
                reference,
                "--capability",
                CAPABILITY,
                "--input",
                &input,
            ],
            &gateways.model,
            &gateways.reviewer,
        )
    }

    fn inspect(&self, reference: &str, gateways: &Gateways) -> Launched {
        let input = brief();
        self.launch(
            &[
                "inspect",
                reference,
                "--capability",
                CAPABILITY,
                "--input",
                &input,
            ],
            &gateways.model,
            &gateways.reviewer,
        )
    }

    fn raise(&self, reference: &str, calls: u64, gateways: &Gateways) -> Launched {
        let input = brief();
        let calls = calls.to_string();
        self.launch(
            &[
                "budget",
                "raise",
                reference,
                "--capability",
                CAPABILITY,
                "--input",
                &input,
                "--operator",
                OPERATOR,
                "--reason",
                RAISE_REASON,
                "--max-calls",
                &calls,
            ],
            &gateways.model,
            &gateways.reviewer,
        )
    }
}

struct Gateways {
    model: StubGateway,
    reviewer: StubGateway,
}

impl Gateways {
    fn serving(model: Vec<Reply>, reviewer: Vec<Reply>) -> Gateways {
        Gateways {
            model: StubGateway::serving(model),
            reviewer: StubGateway::serving(reviewer),
        }
    }

    fn paid(&self) -> usize {
        self.model.served() + self.reviewer.served()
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
        self.leaked_beside(None)
    }

    fn leaked_beside(&self, known: Option<&str>) -> bool {
        MARKS
            .iter()
            .filter(|mark| Some(**mark) != known)
            .any(|mark| self.stdout.contains(mark) || self.stderr.contains(mark))
    }

    fn summary(&self) -> Value {
        json!({"exit": self.code, "stdout": self.stdout, "stderr": self.stderr})
    }

    fn reason(&self) -> Value {
        self.payload()["suspension"]["reason"].clone()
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

fn settings<'a>(world: &'a World, calls: u64) -> Settings<'a> {
    Settings {
        base: &world.base,
        profile: "current",
        calls,
        protocol: "chat-completions",
        remote: None,
        policy: "allow",
    }
}

fn charged_calls(record: &Value, purpose: &str, basis: &str) -> Vec<u64> {
    record["reservations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["purpose"] == purpose && entry["settlement"]["basis"] == basis)
        .filter_map(|entry| entry["settlement"]["charged"]["calls"].as_u64())
        .collect()
}

fn exercise(input: Value) -> Value {
    assert_eq!(input["retry_same_request"], json!(true));
    assert_eq!(input["operator_increase_control"], json!(true));
    let budget_calls = input["budget_calls"].as_u64().unwrap();
    let world = World::new();
    let mut launched: Vec<Launched> = Vec::new();

    let gateways = Gateways::serving(
        vec![said("working"), terminal("finished")],
        vec![said("satisfied")],
    );
    let exhausting = Checkout::of(&world, &settings(&world, budget_calls));
    let first = exhausting.run(EXHAUSTED_REF, &gateways);
    let after_first = gateways.paid();
    drop(exhausting);

    let retrying = Checkout::of(&world, &settings(&world, budget_calls));
    let retried = retrying.run(EXHAUSTED_REF, &gateways);
    let after_retry = gateways.paid();
    drop(retrying);

    let record_ref = first.payload()["record"]["ref"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let before_raise = world.record(&record_ref);
    let operator = Checkout::of(&world, &settings(&world, budget_calls));
    let lowered = operator.raise(EXHAUSTED_REF, budget_calls - 1, &gateways);
    let after_lowered = world.record(&record_ref);
    let raised = operator.raise(EXHAUSTED_REF, RAISED_CALLS, &gateways);
    let after_raise_record = world.record(&record_ref);
    let after_raise = gateways.paid();
    drop(operator);

    let proceeding = Checkout::of(&world, &settings(&world, budget_calls));
    let proceeded = proceeding.run(EXHAUSTED_REF, &gateways);
    let after_increase = gateways.paid();
    let links_after_increase = world.links();
    drop(proceeding);

    let changed_base = world.commit_rule("test -s output.json\n");
    let republishing = Checkout::of(
        &world,
        &Settings {
            base: &changed_base,
            ..settings(&world, budget_calls)
        },
    );
    let republished = republishing.run(EXHAUSTED_REF, &gateways);
    let after_publication = gateways.paid();
    let links_after_publication = world.links();
    let inspected = republishing.inspect(EXHAUSTED_REF, &gateways);
    let after_inspect = gateways.paid();
    drop(republishing);
    let final_record = world.record(&record_ref);

    let amendments = &after_raise_record["accounts"][0]["amendments"];
    let increase_explicitly_recorded = lowered.code == Some(2)
        && after_lowered == before_raise
        && raised.code == Some(0)
        && amendments.as_array().map(Vec::len) == Some(1)
        && amendments[0]["operator"] == OPERATOR
        && amendments[0]["reason"] == RAISE_REASON
        && amendments[0]["limits"]["max_calls"] == RAISED_CALLS
        && after_raise_record["accounts"][0]["limits"]["max_calls"] == budget_calls
        && raised.payload()["budget"]["amendments"] == *amendments
        && proceeded.code == Some(0)
        && after_increase - after_raise == 2;

    let terminal_gateways = Gateways::serving(
        TERMINAL_REFS
            .iter()
            .map(|(kind, _)| terminal(kind))
            .collect(),
        vec![said("satisfied")],
    );
    let terminals: Vec<(String, Launched)> = TERMINAL_REFS
        .iter()
        .map(|(kind, reference)| {
            let checkout = Checkout::of(&world, &settings(&world, 4));
            (
                kind.to_string(),
                checkout.run(reference, &terminal_gateways),
            )
        })
        .collect();
    let terminal_view: Vec<Value> = terminals
        .iter()
        .map(|(kind, run)| {
            let payload = run.payload();
            json!({
                "kind": kind,
                "exit": run.code,
                "terminal": payload["terminal"],
                "outcome": payload["outcome"],
                "reason": payload["suspension"]["reason"],
                "evaluated": !payload["evaluation"].is_null(),
                "effects": payload["effects"].as_array().map(Vec::len),
            })
        })
        .collect();
    let terminal_results_visible = terminal_view
        == vec![
            json!({"kind": "finished", "exit": 0, "terminal": "finished", "outcome": "retained",
                   "reason": null, "evaluated": true, "effects": 1}),
            json!({"kind": "no_change", "exit": 0, "terminal": "no_change", "outcome": "retained",
                   "reason": null, "evaluated": false, "effects": 0}),
            json!({"kind": "needs_input", "exit": 10, "terminal": "needs_input",
                   "outcome": "suspended", "reason": "needs_input", "evaluated": false,
                   "effects": 0}),
            json!({"kind": "rejected", "exit": 12, "terminal": "rejected", "outcome": "rejected",
                   "reason": null, "evaluated": false, "effects": 0}),
        ];

    let producer = proceeded.payload()["profiles"]["producer"].clone();
    let isolation = proceeded.payload()["profiles"]["isolation"].clone();
    let inspected_profiles = inspected.payload()["profiles"].clone();
    let profile_and_isolation_separate = producer["id"] == "current"
        && producer["feedback"] == "final_gate"
        && producer["revision"]
            .as_str()
            .is_some_and(|revision| revision.len() == 64)
        && isolation == "trusted-host"
        && inspected_profiles["producer"] == producer
        && inspected_profiles["isolation"] == isolation;

    let unavailable_gateways = Gateways::serving(vec![terminal("finished")], vec![]);
    let unavailable = Checkout::of(
        &world,
        &Settings {
            remote: Some(world.dir.path().join(format!("{REMOTE_MARK}-gone.git"))),
            ..settings(&world, 4)
        },
    )
    .run(UNAVAILABLE_REF, &unavailable_gateways);
    let denied_gateways = Gateways::serving(vec![terminal("finished")], vec![]);
    let denied = Checkout::of(
        &world,
        &Settings {
            policy: "deny",
            ..settings(&world, 4)
        },
    )
    .run(DENIED_REF, &denied_gateways);
    let mismatched_gateways = Gateways::serving(vec![terminal("finished")], vec![]);
    let mismatched = Checkout::of(
        &world,
        &Settings {
            protocol: "messages",
            ..settings(&world, 4)
        },
    )
    .run(MISMATCHED_REF, &mismatched_gateways);

    let usage = |run: &Launched| {
        let budget = &run.payload()["budget"];
        json!({
            "actual": budget["actual"]["calls"],
            "reserved": budget["reserved"]["calls"],
            "unknown": budget["unknown"]["calls"],
            "max_calls": budget["limits"]["max_calls"],
        })
    };
    let measured = json!({
        "after_exhaustion_new_paid_calls": after_retry - after_first,
        "exhausted_exit": retried.code,
        "exhausted_reason": retried.reason(),
        "increase_explicitly_recorded": increase_explicitly_recorded,
        "terminal_results_visible": terminal_results_visible,
        "profile_and_isolation_separate": profile_and_isolation_separate,
        "first": {"exit": first.code, "reason": first.reason(), "paid": after_first},
        "after_publication": {
            "exit": republished.code,
            "reason": republished.reason(),
            "new_paid_calls": after_publication - after_increase,
            "links": [links_after_increase, links_after_publication],
        },
        "inspect_paid_calls": after_inspect - after_publication,
        "usage": {
            "first": usage(&first),
            "retried": usage(&retried),
            "proceeded": usage(&proceeded),
            "republished": usage(&republished),
            "inspected": {
                "actual": inspected.payload()["record"]["budget"]["actual"]["calls"],
                "max_calls": inspected.payload()["record"]["budget"]["limits"]["max_calls"],
            },
        },
        "settled": {
            "implementation": charged_calls(&final_record, "implementation", "measured"),
            "verification": charged_calls(&final_record, "verification", "measured"),
            "unknown": charged_calls(&final_record, "implementation", "unknown"),
        },
        "checks": world.checks(),
        "store_failures": {
            "unavailable": [unavailable.code, unavailable_gateways.paid()],
            "denied": [denied.code, denied_gateways.paid()],
        },
        "mismatched": [
            mismatched.code,
            mismatched_gateways.paid(),
            mismatched.stderr.contains("fiddle::factory::metering_refused"),
        ],
        "terminals": terminal_view,
    });
    launched.extend([
        first,
        retried,
        lowered,
        raised,
        proceeded,
        republished,
        inspected,
        denied,
        mismatched,
    ]);
    launched.extend(terminals.into_iter().map(|(_, run)| run));
    let mut measured = measured;
    measured["unavailable_names_the_checkout"] = json!(unavailable.stderr.contains(CHECKOUT_MARK));
    measured["unavailable"] = unavailable.summary();
    measured["marks_printed"] = json!(
        launched.iter().any(Launched::leaked) || unavailable.leaked_beside(Some(CHECKOUT_MARK))
    );
    measured["launched"] = json!(launched.iter().map(Launched::summary).collect::<Vec<_>>());
    measured
}

#[test]
fn prove_budget_exhaustion_and_terminal_profiles_through_the_cli() {
    let measured = exercise(
        json!({"budget_calls":2,"retry_same_request":true,"operator_increase_control":true}),
    );
    assert_eq!(
        measured["after_exhaustion_new_paid_calls"],
        json!(0),
        "{measured:#}"
    );
    assert_eq!(measured["exhausted_exit"], json!(10), "{measured:#}");
    assert_eq!(
        measured["exhausted_reason"],
        json!("budget_exhausted"),
        "{measured:#}"
    );
    assert_eq!(
        measured["increase_explicitly_recorded"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["terminal_results_visible"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["profile_and_isolation_separate"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["first"],
        json!({"exit": 10, "reason": "budget_exhausted", "paid": 1}),
        "{measured:#}"
    );
    assert_eq!(
        measured["after_publication"],
        json!({"exit": 10, "reason": "budget_exhausted", "new_paid_calls": 0, "links": [1, 1]}),
        "{measured:#}"
    );
    assert_eq!(measured["inspect_paid_calls"], json!(0), "{measured:#}");
    assert_eq!(
        measured["usage"],
        json!({
            "first": {"actual": 1, "reserved": 0, "unknown": 0, "max_calls": 2},
            "retried": {"actual": 1, "reserved": 0, "unknown": 0, "max_calls": 2},
            "proceeded": {"actual": 3, "reserved": 0, "unknown": 0, "max_calls": 3},
            "republished": {"actual": 3, "reserved": 0, "unknown": 0, "max_calls": 3},
            "inspected": {"actual": 3, "max_calls": 3},
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["settled"],
        json!({"implementation": [1, 1], "verification": [1], "unknown": []}),
        "{measured:#}"
    );
    assert_eq!(
        measured["store_failures"],
        json!({"unavailable": [11, 0], "denied": [20, 0]}),
        "{measured:#}"
    );
    assert_eq!(measured["mismatched"], json!([2, 0, true]), "{measured:#}");
    assert_eq!(measured["marks_printed"], json!(false), "{measured:#}");
}

fn answer(number: &str) -> Reply {
    said(&json!({"terminal": "finished", "payload": {"answer": number}}).to_string())
}

fn evaluated_candidates(history: &[Value]) -> (Vec<String>, Vec<String>) {
    let mut candidates: Vec<String> = Vec::new();
    let mut gates: Vec<String> = Vec::new();
    for record in history.iter().rev() {
        for output in record["outputs"].as_array().into_iter().flatten() {
            if output["key"]["node"] != DEVELOP_ACCEPTANCE {
                continue;
            }
            let candidate = output["artifacts"][0]["object"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
            let gate = output["key"]["definition"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if !gates.contains(&gate) {
                gates.push(gate);
            }
        }
    }
    (candidates, gates)
}

fn exercise_feedback() -> Value {
    let world = World::new();
    let arms: [(&str, &str, Vec<Reply>); 4] = [
        ("current", "beans:feedback-current", vec![answer("42")]),
        ("guided", "beans:feedback-guided", vec![answer("42")]),
        ("on-demand", "beans:feedback-on-demand", vec![answer("42")]),
        (
            "on-failure",
            "beans:feedback-on-failure",
            vec![answer("41"), answer("42")],
        ),
    ];
    let mut measured = serde_json::Map::new();
    let mut launched = Vec::new();
    let mut revisions = Vec::new();
    for (profile, reference, model) in arms {
        let gateways = Gateways::serving(model, vec![said("satisfied")]);
        let checks = world.checks();
        let sensed = world.sensed().len();
        let checkout = Checkout::of(
            &world,
            &Settings {
                profile,
                ..settings(&world, 8)
            },
        );
        let run = checkout.run(reference, &gateways);
        let payload = run.payload();
        let history = world.history(payload["record"]["ref"].as_str().unwrap_or("absent"));
        let (candidates, gates) = evaluated_candidates(&history);
        revisions.push(payload["profiles"]["producer"]["revision"].clone());
        measured.insert(
            profile.to_string(),
            json!({
                "exit": run.code,
                "producer": {
                    "id": payload["profiles"]["producer"]["id"],
                    "feedback": payload["profiles"]["producer"]["feedback"],
                },
                "isolation": payload["profiles"]["isolation"],
                "developer_requests": gateways.model.served(),
                "reviews": gateways.reviewer.served(),
                "gate_runs": world.checks() - checks,
                "sensed": world.sensed()[sensed..].to_vec(),
                "evaluated_candidates": candidates.len(),
                "gates": gates.len(),
                "actual_calls": payload["budget"]["actual"]["calls"],
            }),
        );
        launched.push(run);
    }
    let mut stopped = Vec::new();
    for profile in ["on-demand", "on-failure"] {
        for kind in ["no_change", "needs_input", "rejected"] {
            let gateways = Gateways::serving(vec![terminal(kind)], vec![said("satisfied")]);
            let checks = world.checks();
            let run = Checkout::of(
                &world,
                &Settings {
                    profile,
                    ..settings(&world, 8)
                },
            )
            .run(&format!("beans:stopped-{profile}-{kind}"), &gateways);
            let payload = run.payload();
            stopped.push(json!({
                "profile": profile,
                "kind": kind,
                "exit": run.code,
                "outcome": payload["outcome"],
                "terminal": payload["terminal"],
                "reason": payload["suspension"]["reason"],
                "evaluated": !payload["evaluation"].is_null(),
                "effects": payload["effects"].as_array().map(Vec::len),
                "paid": gateways.paid(),
                "gate_runs": world.checks() - checks,
            }));
            launched.push(run);
        }
    }
    measured.insert("stopped".to_string(), json!(stopped));

    let refs_before = world.record_refs();
    let abandoning = Gateways::serving(
        vec![
            answer("41"),
            said("not a terminal value"),
            answer("42"),
            answer("42"),
        ],
        vec![said("satisfied"), said("satisfied")],
    );
    let gate_runs_before_abandon = world.checks();
    let abandoned = Checkout::of(
        &world,
        &Settings {
            profile: "on-failure",
            ..settings(&world, 8)
        },
    )
    .run("beans:feedback-abandoned", &abandoning);
    let abandoned_paid = abandoning.paid();
    let created: Vec<String> = world
        .record_refs()
        .into_iter()
        .filter(|record| !refs_before.contains(record))
        .collect();
    let (retained, _) = match created.as_slice() {
        [record_ref] => evaluated_candidates(&world.history(record_ref)),
        _ => (vec![], vec![]),
    };
    let retried = Checkout::of(
        &world,
        &Settings {
            profile: "on-failure",
            ..settings(&world, 8)
        },
    )
    .run("beans:feedback-abandoned", &abandoning);
    measured.insert(
        "abandoned".to_string(),
        json!({
            "exit": abandoned.code,
            "paid": abandoned_paid,
            "retained_evaluations": retained.len(),
            "retry_exit": retried.code,
            "retry_paid": abandoning.paid() - abandoned_paid,
            "gate_runs": world.checks() - gate_runs_before_abandon,
        }),
    );
    launched.push(abandoned);
    launched.push(retried);

    let on_failure = |calls: u64| Settings {
        profile: "on-failure",
        ..settings(&world, calls)
    };
    let bounded = Gateways::serving(
        vec![answer("41"), answer("43"), answer("42")],
        vec![said("satisfied")],
    );
    let checks = world.checks();
    let spent = Checkout::of(&world, &on_failure(8)).run("beans:feedback-bounded", &bounded);
    let spent_paid = bounded.paid();
    let spent_checks = world.checks() - checks;
    let again = Checkout::of(&world, &on_failure(8)).run("beans:feedback-bounded", &bounded);
    measured.insert(
        "bounded".to_string(),
        json!({
            "exit": spent.code,
            "paid": spent_paid,
            "gate_runs": spent_checks,
            "retry_exit": again.code,
            "retry_paid": bounded.paid() - spent_paid,
            "retry_gate_runs": world.checks() - checks - spent_checks,
        }),
    );
    launched.push(spent);
    launched.push(again);

    let raising = Gateways::serving(
        vec![answer("41"), answer("42"), answer("42")],
        vec![said("satisfied"), said("satisfied")],
    );
    let checks = world.checks();
    let starved = Checkout::of(&world, &on_failure(3)).run("beans:feedback-raised", &raising);
    let starved_paid = raising.paid();
    let starved_checks = world.checks() - checks;
    let raised = Checkout::of(&world, &on_failure(3)).raise("beans:feedback-raised", 5, &raising);
    let repaired = Checkout::of(&world, &on_failure(3)).run("beans:feedback-raised", &raising);
    let repaired_paid = raising.paid() - starved_paid;
    let repaired_checks = world.checks() - checks - starved_checks;
    let settled = Checkout::of(&world, &on_failure(3)).run("beans:feedback-raised", &raising);
    let (raised_candidates, raised_gates) = evaluated_candidates(
        &world.history(
            settled.payload()["record"]["ref"]
                .as_str()
                .unwrap_or("absent"),
        ),
    );
    measured.insert(
        "raised".to_string(),
        json!({
            "starved": [starved.code, starved.reason(), starved_paid, starved_checks],
            "raise": raised.code,
            "repaired": [repaired.code, repaired_paid, repaired_checks],
            "settled": [settled.code, raising.paid() - starved_paid - repaired_paid],
            "evaluated_candidates": raised_candidates.len(),
            "gates": raised_gates.len(),
        }),
    );
    launched.extend([starved, raised, repaired, settled]);

    let unknown_gateways = Gateways::serving(vec![answer("42")], vec![said("satisfied")]);
    let unknown = Checkout::of(
        &world,
        &Settings {
            profile: "unapproved",
            ..settings(&world, 8)
        },
    )
    .run("beans:feedback-unknown", &unknown_gateways);
    measured.insert(
        "unknown".to_string(),
        json!([
            unknown.code,
            unknown_gateways.paid(),
            unknown.stderr.contains("fiddle::factory::profile_refused"),
        ]),
    );
    let distinct: std::collections::BTreeSet<String> = revisions
        .iter()
        .filter_map(|revision| revision.as_str().map(str::to_string))
        .filter(|revision| revision.len() == 64)
        .collect();
    measured.insert("distinct_revisions".to_string(), json!(distinct.len()));
    launched.push(unknown);
    measured.insert(
        "marks_printed".to_string(),
        json!(launched.iter().any(Launched::leaked)),
    );
    measured.insert(
        "launched".to_string(),
        json!(launched.iter().map(Launched::summary).collect::<Vec<_>>()),
    );
    Value::Object(measured)
}

#[test]
fn every_approved_feedback_id_runs_through_the_cli_against_one_gate() {
    let measured = exercise_feedback();
    let arm = |id: &str,
               feedback: &str,
               requests: usize,
               reviews: usize,
               gate_runs: usize,
               sensed: &[&str],
               candidates: usize,
               calls: u64| {
        json!({
            "exit": 0,
            "producer": {"id": id, "feedback": feedback},
            "isolation": "trusted-host",
            "developer_requests": requests,
            "reviews": reviews,
            "gate_runs": gate_runs,
            "sensed": sensed,
            "evaluated_candidates": candidates,
            "gates": 1,
            "actual_calls": calls,
        })
    };
    assert_eq!(
        [
            &measured["current"],
            &measured["guided"],
            &measured["on-demand"],
            &measured["on-failure"],
        ],
        [
            &arm("current", "final_gate", 1, 1, 1, &[], 1, 2),
            &arm("guided", "final_gate", 1, 1, 1, &[], 1, 2),
            &arm("on-demand", "on_demand", 1, 1, 1, &["draft-check"], 1, 2),
            &arm("on-failure", "on_failure", 2, 1, 2, &[], 2, 3),
        ],
        "{measured:#}"
    );
    assert_eq!(measured["distinct_revisions"], json!(4), "{measured:#}");
    let stopped = |profile: &str, kind: &str, exit: i32, outcome: &str, reason: Value| {
        json!({
            "profile": profile,
            "kind": kind,
            "exit": exit,
            "outcome": outcome,
            "terminal": kind,
            "reason": reason,
            "evaluated": false,
            "effects": 0,
            "paid": 1,
            "gate_runs": 0,
        })
    };
    assert_eq!(
        measured["stopped"],
        json!(["on-demand", "on-failure"]
            .iter()
            .flat_map(|profile| [
                stopped(profile, "no_change", 0, "retained", Value::Null),
                stopped(
                    profile,
                    "needs_input",
                    10,
                    "suspended",
                    json!("needs_input")
                ),
                stopped(profile, "rejected", 12, "rejected", Value::Null),
            ])
            .collect::<Vec<_>>()),
        "{measured:#}"
    );
    assert_eq!(
        measured["abandoned"],
        json!({
            "exit": 20,
            "paid": 2,
            "retained_evaluations": 1,
            "retry_exit": 0,
            "retry_paid": 2,
            "gate_runs": 2,
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["bounded"],
        json!({
            "exit": 12,
            "paid": 2,
            "gate_runs": 2,
            "retry_exit": 12,
            "retry_paid": 0,
            "retry_gate_runs": 0,
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["raised"],
        json!({
            "starved": [10, "budget_exhausted", 1, 1],
            "raise": 0,
            "repaired": [0, 2, 1],
            "settled": [0, 0],
            "evaluated_candidates": 2,
            "gates": 1,
        }),
        "{measured:#}"
    );
    assert_eq!(measured["unknown"], json!([2, 0, true]), "{measured:#}");
    assert_eq!(measured["marks_printed"], json!(false), "{measured:#}");
}
