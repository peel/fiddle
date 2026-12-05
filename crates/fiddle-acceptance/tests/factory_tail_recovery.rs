mod support;

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use support::{
    accepted, capability_extension_binary, git, toml_string, Reply, StubGateway, CREDENTIAL_VARS,
};

const INVOCATION_REF: &str = "beans:answer-demo";
const CAPABILITY: &str = "fixture.answer";
const RECORD_PREFIX: &str = "fiddle/meta";
const ACCEPTANCE_NODE: &str = "implement/acceptance";
const TAIL_NODE: &str = "implement/tracker-link";
const ORACLE_CHECK: &str = "tests/acceptance/check.sh";

const MODEL_URL: &str = "CAPABILITY_EXTENSION_MODEL";
const REVIEWER_URL: &str = "CAPABILITY_EXTENSION_REVIEWER";
const TRACKER: &str = "tracker";
const TRACKER_LINKS: &str = "links";
const TRACKER_ATTEMPTS: &str = "attempts";
const TRACKER_DOWN: &str = "down";
const TRACKER_HOLD: &str = "hold";

const TOKEN: &str = "CAPABILITY_EXTENSION_TOKEN";
const SENTINEL: &str = "sk-sentinel-tail-recovery-must-never-be-printed-4d7a";
const REMOTE_MARK: &str = "remote-mark-tail-recovery-8e3b";
const CHECKOUT_MARK: &str = "checkout-mark-tail-recovery-2c6f";
const REPORT_MARK: &str = "report-mark-tail-recovery-71d0";
const STUB_MARK: &str = "stub-mark-tail-recovery-a95c";
const MARKS: [&str; 5] = [SENTINEL, REMOTE_MARK, CHECKOUT_MARK, REPORT_MARK, STUB_MARK];

const IDENTITY_VERSION: &str = "fiddle.identity.v1";
const PATIENCE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(50);

fn brief(text: &str) -> String {
    json!({ "text": text }).to_string()
}

fn answered(content: &str) -> Reply {
    accepted(support::completion(
        json!({"role": "assistant", "content": content}),
        "stop",
    ))
}

