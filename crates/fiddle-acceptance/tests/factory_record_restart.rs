mod support;

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use support::{
    a_real_repair, capability_extension_binary, fiddle_binary, git, toml_string, Scenario,
    StubGateway, CREDENTIAL_VARS,
};

const INVOCATION_REF: &str = "beans:echo-demo";
const EXTENSION: &str = "fixture.echo";
const FACT_FILE: &str = "facts/fixture.text";
const RECORD_PREFIX: &str = "fiddle/meta";

const CREDENTIAL: &str = "LITELLM_API_KEY";
const SENTINEL: &str = "sk-sentinel-record-restart-must-never-be-printed-9b2e";
const REMOTE_MARK: &str = "remote-mark-record-restart-5c1f";
const CHECKOUT_MARK: &str = "checkout-mark-record-restart-3d7a";

const IDENTITY_VERSION: &str = "fiddle.identity.v1";

fn echo_input() -> Value {
    json!({"text": "hello", "times": 2})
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

fn record_table(repository: &Path, remote: &str, policy: Option<&str>) -> String {
    let policy = policy
        .map(|rule| format!("policy = \"{rule}\"\n"))
        .unwrap_or_default();
    format!(
        "[factory.record]\nrepository = {}\nremote = {:?}\n{policy}",
        toml_string(repository),
        remote
    )
}

struct Remote {
    dir: tempfile::TempDir,
}

impl Remote {
    fn seeded() -> Remote {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        std::fs::write(seed.join("README"), "the record remote's seed\n").unwrap();
        git(&seed, &["init", "-q", "-b", "main", "."]);
        git(&seed, &["config", "maintenance.auto", "false"]);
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
                "seed",
            ],
        );
        let remote = Remote { dir };
        git(
            remote.dir.path(),
            &["clone", "-q", "--bare", path(&seed), path(&remote.path())],
        );
        remote
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join(format!("{REMOTE_MARK}.git"))
    }

    fn spelled(&self) -> String {
        self.path().display().to_string()
    }

    fn refs(&self) -> Vec<String> {
        refs_of(&self.path())
    }

    fn record_refs(&self) -> Vec<String> {
        self.refs()
            .into_iter()
            .filter(|line| line.contains(&format!("refs/fiddle/records/{RECORD_PREFIX}/")))
            .collect()
    }
}

struct Checkout {
    s: Scenario,
    gateway: StubGateway,
    clone: PathBuf,
}

impl Checkout {
    fn of(remote: &str, source: &Path, policy: Option<&str>) -> Checkout {
        let gateway = StubGateway::serving(a_real_repair());
        let s = Scenario::new();
        let clone = s.dir().join(CHECKOUT_MARK);
        git(
            s.dir(),
            &[
                "clone",
                "-q",
                "--no-local",
                "--single-branch",
                "--branch",
                "main",
                path(source),
                path(&clone),
            ],
        );
        git(&clone, &["config", "maintenance.auto", "false"]);
        let fact = s.stub_root().join(FACT_FILE);
        std::fs::create_dir_all(fact.parent().unwrap()).unwrap();
        std::fs::write(fact, "the text the echo repeats\n").unwrap();
        s.append_config(&format!(
            "[agent]\n\
             model = \"a-model\"\n\
             base_url = \"{}\"\n\
             api_key = {{ env = \"{CREDENTIAL}\" }}\n\
             max_turns = 4\n\
             max_tokens = 512\n\
             max_changed_files = 4\n\
             deadline = \"300s\"\n\
             tool_timeout = \"300s\"\n",
            gateway.base_url(),
        ));
        s.append_config(&factory_table());
        s.append_config(&record_table(&clone, remote, policy));
        Checkout { s, gateway, clone }
    }

    fn launch(&self, binary: &Path, args: &[&str]) -> Launched {
        self.launch_with(binary, args, &[])
    }