fn factory_table() -> String {
    format!(
        "[factory]\n\
         mode = \"observed\"\n\
         record_prefix = \"{RECORD_PREFIX}\"\n\
         lease = \"5m\"\n\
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

fn check_script(log: &Path, extra: &str) -> String {
    format!(
        "echo checked >> '{}'\ngrep -q '\"answer\":\"4' output.json\n{extra}",
        log.display()
    )
}

struct World {
    dir: tempfile::TempDir,
    stub: PathBuf,
    checks: PathBuf,
    model: StubGateway,
    reviewer: StubGateway,
    base: String,
}

#[derive(Clone, Copy, Debug, Default)]
struct Calls {
    model: usize,
    reviews: usize,
    checks: usize,
    attempts: usize,
    links: usize,
}

impl Calls {
    fn since(self, earlier: Calls) -> Value {
        json!({
            "model": self.model - earlier.model,
            "reviews": self.reviews - earlier.reviews,
            "checks": self.checks - earlier.checks,
            "attempts": self.attempts - earlier.attempts,
            "links": self.links - earlier.links,
        })
    }
}

impl World {
    fn new() -> World {
        World::judged("satisfied")
    }

    fn judged(judgment: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join(STUB_MARK);
        std::fs::create_dir_all(stub.join(TRACKER)).unwrap();
        let checks = dir.path().join("logs").join("checks.log");
        std::fs::create_dir_all(checks.parent().unwrap()).unwrap();
        let mut world = World {
            dir,
            stub,
            checks,
            model: StubGateway::serving(vec![answered("42"), answered("43")]),
            reviewer: StubGateway::serving((0..4).map(|_| answered(judgment)).collect::<Vec<_>>()),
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
        std::fs::write(&check, check_script(&self.checks, extra)).unwrap();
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

    fn tracker(&self, file: &str) -> PathBuf {
        self.stub.join(TRACKER).join(file)
    }

    fn switch(&self, file: &str, on: bool) {
        match on {
            true => std::fs::write(self.tracker(file), "on\n").unwrap(),
            false => std::fs::remove_file(self.tracker(file)).unwrap(),
        }
    }

    fn lines(&self, at: &Path) -> Vec<String> {
        std::fs::read_to_string(at)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn calls(&self) -> Calls {
        Calls {
            model: self.model.served(),
            reviews: self.reviewer.served(),
            checks: self.lines(&self.checks).len(),
            attempts: self.lines(&self.tracker(TRACKER_ATTEMPTS)).len(),
            links: self.lines(&self.tracker(TRACKER_LINKS)).len(),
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
}

struct Checkout {
    dir: tempfile::TempDir,
    config: PathBuf,
}

impl Checkout {
    fn of(world: &World, base: &str) -> Checkout {
        Checkout::with(world, Some(base), None)
    }

    fn with(world: &World, base: Option<&str>, reports: Option<&Path>) -> Checkout {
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
            "[project]\nname = \"icecube\"\n\n[stub]\nroot = {}\n\n[report]\ndir = {}\n\n\
             {}\n\
             [factory.record]\nrepository = {}\nremote = {:?}\n\n{}",
            toml_string(&world.stub),
            toml_string(reports.unwrap_or(&dir.path().join(REPORT_MARK))),
            factory_table(),
            toml_string(&clone),
            world.remote().display().to_string(),
            base.map(|base| format!("[factory.acceptance]\nbase = \"{base}\"\n"))
                .unwrap_or_default(),
        );
        std::fs::write(&config, document).unwrap();
        Checkout { dir, config }
    }

    fn command(&self, world: &World, text: &str) -> std::process::Command {
        self.operation(world, "run", text)
    }

    fn operation(&self, world: &World, operation: &str, text: &str) -> std::process::Command {
        let mut command = std::process::Command::new(capability_extension_binary());
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(support::TRANSCRIPT_SWITCH);
        command
            .args([
                operation,
                INVOCATION_REF,
                "--capability",
                CAPABILITY,
                "--input",
                &brief(text),
                "--json",
                "--config",
                self.config.to_str().unwrap(),
            ])
            .env(TOKEN, SENTINEL)
            .env(MODEL_URL, world.model.base_url())
            .env(REVIEWER_URL, world.reviewer.base_url());
        command
    }

    fn run(&self, world: &World, text: &str) -> Launched {
        Launched::from(self.command(world, text).output().unwrap())
    }

    fn inspect(&self, world: &World, text: &str) -> Launched {
        Launched::from(self.operation(world, "inspect", text).output().unwrap())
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

    fn stages(&self) -> Value {
        let payload = self.payload();
        json!({
            "executed": payload["executed"],
            "evaluation": payload["evaluation"],
            "effects": payload["effects"],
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

fn killed_after_retained_evaluation(
    world: &World,
    mut child: std::process::Child,
) -> (Option<Value>, Launched, bool) {
    let started = Instant::now();
    let mut evaluated = None;
    let mut blocked_in_tail = false;
    while started.elapsed() < PATIENCE {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        evaluated = world
            .record()
            .filter(|record| holds(record, ACCEPTANCE_NODE));
        blocked_in_tail = world.calls().attempts == 1;
        if evaluated.is_some() && blocked_in_tail {
            break;
        }
        std::thread::sleep(POLL);
    }
    let alive = child.try_wait().unwrap().is_none();
    if alive {
        child.kill().unwrap();
    }
    let out = child.wait_with_output().unwrap();
    (evaluated, Launched::from(out), alive && blocked_in_tail)
}

fn exercise(input: Value) -> Value {
    assert_eq!(input["kill_point"], json!("accepted-evaluation-pushed"));
    assert_eq!(input["delete_local"], json!(true));
    assert_eq!(input["tail"], json!("fail-then-succeed"));

    let world = World::new();
    let mut launched: Vec<Launched> = Vec::new();
    let before = world.calls();

    world.switch(TRACKER_HOLD, true);
    let first = Checkout::of(&world, &world.base);
    let child = first
        .command(&world, "answer the brief")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let (evaluated, killed, killed_in_tail) = killed_after_retained_evaluation(&world, child);
    world.switch(TRACKER_HOLD, false);
    let at_kill = world.calls();
    let first_dir = first.dir.path().to_path_buf();
    drop(first);
    let local_removed = !first_dir.exists();
    let kill = json!({
        "exit": killed.code,
        "killed_in_tail": killed_in_tail,
        "evaluation_retained": evaluated.is_some(),
        "tail_retained": evaluated.as_ref().is_some_and(|record| holds(record, TAIL_NODE)),
        "calls": at_kill.since(before),
        "local_removed": local_removed,
    });
    let retained = evaluated
        .as_ref()
        .map(|record| candidates(&record["outputs"], "implement"))
        .unwrap_or_default();
    launched.push(killed);

    world.switch(TRACKER_DOWN, true);
    let second = Checkout::of(&world, &world.base);
    let failed = second.run(&world, "answer the brief");
    drop(second);
    world.switch(TRACKER_DOWN, false);
    let after_failure = world.calls();

    let third = Checkout::of(&world, &world.base);
    let recovered = third.run(&world, "answer the brief");
    let after_recovery = world.calls();
    let settled = third.run(&world, "answer the brief");
    let after_settled = world.calls();
    drop(third);

    let recovered_candidates = candidates(&recovered.payload()["outputs"], "implement");
    let candidate_identical = retained.len() == 1
        && recovered_candidates == retained
        && candidates(&settled.payload()["outputs"], "implement") == retained
        && retained.iter().all(|(object, digest)| {
            let raw = std::process::Command::new("git")
                .args(["cat-file", "commit", object])
                .current_dir(world.remote())
                .output()
                .unwrap();
            raw.status.success()
                && digest_of_fields("artifact", &[b"candidate", &raw.stdout]) == *digest
        });

    let restart = after_settled.since(at_kill);
    let links = world.lines(&world.tracker(TRACKER_LINKS));
    let retained_object: Vec<String> = retained.iter().map(|(object, _)| object.clone()).collect();
    let tail_once_completed = failed.code == Some(11)
        && failed.stderr.contains("tracker-link")
        && recovered.code == Some(0)
        && settled.code == Some(0)
        && recovered.payload()["effects"] == json!([{"node": TAIL_NODE, "reused": false}])
        && settled.payload()["effects"] == json!([{"node": TAIL_NODE, "reused": true}])
        && links == retained_object;

    let changed_base = world.commit_rule("test -s output.json\n");
    let before_rule = world.calls();
    let ruled = Checkout::of(&world, &changed_base);
    let rechecked = ruled.run(&world, "answer the brief");
    let after_rule = world.calls();
    let rule_rechecks = rechecked.code == Some(0)
        && rechecked.payload()["evaluation"] == json!({"node": ACCEPTANCE_NODE, "reused": false})
        && rechecked.payload()["executed"] == json!([])
        && candidates(&rechecked.payload()["outputs"], "implement") == retained
        && after_rule.since(before_rule)
            == json!({"model": 0, "reviews": 1, "checks": 1, "attempts": 0, "links": 0});

    let before_brief = world.calls();
    let reanswered = ruled.run(&world, "answer another brief");
    let after_brief = world.calls();
    let reanswered_candidates = candidates(&reanswered.payload()["outputs"], "implement");
    let candidate_rechecks = reanswered.code == Some(0)
        && reanswered.payload()["evaluation"] == json!({"node": ACCEPTANCE_NODE, "reused": false})
        && reanswered.payload()["executed"] == json!(["implement"])
        && reanswered_candidates.len() == 1
        && reanswered_candidates != retained
        && after_brief.since(before_brief)
            == json!({"model": 1, "reviews": 1, "checks": 1, "attempts": 1, "links": 1});
    drop(ruled);

    let stages = json!({
        "failed": failed.stages(),
        "recovered": recovered.stages(),
        "settled": settled.stages(),
        "rechecked": rechecked.stages(),
        "reanswered": reanswered.stages(),
    });
    launched.extend([failed, recovered, settled, rechecked, reanswered]);
    let marks_printed = launched.iter().any(Launched::leaked);
    let bearer = format!("authorization: Bearer {SENTINEL}\r\n");
    let heads: Vec<String> = world
        .model
        .request_heads()
        .into_iter()
        .chain(world.reviewer.request_heads())
        .collect();
    let token_sent = json!([
        heads.len(),
        heads.iter().filter(|head| head.contains(&bearer)).count()
    ]);

    json!({
        "candidate_identical": candidate_identical,
        "restart_model_requests": restart["model"],
        "restart_evaluator_requests": restart["checks"].as_u64().unwrap_or(u64::MAX)
            + restart["reviews"].as_u64().unwrap_or(u64::MAX),
        "tail_once_completed": tail_once_completed,
        "changed_binding_rechecks": rule_rechecks && candidate_rechecks,
        "marks_printed": marks_printed,
        "remote_objects_leak": world.objects_leak(),
        "token_sent": token_sent,
        "kill": kill,
        "first_paid": at_kill.since(before),
        "failure_calls": after_failure.since(at_kill),
        "recovery_calls": after_recovery.since(after_failure),
        "settled_calls": after_settled.since(after_recovery),
        "rule_rechecks": rule_rechecks,
        "candidate_rechecks": candidate_rechecks,
        "links": links,
        "stages": stages,
        "launched": launched.iter().map(Launched::summary).collect::<Vec<_>>(),
    })
}

#[test]
fn prove_artifact_reuse_and_tail_recovery_from_the_public_cli() {
    let measured = exercise(
        json!({"kill_point":"accepted-evaluation-pushed","delete_local":true,"tail":"fail-then-succeed"}),
    );
    assert_eq!(
        measured["kill"],
        json!({
            "exit": null,
            "killed_in_tail": true,
            "evaluation_retained": true,
            "tail_retained": false,
            "calls": {"model": 1, "reviews": 1, "checks": 1, "attempts": 1, "links": 0},
            "local_removed": true,
        }),
        "{measured:#}"
    );
    assert_eq!(measured["candidate_identical"], json!(true), "{measured:#}");
    assert_eq!(measured["restart_model_requests"], json!(0), "{measured:#}");
    assert_eq!(
        measured["restart_evaluator_requests"],
        json!(0),
        "{measured:#}"
    );
    assert_eq!(measured["tail_once_completed"], json!(true), "{measured:#}");
    assert_eq!(
        measured["changed_binding_rechecks"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        [
            &measured["failure_calls"],
            &measured["recovery_calls"],
            &measured["settled_calls"],
        ],
        [
            &json!({"model": 0, "reviews": 0, "checks": 0, "attempts": 1, "links": 0}),
            &json!({"model": 0, "reviews": 0, "checks": 0, "attempts": 1, "links": 1}),
            &json!({"model": 0, "reviews": 0, "checks": 0, "attempts": 0, "links": 0}),
        ],
        "{measured:#}"
    );
    assert_eq!(measured["marks_printed"], json!(false), "{measured:#}");
    assert_eq!(
        measured["remote_objects_leak"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(measured["token_sent"], json!([5, 5]), "{measured:#}");
}

#[test]
fn a_gated_capability_is_refused_before_any_request_without_its_approved_base_or_scratch() {
    let world = World::new();
    let before = world.calls();
    let unapproved = Checkout::with(&world, None, None);
    let inspected = unapproved.inspect(&world, "answer the brief");
    let refused = unapproved.run(&world, "answer the brief");
    let approved = Checkout::of(&world, &world.base);
    let available = approved.inspect(&world, "answer the brief");
    let occupied = world.dir.path().join(REPORT_MARK);
    std::fs::write(&occupied, "a file, not a directory\n").unwrap();
    let scratchless = Checkout::with(&world, Some(&world.base), Some(&occupied.join("reports")));
    let unscratched = scratchless.run(&world, "answer the brief");
    let launched = [&inspected, &refused, &available, &unscratched];
    assert_eq!(
        json!({
            "inspected": inspected.payload()["execution"],
            "refused": [refused.code, refused.stderr.contains("fiddle::factory::acceptance_unconfigured")
                && refused.stderr.contains("names no [factory.acceptance] base")],
            "available": available.payload()["execution"],
            "unscratched": [unscratched.code, unscratched.stderr.contains(
                "the acceptance scratch directory under [report] dir cannot be created"
            )],
            "calls": world.calls().since(before),
            "record": world.record(),
            "leaked": launched.iter().any(|run| run.leaked()),
        }),
        json!({
            "inspected": {
                "available": false,
                "reason": "the capability `fixture.answer` finishes through a gate, and the \
                           document names no [factory.acceptance] base for its acceptance files",
            },
            "refused": [2, true],
            "available": {"available": true, "reason": null},
            "unscratched": [11, true],
            "calls": {"model": 0, "reviews": 0, "checks": 0, "attempts": 0, "links": 0},
            "record": null,
            "leaked": false,
        }),
        "{:#}",
        json!(launched.iter().map(|run| run.summary()).collect::<Vec<_>>())
    );
}

#[test]
fn a_candidate_the_reviewer_does_not_accept_is_rejected_and_reaches_no_tail() {
    let world = World::judged("unsatisfied");
    let before = world.calls();
    let checkout = Checkout::of(&world, &world.base);
    let rejected = checkout.run(&world, "answer the brief");
    let after_rejection = world.calls();
    let again = checkout.run(&world, "answer the brief");
    let record = world.record().unwrap_or(Value::Null);
    assert_eq!(
        json!({
            "rejected": rejected.code,
            "named": rejected.stderr.contains("fiddle::factory::rejected"),
            "calls": after_rejection.since(before),
            "evaluation_recorded": holds(&record, ACCEPTANCE_NODE),
            "tail_recorded": holds(&record, TAIL_NODE),
            "again": again.code,
            "again_calls": world.calls().since(after_rejection),
            "leaked": rejected.leaked() || again.leaked(),
        }),
        json!({
            "rejected": 12,
            "named": true,
            "calls": {"model": 1, "reviews": 1, "checks": 1, "attempts": 0, "links": 0},
            "evaluation_recorded": true,
            "tail_recorded": false,
            "again": 12,
            "again_calls": {"model": 0, "reviews": 0, "checks": 0, "attempts": 0, "links": 0},
            "leaked": false,
        }),
        "{:#}",
        json!([rejected.summary(), again.summary()])
    );
}