    fn launch_with(&self, binary: &Path, args: &[&str], env: &[(&str, String)]) -> Launched {
        let mut command = std::process::Command::new(binary);
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(support::TRANSCRIPT_SWITCH);
        for (name, value) in env {
            command.env(name, value);
        }
        let out = command
            .args(args)
            .args(["--config", self.s.config_path().to_str().unwrap()])
            .env(CREDENTIAL, SENTINEL)
            .output()
            .unwrap();
        Launched {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn observed(&self, operation: &str) -> Launched {
        let input = echo_input().to_string();
        self.launch(
            capability_extension_binary(),
            &[
                operation,
                INVOCATION_REF,
                "--capability",
                EXTENSION,
                "--input",
                &input,
                "--json",
            ],
        )
    }

    fn objects(&self) -> String {
        let packs = std::fs::read_dir(self.clone.join(".git/objects/pack"))
            .map(|entries| {
                let mut names: Vec<String> = entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                names.join(",")
            })
            .unwrap_or_default();
        format!(
            "{}packs: {packs}\n",
            git_output(&self.clone, &["count-objects", "-v"])
        )
    }

    fn footprint(&self) -> Vec<u64> {
        let objects = git_output(&self.clone, &["count-objects", "-v"]);
        let field = |name: &str| {
            let value = objects
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{name}: ")))
                .unwrap_or_else(|| panic!("git count-objects -v printed no `{name}`: {objects}"));
            value.parse::<u64>().unwrap_or_else(|error| {
                panic!("git count-objects -v printed `{name}: {value}`, not a count: {error}")
            })
        };
        let receipts = [self.s.report_dir(), self.s.stub_root().join("changes")]
            .iter()
            .map(|dir| support::walkdir_files(dir).len() as u64)
            .sum();
        vec![
            field("count"),
            field("in-pack"),
            field("packs"),
            self.local_refs().len() as u64,
            receipts,
        ]
    }

    fn holds_record_state(&self, revision: &str) -> bool {
        let named = self
            .local_refs()
            .iter()
            .any(|line| line.contains(&format!("/{RECORD_PREFIX}/")));
        let resolvable = std::process::Command::new("git")
            .args(["cat-file", "-e", &format!("{revision}^{{commit}}")])
            .current_dir(&self.clone)
            .output()
            .unwrap()
            .status
            .success();
        named || resolvable
    }

    fn local_refs(&self) -> Vec<String> {
        refs_of(&self.clone)
    }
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

    fn leaked(&self) -> bool {
        [SENTINEL, REMOTE_MARK, CHECKOUT_MARK]
            .iter()
            .any(|secret| self.stdout.contains(secret) || self.stderr.contains(secret))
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

fn git_bytes(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    out.stdout
}

fn refs_of(repository: &Path) -> Vec<String> {
    git_output(
        repository,
        &["for-each-ref", "--format=%(objectname) %(refname)"],
    )
    .lines()
    .map(str::to_string)
    .collect()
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

fn candidates(outputs: &Value) -> BTreeSet<(String, String)> {
    outputs
        .as_array()
        .into_iter()
        .flatten()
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

fn output_ids(outputs: &Value) -> BTreeSet<String> {
    outputs
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|output| output["id"].as_str().map(str::to_string))
        .collect()
}

fn planted_corrupt_record(remote: &Remote, work: &str) {
    let scratch = remote.dir.path().join("corrupt");
    std::fs::create_dir_all(&scratch).unwrap();
    git(&scratch, &["init", "-q", "."]);
    std::fs::write(scratch.join("record.json"), "this is not a record\n").unwrap();
    git(&scratch, &["add", "record.json"]);
    git(
        &scratch,
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "corrupt",
        ],
    );
    let refspec = format!("HEAD:refs/fiddle/records/{RECORD_PREFIX}/{work}");
    git(&scratch, &["push", "-q", path(&remote.path()), &refspec]);
}

fn exercise(input: Value) -> Value {
    assert_eq!(input["fresh_clone"], json!(true));
    assert_eq!(input["missing_local_reports"], json!(true));
    assert_eq!(input["remote_failure_control"], json!(true));

    let remote = Remote::seeded();
    let mut launched: Vec<Launched> = Vec::new();

    let first = Checkout::of(&remote.spelled(), &remote.path(), None);
    let ran = first.observed("run");
    let run = ran.payload();
    let first_dir = first.s.dir().to_path_buf();
    let first_paid = first.gateway.served();
    drop(first);
    let local_removed = !first_dir.exists();
    launched.push(ran);

    let fresh = Checkout::of(&remote.spelled(), &remote.path(), None);
    let run_revision = run["record"]["revision"]
        .as_str()
        .unwrap_or("0")
        .to_string();
    let fresh_clone_held_record = fresh.holds_record_state(&run_revision);
    let remote_before = remote.refs();
    let local_before = fresh.local_refs();
    let objects_before = fresh.objects();
    let inspected = fresh.observed("inspect");
    let inspect = inspected.payload();
    let inspect_creates_no_ref = remote.refs() == remote_before
        && fresh.local_refs() == local_before
        && !fresh.s.report_dir().exists();
    let inspect_writes_no_object = fresh.objects() == objects_before;

    let record = &inspect["record"];
    let run_generation = &run["identities"]["generation"];
    let same_generation_outputs_visible = launched[0].code == Some(0)
        && inspected.code == Some(0)
        && record["state"] == "present"
        && record["revision"] == run["record"]["revision"]
        && inspect["identities"]["generation"] == *run_generation
        && !output_ids(&run["outputs"]).is_empty()
        && output_ids(&record["outputs"]) == output_ids(&run["outputs"])
        && record["outputs"].as_array().is_some_and(|outputs| {
            outputs
                .iter()
                .all(|output| output["generation"] == *run_generation && output["valid"] == true)
        });

    let retained = candidates(&run["outputs"]);
    let exact_candidate_digest = retained.len() == 1
        && candidates(&record["outputs"]) == retained
        && retained.iter().all(|(object, digest)| {
            let raw = git_bytes(&remote.path(), &["cat-file", "commit", object]);
            digest_of_fields("artifact", &[b"candidate", &raw]) == *digest
        });

    let unreachable = remote.dir.path().join(format!("{REMOTE_MARK}-gone.git"));
    let untouched = Remote::seeded();
    let unavailable = Checkout::of(&unreachable.display().to_string(), &untouched.path(), None);
    let unavailable_before = unavailable.footprint();
    let unavailable_inspect = unavailable.observed("inspect");
    let unavailable_run = unavailable.observed("run");
    let unavailable_record = unavailable_inspect.payload()["record"].clone();

    let empty = Remote::seeded();
    let absent = Checkout::of(&empty.spelled(), &empty.path(), None);
    let absent_inspect = absent.observed("inspect");
    let absent_record = absent_inspect.payload()["record"].clone();
    let work = absent_inspect.payload()["identities"]["work"]
        .as_str()
        .unwrap_or_default()
        .to_string();

    let corrupt_remote = Remote::seeded();
    planted_corrupt_record(&corrupt_remote, &work);
    let corrupt = Checkout::of(&corrupt_remote.spelled(), &corrupt_remote.path(), None);
    let corrupt_inspect = corrupt.observed("inspect");
    let corrupt_record = corrupt_inspect.payload()["record"].clone();

    let denied_remote = Remote::seeded();
    let denied = Checkout::of(
        &denied_remote.spelled(),
        &denied_remote.path(),
        Some("deny"),
    );
    let denied_before = denied.footprint();
    let denied_run = denied.observed("run");

    let waiting = Checkout::of(&remote.spelled(), &remote.path(), None);
    std::fs::remove_file(waiting.s.stub_root().join(FACT_FILE)).unwrap();
    let waiting_before = waiting.footprint();
    let remote_before_waiting = remote.refs();
    let waiting_run = waiting.observed("run");
    let waiting_wrote =
        waiting.footprint() != waiting_before || remote.refs() != remote_before_waiting;

    let states = json!({
        "unavailable": unavailable_record["state"],
        "absent": absent_record["state"],
        "corrupt": corrupt_record["state"],
    });
    let histories_withheld = [&unavailable_record, &absent_record, &corrupt_record]
        .iter()
        .all(|record| record["outputs"].is_null() && record["state"] != "present");
    let unavailable_is_explicit = states
        == json!({"unavailable": "unavailable", "absent": "absent", "corrupt": "corrupt"})
        && histories_withheld
        && unavailable_record["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty())
        && unavailable_run.code == Some(11)
        && unavailable_run
            .stderr
            .contains("record store is unavailable")
        && denied_run.code == Some(20)
        && denied_run
            .stderr
            .contains("deployment policy denies the record update");

    let changed = |before: &[u64], after: &[u64]| -> u64 {
        before
            .iter()
            .zip(after)
            .map(|(before, after)| before.abs_diff(*after))
            .sum()
    };
    let writes_after_store_failure = changed(&unavailable_before, &unavailable.footprint())
        + changed(&denied_before, &denied.footprint())
        + denied_remote.record_refs().len() as u64;
    let store_failure_wrote_nothing = writes_after_store_failure == 0;
    let facts_waiting_is_retryable = waiting_run.code == Some(11)
        && waiting_run.stderr.contains("waits for facts")
        && !waiting_wrote;

    launched.extend([
        inspected,
        unavailable_inspect,
        unavailable_run,
        absent_inspect,
        corrupt_inspect,
        denied_run,
        waiting_run,
    ]);
    let credential_printed = launched.iter().any(Launched::leaked);

    json!({
        "same_generation_outputs_visible": same_generation_outputs_visible,
        "exact_candidate_digest": exact_candidate_digest,
        "inspect_creates_no_ref": inspect_creates_no_ref,
        "unavailable_is_explicit": unavailable_is_explicit,
        "writes_after_store_failure": writes_after_store_failure,
        "first_run_paid_calls": first_paid,
        "fresh_clone_held_record": fresh_clone_held_record,
        "inspect_writes_no_object": inspect_writes_no_object,
        "facts_waiting_is_retryable": facts_waiting_is_retryable,
        "store_failure_wrote_nothing": store_failure_wrote_nothing,
        "local_checkout_removed": local_removed,
        "remote_record_refs": remote.record_refs().len(),
        "credential_printed": credential_printed,
        "states": states,
        "launched": launched.iter().map(Launched::summary).collect::<Vec<_>>(),
    })
}

#[test]
fn prove_fresh_checkout_record_inspection_through_the_cli() {
    let measured = exercise(
        json!({"fresh_clone":true,"missing_local_reports":true,"remote_failure_control":true}),
    );
    assert_eq!(
        measured["same_generation_outputs_visible"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["exact_candidate_digest"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["inspect_creates_no_ref"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["unavailable_is_explicit"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["writes_after_store_failure"],
        json!(0),
        "{measured:#}"
    );
    assert_eq!(
        measured["fresh_clone_held_record"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(
        measured["inspect_writes_no_object"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["facts_waiting_is_retryable"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["store_failure_wrote_nothing"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["local_checkout_removed"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["remote_record_refs"], json!(1), "{measured:#}");
    assert_eq!(measured["credential_printed"], json!(false), "{measured:#}");
}

const WORKER_IMAGE: &str = "FIDDLE_WORKER_IMAGE";
const IMAGE_MARK: &str = "image-mark-record-restart.test/tool";
const IMAGE_DIGEST: &str =
    "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const IMAGE_ID: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";

fn confined(checkout: &Checkout) {
    let text = checkout.s.config_text().replace(
        "isolation_profile = \"trusted-host\"",
        "isolation_profile = \"confined\"",
    );
    std::fs::write(
        checkout.s.config_path(),
        format!(
            "{text}\n[factory.confined]\nimage = {{ env = \"{WORKER_IMAGE}\" }}\ncpus = 2\n\
             memory_bytes = 1073741824\npids = 256\ntmp_bytes = 67108864\n"
        ),
    )
    .unwrap();
}

fn worker_path(dir: &Path, docker: bool) -> (String, PathBuf) {
    let bin = dir.join("worker-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let git = String::from_utf8(
        std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    std::os::unix::fs::symlink(git.trim(), bin.join("git")).unwrap();
    let log = dir.join("docker.log");
    std::fs::write(&log, "").unwrap();
    if docker {
        let script = format!(
            "#!/bin/sh\n\
             echo \"$1\" >> '{log}'\n\
             case \"$1\" in\n\
             info) echo '{info}'; exit 0 ;;\n\
             image) echo '{image}'; exit 0 ;;\n\
             esac\n\
             exit 99\n",
            log = log.display(),
            info = json!({"MemoryLimit": true, "PidsLimit": true, "CpuCfsQuota": true, "SecurityOptions": ["name=seccomp,profile=builtin"]}),
            image =
                json!({"Id": IMAGE_ID, "RepoDigests": [format!("{IMAGE_MARK}@{IMAGE_DIGEST}")]}),
        );
        let program = bin.join("docker");
        std::fs::write(&program, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (bin.display().to_string(), log)
}

#[test]
fn a_confined_run_checks_its_worker_before_the_record_opens_or_a_request_is_sent() {
    let remote = Remote::seeded();
    let missing = remote.dir.path().join(format!("{CHECKOUT_MARK}-gone"));
    let mut measured = serde_json::Map::new();
    for (case, docker, profile, repository) in [
        ("no-docker", false, "confined", None),
        ("no-docker-no-repository", false, "confined", Some(&missing)),
        ("preflight-passes", true, "confined", None),
        (
            "trusted-host-no-repository",
            false,
            "trusted-host",
            Some(&missing),
        ),
    ] {
        let checkout = Checkout::of(&remote.spelled(), &remote.path(), None);
        if let Some(repository) = repository {
            let text = checkout
                .s
                .config_text()
                .replace(&toml_string(&checkout.clone), &toml_string(repository));
            std::fs::write(checkout.s.config_path(), text).unwrap();
        }
        if profile == "confined" {
            confined(&checkout);
        }
        let (path, log) = worker_path(checkout.s.dir(), docker);
        let remote_before = remote.refs();
        let local_before = checkout.local_refs();
        let input = echo_input().to_string();
        let ran = checkout.launch_with(
            capability_extension_binary(),
            &[
                "run",
                INVOCATION_REF,
                "--capability",
                EXTENSION,
                "--input",
                &input,
                "--json",
            ],
            &[
                ("PATH", path),
                (WORKER_IMAGE, format!("{IMAGE_MARK}@{IMAGE_DIGEST}")),
            ],
        );
        let inspected = checkout.launch_with(
            capability_extension_binary(),
            &[
                "inspect",
                INVOCATION_REF,
                "--capability",
                EXTENSION,
                "--input",
                &input,
                "--json",
            ],
            &[(WORKER_IMAGE, format!("{IMAGE_MARK}@{IMAGE_DIGEST}"))],
        );
        let execution = &inspected.payload()["execution"];
        let reason = match () {
            _ if ran.stderr.contains("no `docker` program is on the PATH") => "docker_missing",
            _ if ran.stderr.contains("is unavailable in this build") => "confined_unfinished",
            _ if ran.stderr.contains("record store is unavailable") => "record_unavailable",
            _ => "other",
        };
        measured.insert(
            case.to_string(),
            json!({
                "exit": ran.code,
                "reason": reason,
                "remote_refs_changed": remote.refs() != remote_before,
                "local_refs_changed": checkout.local_refs() != local_before,
                "paid_calls": checkout.gateway.served(),
                "docker_calls": std::fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect::<Vec<_>>(),
                "leaked": ran.leaked() || ran.stderr.contains(IMAGE_MARK) || ran.stdout.contains(IMAGE_MARK),
                "inspect_execution": match (execution["available"].as_bool(), execution["reason"].as_str()) {
                    (Some(false), Some(reason)) if reason.contains("is unavailable in this build") => "confined_unfinished",
                    (Some(false), Some(reason)) if reason.contains("record store") => "record",
                    (Some(true), None) => "available",
                    _ => "other",
                },
            }),
        );
    }
    let quiet = |exit: i32, reason: &str, docker_calls: Value, inspect: &str| {
        json!({
            "inspect_execution": inspect,
            "exit": exit,
            "reason": reason,
            "remote_refs_changed": false,
            "local_refs_changed": false,
            "paid_calls": 0,
            "docker_calls": docker_calls,
            "leaked": false,
        })
    };
    assert_eq!(
        Value::Object(measured),
        json!({
            "no-docker": quiet(2, "docker_missing", json!([]), "confined_unfinished"),
            "no-docker-no-repository": quiet(2, "docker_missing", json!([]), "confined_unfinished"),
            "preflight-passes": quiet(2, "confined_unfinished", json!(["info", "image"]), "confined_unfinished"),
            "trusted-host-no-repository": quiet(11, "record_unavailable", json!([]), "available"),
        })
    );
}

#[test]
fn config_check_proves_record_access_without_writing_a_ref() {
    let remote = Remote::seeded();
    let reachable = Checkout::of(&remote.spelled(), &remote.path(), None);
    let remote_before = remote.refs();
    let local_before = reachable.local_refs();
    let accepted = reachable.launch(fiddle_binary(), &["config", "check"]);
    assert_eq!(accepted.code, Some(0), "{:#}", accepted.summary());
    assert_eq!(
        remote.refs(),
        remote_before,
        "config check wrote a remote ref"
    );
    assert_eq!(
        reachable.local_refs(),
        local_before,
        "config check wrote a local ref"
    );

    let unreachable = remote.dir.path().join(format!("{REMOTE_MARK}-gone.git"));
    let unavailable = Checkout::of(&unreachable.display().to_string(), &remote.path(), None);
    let refused = unavailable.launch(fiddle_binary(), &["config", "check"]);
    assert_eq!(refused.code, Some(11), "{:#}", refused.summary());
    assert!(
        refused.stderr.contains("record store is unavailable")
            && !refused
                .stderr
                .contains("so this remote cannot authenticate"),
        "{:#}",
        refused.summary()
    );

    let mut misses = Vec::new();
    for (name, spelled, named) in [
        (
            "userinfo",
            format!("https://bot:{SENTINEL}@example.invalid/record.git"),
            "an https authority holds no user information",
        ),
        (
            "ssh-password",
            format!("ssh://git:{SENTINEL}@example.invalid/org/record.git"),
            "a user name holds only ASCII letters",
        ),
        (
            "helper",
            format!("ext::sh -c {SENTINEL}"),
            "factory.record.remote is not an accepted remote",
        ),
        (
            "relative",
            format!("{REMOTE_MARK}/record.git"),
            "factory.record.remote is not an accepted remote",
        ),
    ] {
        let malformed = Checkout::of(&spelled, &remote.path(), None);
        let checked = malformed.launch(fiddle_binary(), &["config", "check"]);
        if checked.code != Some(2) || !checked.stderr.contains(named) {
            misses.push(format!("{name}: {:#}", checked.summary()));
        }
        for collapsed in ["does not fit the schema", "<key>", "\u{1f}"] {
            if checked.stderr.contains(collapsed) {
                misses.push(format!("{name}: collapsed to `{collapsed}`"));
            }
        }
        if checked.leaked() {
            misses.push(format!(
                "{name}: printed the remote: {:#}",
                checked.summary()
            ));
        }
    }
    for (name, spelled) in [
        ("scp", format!("git@example.invalid:org/{REMOTE_MARK}.git")),
        (
            "ssh",
            format!("ssh://git@example.invalid/org/{REMOTE_MARK}.git"),
        ),
        (
            "https",
            format!("https://example.invalid/org/{REMOTE_MARK}.git"),
        ),
    ] {
        let networked = Checkout::of(&spelled, &remote.path(), None);
        let checked = networked.launch(fiddle_binary(), &["config", "check"]);
        if checked.code != Some(11)
            || !checked
                .stderr
                .contains("so this remote cannot authenticate")
        {
            misses.push(format!("{name}: {:#}", checked.summary()));
        }
        if checked.leaked() {
            misses.push(format!(
                "{name}: printed the remote: {:#}",
                checked.summary()
            ));
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
    for launched in [&accepted, &refused] {
        assert!(!launched.leaked(), "{:#}", launched.summary());
    }
}

fn answering_record_git(dir: &Path, operation: &str, answer: &str) -> (String, PathBuf) {
    let bin = dir.join("record-git-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let git = String::from_utf8(
        std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let log = dir.join("record-git.log");
    std::fs::write(&log, "").unwrap();
    let script = format!(
        "#!/bin/sh\n\
         record=no\n\
         failing=no\n\
         for argument in \"$@\"; do\n\
         case \"$argument\" in\n\
         core.hooksPath=/dev/null) record=yes ;;\n\
         {operation}) failing=yes ;;\n\
         esac\n\
         done\n\
         if [ \"$record\" = yes ] && [ \"$failing\" = yes ]; then\n\
         echo '{operation}' >> '{log}'\n\
         {answer}\n\
         fi\n\
         exec '{git}' \"$@\"\n",
        log = log.display(),
        git = git.trim(),
    );
    let program = bin.join("git");
    std::fs::write(&program, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin.display().to_string(), log)
}

#[test]
fn a_failed_record_write_names_the_git_operation_and_its_exit_status_and_no_local_path() {
    let remote = Remote::seeded();
    let checkout = Checkout::of(&remote.spelled(), &remote.path(), None);
    let (path, log) = answering_record_git(
        checkout.s.dir(),
        "mktree",
        "echo \"fatal: entry 'artifacts' object is unavailable in $(pwd)\" >&2; exit 128",
    );
    let input = echo_input().to_string();
    let ran = checkout.launch_with(
        capability_extension_binary(),
        &[
            "run",
            INVOCATION_REF,
            "--capability",
            EXTENSION,
            "--input",
            &input,
            "--json",
        ],
        &[("PATH", path)],
    );
    let retained: Vec<String> = [checkout.s.report_dir(), checkout.s.stub_root()]
        .iter()
        .flat_map(support::walkdir_files)
        .filter(|file| {
            std::fs::read(file)
                .map(|bytes| String::from_utf8_lossy(&bytes).contains(CHECKOUT_MARK))
                .unwrap_or(false)
        })
        .map(|file| file.display().to_string())
        .collect();
    assert_eq!(
        json!({
            "exit": ran.code,
            "forced": std::fs::read_to_string(&log).unwrap().lines().next(),
            "record_unavailable": ran.stderr.contains("fiddle::factory::record_unavailable"),
            "names_operation_and_status": ran.stderr.contains("git mktree failed: exit 128"),
            "keeps_git_message": ran.stderr.contains("object is unavailable in <local path>"),
            "leaked": ran.leaked(),
            "retained_with_path": retained,
        }),
        json!({
            "exit": 11,
            "forced": "mktree",
            "record_unavailable": true,
            "names_operation_and_status": true,
            "keeps_git_message": true,
            "leaked": false,
            "retained_with_path": [],
        }),
        "{:#}",
        ran.summary()
    );
}

#[test]
fn a_repository_check_that_answers_too_many_lines_names_the_count_and_no_local_path() {
    let remote = Remote::seeded();
    let checkout = Checkout::of(&remote.spelled(), &remote.path(), None);
    let (path, log) = answering_record_git(
        checkout.s.dir(),
        "--git-common-dir",
        "echo \"$(pwd)/.git\"; echo \"$(pwd)/.git\"; echo \"$(pwd)/.git\"; exit 0",
    );
    let input = echo_input().to_string();
    let ran = checkout.launch_with(
        capability_extension_binary(),
        &[
            "run",
            INVOCATION_REF,
            "--capability",
            EXTENSION,
            "--input",
            &input,
            "--json",
        ],
        &[("PATH", path)],
    );
    assert_eq!(
        json!({
            "exit": ran.code,
            "forced": std::fs::read_to_string(&log).unwrap().lines().next(),
            "record_unavailable": ran.stderr.contains("fiddle::factory::record_unavailable"),
            "names_the_count": ran.stderr.contains("git rev-parse answered 3 lines, not 2"),
            "leaked": ran.leaked(),
        }),
        json!({
            "exit": 11,
            "forced": "--git-common-dir",
            "record_unavailable": true,
            "names_the_count": true,
            "leaked": false,
        }),
        "{:#}",
        ran.summary()
    );
}

fn writable(dir: &Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    for entry in support::walkdir_dirs(dir)
        .into_iter()
        .chain([dir.to_path_buf()])
    {
        let mode = if writable { 0o755 } else { 0o555 };
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[test]
fn a_record_write_in_a_linked_worktree_names_no_path_of_the_main_checkout() {
    let remote = Remote::seeded();
    let checkout = Checkout::of(&remote.spelled(), &remote.path(), None);
    let linked = checkout.s.dir().join("linked-record");
    git(
        &checkout.clone,
        &["worktree", "add", "-q", "--detach", path(&linked), "main"],
    );
    let text = checkout
        .s
        .config_text()
        .replace(&toml_string(&checkout.clone), &toml_string(&linked));
    std::fs::write(checkout.s.config_path(), text).unwrap();
    let objects = checkout.clone.join(".git/objects");
    writable(&objects, false);
    let ran = checkout.observed("run");
    writable(&objects, true);
    assert_eq!(
        json!({
            "refused": ran.code != Some(0),
            "keeps_git_message": ran.stderr.contains("insufficient permission"),
            "names_the_objects_directory": ran.stderr.contains("<local path>/objects"),
            "leaked": ran.leaked(),
        }),
        json!({
            "refused": true,
            "keeps_git_message": true,
            "names_the_objects_directory": true,
            "leaked": false,
        }),
        "{:#}",
        ran.summary()
    );
}

#[test]
fn an_inspection_that_cannot_make_its_scratch_directory_names_no_path() {
    let remote = Remote::seeded();
    let checkout = Checkout::of(&remote.spelled(), &remote.path(), None);
    let ran = checkout.observed("run");
    assert_eq!(ran.code, Some(0), "{:#}", ran.summary());
    let gone = checkout.s.dir().join(format!("gone-{CHECKOUT_MARK}"));
    let input = echo_input().to_string();
    let inspected = checkout.launch_with(
        capability_extension_binary(),
        &[
            "inspect",
            INVOCATION_REF,
            "--capability",
            EXTENSION,
            "--input",
            &input,
            "--json",
        ],
        &[("TMPDIR", gone.display().to_string())],
    );
    let record = &inspected.payload()["record"];
    assert_eq!(
        json!({
            "state": record["state"],
            "names_the_scratch": record["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("cannot create a scratch directory")),
            "leaked": inspected.leaked(),
        }),
        json!({
            "state": "unavailable",
            "names_the_scratch": true,
            "leaked": false,
        }),
        "{:#}",
        inspected.summary()
    );
}

#[test]
fn a_linked_worktree_whose_git_directory_is_gone_names_no_path() {
    let remote = Remote::seeded();
    let checkout = Checkout::of(&remote.spelled(), &remote.path(), None);
    let linked = checkout.s.dir().join("linked-record");
    git(
        &checkout.clone,
        &["worktree", "add", "-q", "--detach", path(&linked), "main"],
    );
    let text = checkout
        .s
        .config_text()
        .replace(&toml_string(&checkout.clone), &toml_string(&linked));
    std::fs::write(checkout.s.config_path(), text).unwrap();
    std::fs::remove_dir_all(checkout.clone.join(".git/worktrees/linked-record")).unwrap();
    let ran = checkout.observed("run");
    assert_eq!(
        json!({
            "exit": ran.code,
            "record_unavailable": ran.stderr.contains("fiddle::factory::record_unavailable"),
            "names_the_operation": ran.stderr.contains("git rev-parse failed: exit 128"),
            "leaked": ran.leaked(),
        }),
        json!({
            "exit": 11,
            "record_unavailable": true,
            "names_the_operation": true,
            "leaked": false,
        }),
        "{:#}",
        ran.summary()
    );
}

#[test]
fn a_file_remote_that_does_not_answer_names_no_path() {
    let remote = Remote::seeded();
    let gone = remote.dir.path().join(format!("{REMOTE_MARK}-gone.git"));
    let checkout = Checkout::of(&format!("file://{}", gone.display()), &remote.path(), None);
    let checked = checkout.launch(fiddle_binary(), &["config", "check"]);
    assert_eq!(
        json!({
            "exit": checked.code,
            "record_unavailable": checked.stderr.contains("record store is unavailable"),
            "names_the_remote": checked.stderr.contains("factory.record.remote"),
            "leaked": checked.leaked(),
        }),
        json!({
            "exit": 11,
            "record_unavailable": true,
            "names_the_remote": true,
            "leaked": false,
        }),
        "{:#}",
        checked.summary()
    );
}
