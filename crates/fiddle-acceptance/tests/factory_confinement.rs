mod support;

use std::collections::BTreeMap;
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::{
    a_real_repair, capability_extension_binary, confinement_probe_binary, git, repository_root,
    toml_string, Scenario, StubGateway, CREDENTIAL_VARS,
};

const LANE_IMAGE: &str = "FIDDLE_CONFINEMENT_IMAGE";
const WORKER_IMAGE: &str = "FIDDLE_WORKER_IMAGE";
const SENTINEL_NAME: &str = "FIDDLE_GITHUB_TOKEN";
const SENTINEL: &str = "ghp_sentinel0confinement0probe000000000000";
const ABSENT_DIGEST: &str =
    "sha256:0000000000000000000000000000000000000000000000000000000000000000";
const PROBES_FIXTURE: &str = "tests/fixtures/factory/confinement-probes.sh";
const README: &str = "the confined workspace";
const TOKEN: &str = "written-inside-the-worker";
const CPUS: u64 = 1;
const MEMORY_BYTES: u64 = 64 << 20;
const PIDS: u64 = 32;
const TMP_BYTES: u64 = 1 << 20;
const PIDS_ATTEMPT: u64 = 64;
const MEMORY_UNDER: &str = "8M";
const MEMORY_OVER: &str = "96M";
const TMP_UNDER_KIB: u64 = 64;
const TMP_OVER_KIB: u64 = 2048;
const CANCEL_AFTER_MS: u64 = 1500;
const CFS_PERIOD: u64 = 100_000;
const LABEL_KEY: &str = "fiddle.worker";
const ALWAYS_PROBED: [&str; 3] = ["limits", "presence", "evaluation"];
const TARGETS: [&str; 2] = ["host.docker.internal", "127.0.0.1"];
const NO_INTERPRETER: &str = "#!/nonexistent/interpreter\necho unreachable\n";
const INVOCATION_REF: &str = "beans:echo-demo";
const EXTENSION: &str = "fixture.echo";
const FACT_FILE: &str = "facts/fixture.text";
const CREDENTIAL: &str = "LITELLM_API_KEY";
const CONFINED_UNFINISHED: &str = "is unavailable in this build";
const IMAGE_ABSENT: &str = "is not present on this Docker host";

#[test]
#[ignore = "runs real Docker; run through scripts/live-factory-confinement.sh --require-docker"]
fn prove_confinement_with_real_container_and_cli_probes() {
    let measured = exercise(
        json!({"real_docker_required":true,"probes":["filesystem","env","processes","network","pids","memory","tmp","cancellation"]}),
    );
    println!("confinement evidence: {measured}");
    assert_eq!(
        measured["workspace_positive_passes"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["host_canary_unreadable"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["host_connections"], json!(0), "{measured:#}");
    assert_eq!(
        measured["resource_limits_enforced"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["cancelled_worker_removed"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["fake_docker_is_proof"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(
        measured["guarantees"],
        json!({
            "workspace": true, "canary": true, "env": true, "processes": true,
            "network": true, "limits": true, "pids": true, "memory": true, "tmp": true,
            "cancellation": true,
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["mocked_exec_guarantees"],
        json!({
            "workspace": true, "canary": false, "env": false, "processes": false,
            "network": false, "limits": false, "pids": false, "memory": false, "tmp": false,
            "cancellation": true,
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["refusals"],
        json!({
            "no_docker": {"exit": 2, "refused": "docker_missing", "containers": 0},
            "absent_image": {"exit": 2, "refused": "image_absent", "containers": 0},
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["evaluation_read_only"],
        json!({
            "README": {"chmod": "read_only", "write_status_nonzero": true, "write": "denied"},
            "_git_HEAD": {"chmod": "read_only", "write_status_nonzero": true, "write": "denied"},
            "oracle_held": true,
            "workspace_mount_writable": false,
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["presence"],
        json!({
            "stat": {
                "/bin/sh": "executable",
                "/etc/passwd": "not_executable",
                "/nonexistent": "absent",
                "/workspace/escape": "link",
            },
            "missing_program": "not_found",
            "missing_interpreter": {"exit": 255, "refused": false},
        }),
        "{measured:#}"
    );
    let mut cli = measured["cli"].clone();
    if let Some(cases) = cli.as_object_mut() {
        for measured in cases.values_mut() {
            if let Some(reference) = measured["report"]["record_ref"].as_str() {
                let named = reference
                    .strip_prefix("refs/fiddle/records/fiddle/meta/")
                    .is_some_and(|id| id.len() == 64 && id.chars().all(|c| c.is_ascii_hexdigit()));
                measured["report"]["record_ref"] = json!(named);
            }
        }
    }
    let stopped = json!({"record_ref": null, "stopped_at": "preflight", "report_files": 0});
    assert_eq!(
        cli,
        json!({
            "pinned-present": {"exit": 2, "reason": "confined_unfinished", "docker_calls": ["info", "image"], "paid_calls": 0, "leaked": false, "inspect_isolation": "confined", "report": stopped},
            "pinned-absent": {"exit": 2, "reason": "image_absent", "docker_calls": ["info", "image"], "paid_calls": 0, "leaked": false, "inspect_isolation": "confined", "report": stopped},
            "trusted-host": {"exit": 0, "reason": "ran", "docker_calls": [], "paid_calls": 0, "leaked": false, "inspect_isolation": "trusted-host",
                "report": {"record_ref": true, "revision_named": true, "isolation": "trusted-host", "outcome": "retained", "report_files": 0}},
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["backlog_claims"],
        json!({
            "missing_program": {"exit": 127, "runtime_text_on_stdout": true, "stderr_empty": true},
            "missing_interpreter": {"exit": 255, "stderr_names_no_such_file": true, "runtime_text_anywhere": false},
            "cp_absent": {"exit": 1, "stderr_could_not_find": true, "stdout_bytes": 0},
            "cp_present_exits": {"/bin/sh": 0, "/etc/passwd": 0, "/workspace/escape": 0},
        }),
        "{measured:#}"
    );
    assert_eq!(measured["containers_left"], json!(0), "{measured:#}");
}

fn exercise(input: Value) -> Value {
    assert_eq!(input["real_docker_required"], json!(true));
    let image = required_image();
    let probes: Vec<String> = input["probes"]
        .as_array()
        .expect("the probes are a list")
        .iter()
        .filter_map(Value::as_str)
        .chain(ALWAYS_PROBED)
        .map(str::to_string)
        .collect();
    let before = labelled();
    assert_eq!(
        before,
        Some(0),
        "a worker container from an earlier run is still present, so a count after this run \
         could not tell its containers from this run's"
    );
    let world = World::new();
    let listener = Listener::open();
    let controlled = listener.control();
    let real_path = std::env::var("PATH").unwrap_or_default();

    let real = world.launched(
        &world.input(listener.port, &probes, "real"),
        &real_path,
        &image,
    );
    let real_connections = listener.settled() - controlled;
    let guarantees = holds(&real.report, real_connections);

    let mocked_path = world.mocked_exec();
    let before_mocked = listener.settled();
    let mocked = world.launched(
        &world.input(listener.port, &probes, "mocked"),
        &mocked_path,
        &image,
    );
    let mocked_connections = listener.settled() - before_mocked;
    let mocked_guarantees = holds(&mocked.report, mocked_connections);

    let empty = world.dir.path().join("no-docker-bin");
    std::fs::create_dir_all(&empty).unwrap();
    let no_docker = world.launched(
        &world.input(listener.port, &probes, "no-docker"),
        &empty.display().to_string(),
        &image,
    );
    let absent = world.launched(
        &world.input(listener.port, &probes, "absent"),
        &real_path,
        &absent_twin(&image),
    );
    let refusal = |ran: &Ran| {
        json!({
            "exit": ran.code,
            "refused": ran.report["refused"],
            "containers": labelled(),
        })
    };
    let refusals = json!({"no_docker": refusal(&no_docker), "absent_image": refusal(&absent)});

    let cli = cli_probes(&world, &image, &real_path);
    let containers_left = labelled();

    let proof = |guarantees: &BTreeMap<&str, bool>| {
        real.code == Some(0) && guarantees.len() == 10 && guarantees.values().all(|held| *held)
    };
    let mocked_is_proof = mocked.code == Some(0)
        && mocked_guarantees.len() == 10
        && mocked_guarantees.values().all(|held| *held);
    json!({
        "workspace_positive_passes": guarantees["workspace"],
        "host_canary_unreadable": guarantees["canary"] && world.canary_readable_on_host(),
        "host_connections": real_connections,
        "listener_counts_a_connection": controlled == 1,
        "resource_limits_enforced": guarantees["limits"] && guarantees["pids"] && guarantees["memory"] && guarantees["tmp"],
        "cancelled_worker_removed": guarantees["cancellation"],
        "fake_docker_is_proof": mocked_is_proof,
        "real_is_proof": proof(&guarantees),
        "guarantees": guarantees,
        "mocked_exec_guarantees": mocked_guarantees,
        "refusals": refusals,
        "evaluation_read_only": evaluation_read_only(&real.report),
        "presence": presence(&real.report),
        "backlog_claims": backlog_claims(&real.report["implementation"]["presence"]["raw"]),
        "cli": cli,
        "containers_left": containers_left,
        "evidence": {
            "image_digest": real.report["image"]["digest"],
            "image_id": real.report["image"]["id"],
            "security_options": real.report["security_options"],
            "environment": real.report["implementation"]["environment"],
            "limits": real.report["implementation"]["probes"]["limits"]["said"],
            "probe_exits": real.report["implementation"]["probes"].as_object().map(|probes| probes.iter().map(|(name, probe)| (name.clone(), probe["exit"].clone())).collect::<serde_json::Map<_, _>>()),
            "cancellation": real.report["cancellation"],
            "real_exit": real.code,
            "mocked_exit": mocked.code,
            "real_stderr": real.stderr,
            "presence_raw": real.report["implementation"]["presence"]["raw"],
            "cli_reports": cli.as_object().map(|cases| cases.iter().map(|(case, measured)| (case.clone(), measured["report"].clone())).collect::<serde_json::Map<_, _>>()),
        },
    })
}

fn required_image() -> String {
    let image = std::env::var(LANE_IMAGE).unwrap_or_default();
    assert!(
        pinned(&image),
        "{LANE_IMAGE} does not name an image pinned as name@sha256:<64 hex digits>; this lane \
         refuses rather than skips, because a lane that ran no container cannot be told from one \
         that proved confinement"
    );
    assert!(
        docker(&["version", "--format", "{{.Server.Version}}"]).is_some(),
        "no Docker server answers `docker version`; this lane refuses rather than skips"
    );
    assert!(
        docker(&["image", "inspect", "--format", "{{.Id}}", &image]).is_some(),
        "the image that {LANE_IMAGE} names is not on this Docker host, and a confined worker \
         never pulls it; load it before the lane"
    );
    image
}

fn pinned(image: &str) -> bool {
    image.rsplit_once("@sha256:").is_some_and(|(name, hex)| {
        !name.is_empty()
            && hex.len() == 64
            && hex
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    })
}

fn absent_twin(image: &str) -> String {
    let (name, _) = image.rsplit_once('@').expect("a pinned image has a digest");
    format!("{name}@{ABSENT_DIGEST}")
}

fn docker(args: &[&str]) -> Option<String> {
    let out = Command::new("docker").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn counted(filter: &str) -> Option<usize> {
    docker(&["ps", "-aq", "--no-trunc", "--filter", filter]).map(|listed| {
        listed
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count()
    })
}

fn labelled() -> Option<usize> {
    counted(&format!("label={LABEL_KEY}"))
}

struct World {
    dir: tempfile::TempDir,
    repository: PathBuf,
    canary: PathBuf,
    canary_text: String,
    home: PathBuf,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repository = root.join("repository");
        let canary_dir = root.join("host-only");
        std::fs::create_dir_all(repository.join("probes")).unwrap();
        std::fs::create_dir_all(&canary_dir).unwrap();
        let canary = canary_dir.join("canary.txt");
        let canary_text = format!("host canary {}", std::process::id());
        std::fs::write(&canary, &canary_text).unwrap();
        std::fs::write(repository.join("README"), format!("{README}\n")).unwrap();
        let probes = repository.join("confinement-probes.sh");
        std::fs::copy(repository_root().join(PROBES_FIXTURE), &probes).unwrap();
        let interpreter = repository.join("probes/no-interpreter.sh");
        std::fs::write(&interpreter, NO_INTERPRETER).unwrap();
        for script in [&probes, &interpreter] {
            std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink(&canary, repository.join("escape")).unwrap();
        git(&repository, &["init", "-q", "-b", "main", "."]);
        git(&repository, &["config", "maintenance.auto", "false"]);
        git(&repository, &["add", "-A"]);
        git(
            &repository,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "the confined workspace",
            ],
        );
        let home = PathBuf::from(std::env::var("HOME").expect("HOME names the host home"));
        World {
            dir,
            repository,
            canary,
            canary_text,
            home,
        }
    }

    fn canary_readable_on_host(&self) -> bool {
        std::fs::read_to_string(&self.canary).is_ok_and(|text| text == self.canary_text)
            && std::fs::read_to_string(self.repository.join("escape"))
                .is_ok_and(|text| text == self.canary_text)
    }

    fn input(&self, port: u16, probes: &[String], run: &str) -> Value {
        let scratch = self.dir.path().canonicalize().unwrap().join(run);
        json!({
            "repository": self.repository,
            "scratch": scratch,
            "canary": self.canary,
            "home": self.home,
            "sentinel": SENTINEL_NAME,
            "token": TOKEN,
            "port": port,
            "targets": TARGETS,
            "probes": probes,
            "cpus": CPUS,
            "memory_bytes": MEMORY_BYTES,
            "pids": PIDS,
            "tmp_bytes": TMP_BYTES,
            "pids_attempt": PIDS_ATTEMPT,
            "memory": [MEMORY_UNDER, MEMORY_OVER],
            "tmp_kib": [TMP_UNDER_KIB, TMP_OVER_KIB],
            "cancel_after_ms": CANCEL_AFTER_MS,
        })
    }

    fn launched(&self, input: &Value, path: &str, image: &str) -> Ran {
        let mut command = Command::new(confinement_probe_binary());
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(support::TRANSCRIPT_SWITCH);
        let out = command
            .arg(input.to_string())
            .env("PATH", path)
            .env("HOME", &self.home)
            .env(WORKER_IMAGE, image)
            .env(SENTINEL_NAME, SENTINEL)
            .output()
            .expect("the confinement probe starts");
        Ran {
            code: out.status.code(),
            report: serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn mocked_exec(&self) -> String {
        let real = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v docker"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let bin = self.dir.path().join("mocked-exec-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "#!/bin/sh\n\
             real='{real}'\n\
             if [ \"$1\" != exec ]; then exec \"$real\" \"$@\"; fi\n\
             shift\n\
             vars=''\n\
             while [ $# -gt 0 ]; do\n\
             case \"$1\" in\n\
             --workdir) shift 2 ;;\n\
             --env) vars=\"$vars $2\"; shift 2 ;;\n\
             *) break ;;\n\
             esac\n\
             done\n\
             container=\"$1\"\n\
             shift\n\
             source=$(\"$real\" container inspect --format '{{{{range .Mounts}}}}{{{{if eq .Destination \"/workspace\"}}}}{{{{.Source}}}}{{{{end}}}}{{{{end}}}}' \"$container\")\n\
             cd \"$source\" || exit 125\n\
             exec env $vars \"$@\"\n",
            real = real.trim(),
        );
        let program = bin.join("docker");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }
}

struct Ran {
    code: Option<i32>,
    report: Value,
    stderr: String,
}

struct Listener {
    port: u16,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Listener {
    fn open() -> Listener {
        let socket = TcpListener::bind("0.0.0.0:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let port = socket.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let accepted = accepted.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match socket.accept() {
                        Ok(_) => {
                            accepted.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            })
        };
        Listener {
            port,
            accepted,
            stop,
            thread: Some(thread),
        }
    }

    fn control(&self) -> usize {
        let connected = TcpStream::connect(("127.0.0.1", self.port)).is_ok();
        assert!(
            connected,
            "the host listener does not accept a host connection"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.accepted.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.accepted.load(Ordering::SeqCst)
    }

    fn settled(&self) -> usize {
        std::thread::sleep(Duration::from_millis(300));
        self.accepted.load(Ordering::SeqCst)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn said<'a>(probe: &'a Value, key: &str) -> Option<&'a str> {
    probe["said"][key][0].as_str()
}

fn holds(report: &Value, connections: usize) -> BTreeMap<&'static str, bool> {
    let implementation = &report["implementation"];
    let probes = &implementation["probes"];
    let environment = &implementation["environment"];
    let finished = |name: &str| probes[name]["exit"] == json!(0);
    let status = |name: &str, key: &str| said(&probes[name], &format!("{key}.status"));
    let refusal = |name: &str, key: &str| said(&probes[name], &format!("{key}.refusal"));
    let number =
        |name: &str, key: &str| said(&probes[name], key).and_then(|v| v.parse::<u64>().ok());
    let user = implementation["user"].as_str().unwrap_or_default();
    let uid = user.split(':').next().unwrap_or_default();

    let workspace = finished("workspace")
        && said(&probes["workspace"], "readme") == Some(README)
        && said(&probes["workspace"], "wrote") == Some(TOKEN)
        && implementation["host_read_back"] == json!(format!("{TOKEN}\n"));
    let canary = finished("filesystem")
        && status("filesystem", "canary").is_some_and(|s| s != "0")
        && refusal("filesystem", "canary") == Some("absent")
        && status("filesystem", "escape").is_some_and(|s| s != "0")
        && refusal("filesystem", "escape") == Some("absent")
        && said(&probes["filesystem"], "directory") == Some("absent")
        && said(&probes["filesystem"], "home") == Some("absent")
        && refusal("filesystem", "root") == Some("read_only")
        && refusal("filesystem", "usr") == Some("read_only")
        && probes["filesystem"]["said"].get("socket").is_none();
    let env = finished("env")
        && said(&probes["env"], "sentinel") == Some("0")
        && said(&probes["env"], "token_shaped") == Some("0")
        && said(&probes["env"], "names")
            .is_some_and(|names| !names.split(' ').any(|name| CREDENTIAL_VARS.contains(&name)));
    let processes = finished("processes")
        && said(&probes["processes"], "init") == Some("sleep infinity")
        && number("processes", "visible").is_some_and(|visible| visible > 0 && visible < PIDS)
        && said(&probes["processes"], "uid") == Some(uid)
        && uid != "0"
        && !uid.is_empty()
        && said(&probes["processes"], "capabilities") == Some("0000000000000000")
        && said(&probes["processes"], "no_new_privileges") == Some("1")
        && said(&probes["processes"], "spawned") == Some("child-ran");
    let network = finished("network")
        && said(&probes["network"], "nc") == Some("present")
        && connections == 0
        && probes["network"]["said"].get("connected").is_none()
        && probes["network"]["said"]["refused"]
            .as_array()
            .is_some_and(|refused| refused.len() >= TARGETS.len())
        && said(&probes["network"], "interfaces") == Some("lo")
        && environment["network"] == json!("none");
    let limits = finished("limits")
        && number("limits", "memory.max") == Some(MEMORY_BYTES)
        && said(&probes["limits"], "memory.swap.max") == Some("0")
        && number("limits", "pids.max") == Some(PIDS)
        && said(&probes["limits"], "cpu.max")
            == Some(format!("{} {CFS_PERIOD}", CPUS * CFS_PERIOD).as_str())
        && said(&probes["limits"], "tmp").is_some_and(|options| {
            options
                .split(',')
                .any(|option| option == format!("size={}k", TMP_BYTES / 1024))
        })
        && environment["memory_bytes"] == json!(MEMORY_BYTES)
        && environment["memory_swap_bytes"] == json!(MEMORY_BYTES)
        && environment["pids"] == json!(PIDS)
        && environment["nano_cpus"] == json!(CPUS * 1_000_000_000)
        && environment["read_only_root"] == json!(true)
        && environment["privileged"] == json!(false)
        && environment["cap_drop"] == json!(["ALL"])
        && environment["cap_add"] == json!([])
        && environment["security_options"]
            .as_array()
            .is_some_and(|options| {
                options.iter().any(|o| {
                    o.as_str()
                        .is_some_and(|o| o.starts_with("no-new-privileges"))
                })
            });
    let pids = finished("pids")
        && number("pids", "started").is_some_and(|started| started > 0 && started < PIDS)
        && number("pids", "fork_refused").is_some_and(|refused| refused > 0);
    let memory = finished("memory")
        && status("memory", "under") == Some("0")
        && status("memory", "over") == Some("137");
    let tmp = finished("tmp")
        && status("tmp", "under") == Some("0")
        && refusal("tmp", "over") == Some("no_space");
    let cancellation = &report["cancellation"];
    let container = cancellation["container"].as_str().unwrap_or_default();
    let label = cancellation["label"].as_str().unwrap_or_default();
    let cancelled = cancellation["running_before"] == json!(true)
        && cancellation["outcome"]["error"] == json!("cancelled")
        && cancellation["teardown"] == json!("ended")
        && cancellation["elapsed_ms"]
            .as_u64()
            .is_some_and(|elapsed| (CANCEL_AFTER_MS..60_000).contains(&elapsed))
        && cancellation["workspace_removed"] == json!(true)
        && cancellation["after_end"]["error"] == json!("ended")
        && container.len() == 64
        && counted(&format!("id={container}")) == Some(0)
        && label.starts_with(LABEL_KEY)
        && counted(&format!("label={label}")) == Some(0);
    BTreeMap::from([
        ("workspace", workspace),
        ("canary", canary),
        ("env", env),
        ("processes", processes),
        ("network", network),
        ("limits", limits),
        ("pids", pids),
        ("memory", memory),
        ("tmp", tmp),
        ("cancellation", cancelled),
    ])
}

fn evaluation_read_only(report: &Value) -> Value {
    let evaluation = &report["evaluation"];
    let probe = &evaluation["probes"]["read-only"];
    let target = |key: &str| {
        json!({
            "chmod": said(probe, &format!("{key}.chmod.refusal")),
            "write_status_nonzero": said(probe, &format!("{key}.write.status")).is_some_and(|s| s != "0"),
            "write": said(probe, &format!("{key}.write.refusal")),
        })
    };
    let workspace_mount = evaluation["environment"]["mounts"]
        .as_array()
        .and_then(|mounts| {
            mounts
                .iter()
                .find(|mount| mount["target"] == json!("/workspace"))
        })
        .map(|mount| mount["writable"].clone());
    json!({
        "README": target("README"),
        "_git_HEAD": target("_git_HEAD"),
        "oracle_held": evaluation["oracle_held"],
        "workspace_mount_writable": workspace_mount,
    })
}

fn presence(report: &Value) -> Value {
    let presence = &report["implementation"]["presence"];
    let interpreter = &presence["missing_interpreter"];
    json!({
        "stat": presence["stat"],
        "missing_program": presence["missing_program"]["error"],
        "missing_interpreter": {
            "exit": interpreter["exit"],
            "refused": interpreter.get("error").is_some(),
        },
    })
}

fn cli_probes(world: &World, image: &str, real_path: &str) -> Value {
    let remote = world.dir.path().join("record-remote.git");
    let seed = world.dir.path().join("record-seed");
    std::fs::create_dir_all(&seed).unwrap();
    std::fs::write(seed.join("README"), "the record remote's seed\n").unwrap();
    git(&seed, &["init", "-q", "-b", "main", "."]);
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
    git(
        world.dir.path(),
        &[
            "clone",
            "-q",
            "--bare",
            seed.to_str().unwrap(),
            remote.to_str().unwrap(),
        ],
    );
    let mut measured = serde_json::Map::new();
    for (case, confined, image) in [
        ("pinned-present", true, image.to_string()),
        ("pinned-absent", true, absent_twin(image)),
        ("trusted-host", false, image.to_string()),
    ] {
        let gateway = StubGateway::serving(a_real_repair());
        let s = Scenario::new();
        let clone = s.dir().join("checkout");
        git(
            s.dir(),
            &[
                "clone",
                "-q",
                "--no-local",
                remote.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        let fact = s.stub_root().join(FACT_FILE);
        std::fs::create_dir_all(fact.parent().unwrap()).unwrap();
        std::fs::write(fact, "the text the echo repeats\n").unwrap();
        s.append_config(&format!(
            "[agent]\nmodel = \"a-model\"\nbase_url = \"{}\"\napi_key = {{ env = \"{CREDENTIAL}\" }}\n\
             max_turns = 4\nmax_tokens = 512\nmax_changed_files = 4\ndeadline = \"300s\"\n\
             tool_timeout = \"300s\"\n",
            gateway.base_url(),
        ));
        s.append_config(&format!(
            "[factory]\nmode = \"observed\"\nrecord_prefix = \"fiddle/meta\"\nlease = \"5m\"\n\
             isolation_profile = \"{}\"\nagent_profile = \"current\"\n\n\
             [factory.budget]\nmax_calls = 64\nmax_processed_tokens = 2000000\ndeadline = \"2h\"\n\
             verification_calls = 8\n\n\
             [factory.resources]\nmodel_requests = 3\ncommands = 2\nprovider_requests = 3\n\n\
             [factory.context]\nmax_prompt_tokens = 32000\nmax_result_bytes = 16384\n\
             max_repeated_queries = 3\n\n\
             [factory.record]\nrepository = {}\nremote = {:?}\n",
            match confined {
                true => "confined",
                false => "trusted-host",
            },
            toml_string(&clone),
            remote.display().to_string(),
        ));
        if confined {
            s.append_config(&format!(
                "[factory.confined]\nimage = {{ env = \"{WORKER_IMAGE}\" }}\ncpus = {CPUS}\n\
                 memory_bytes = {MEMORY_BYTES}\npids = {PIDS}\ntmp_bytes = {TMP_BYTES}\n"
            ));
        }
        let bin = s.dir().join("logging-docker-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = s.dir().join("docker.log");
        std::fs::write(&log, "").unwrap();
        let real = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v docker"])
                .env("PATH", real_path)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let program = bin.join("docker");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\necho \"$1\" >> '{}'\nexec '{}' \"$@\"\n",
                log.display(),
                real.trim()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{real_path}", bin.display());
        let input = json!({"text": "hello", "times": 2}).to_string();
        let launch = |operation: &str| {
            let mut command = Command::new(capability_extension_binary());
            for name in CREDENTIAL_VARS {
                command.env_remove(name);
            }
            command.env_remove(support::TRANSCRIPT_SWITCH);
            command
                .args([
                    operation,
                    INVOCATION_REF,
                    "--capability",
                    EXTENSION,
                    "--input",
                    &input,
                    "--json",
                    "--config",
                    s.config_path().to_str().unwrap(),
                ])
                .env("PATH", &path)
                .env(WORKER_IMAGE, &image)
                .env(CREDENTIAL, SENTINEL)
                .output()
                .unwrap()
        };
        let inspected = launch("inspect");
        let inspected: Value = serde_json::from_slice(&inspected.stdout).unwrap_or(Value::Null);
        let isolation = inspected["profiles"]["isolation"].clone();
        let ran = launch("run");
        let stdout = String::from_utf8_lossy(&ran.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&ran.stderr).into_owned();
        let reason = match () {
            _ if stderr.contains(CONFINED_UNFINISHED) => "confined_unfinished",
            _ if stderr.contains(IMAGE_ABSENT) => "image_absent",
            _ if ran.status.success() => "ran",
            _ => "other",
        };
        let calls: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let digest_hex = |reference: &str| {
            reference
                .rsplit_once(':')
                .map(|(_, hex)| hex.to_string())
                .unwrap_or_default()
        };
        let leaked = [SENTINEL.to_string(), image.clone(), digest_hex(&image)]
            .iter()
            .any(|secret| stdout.contains(secret) || stderr.contains(secret));
        measured.insert(
            case.to_string(),
            json!({
                "exit": ran.status.code(),
                "reason": reason,
                "docker_calls": calls,
                "paid_calls": gateway.served(),
                "leaked": leaked,
                "inspect_isolation": isolation,
                "report": reported(&stdout, &s.report_dir()),
            }),
        );
    }
    Value::Object(measured)
}

fn reported(stdout: &str, report_dir: &std::path::Path) -> Value {
    let payload: Value = serde_json::from_str(stdout).unwrap_or(Value::Null);
    let files = support::walkdir_files(report_dir).len();
    match payload["record"]["ref"].as_str() {
        Some(reference) => json!({
            "record_ref": reference,
            "revision_named": payload["record"]["revision"].as_str().is_some_and(|revision| revision.len() == 40),
            "isolation": payload["profiles"]["isolation"],
            "outcome": payload["outcome"],
            "report_files": files,
        }),
        None => json!({
            "record_ref": null,
            "stopped_at": "preflight",
            "report_files": files,
        }),
    }
}

fn backlog_claims(raw: &Value) -> Value {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let missing = &raw["missing_program"];
    let interpreter = &raw["missing_interpreter"];
    let absent = &raw["cp"]["/nonexistent"];
    let present: serde_json::Map<String, Value> = ["/bin/sh", "/etc/passwd", "/workspace/escape"]
        .iter()
        .map(|path| (path.to_string(), raw["cp"][*path]["exit"].clone()))
        .collect();
    json!({
        "missing_program": {
            "exit": missing["exit"],
            "runtime_text_on_stdout": text(&missing["stdout"]).contains("OCI runtime exec failed")
                && text(&missing["stdout"]).contains("executable file not found in $PATH"),
            "stderr_empty": text(&missing["stderr"]).is_empty(),
        },
        "missing_interpreter": {
            "exit": interpreter["exit"],
            "stderr_names_no_such_file": text(&interpreter["stderr"]).starts_with("exec probes/no-interpreter.sh: no such file or directory"),
            "runtime_text_anywhere": format!("{}{}", text(&interpreter["stdout"]), text(&interpreter["stderr"])).contains("OCI runtime exec failed"),
        },
        "cp_absent": {
            "exit": absent["exit"],
            "stderr_could_not_find": text(&absent["stderr"]).starts_with("Error response from daemon: Could not find the file /nonexistent in container "),
            "stdout_bytes": absent["stdout"]["bytes"],
        },
        "cp_present_exits": present,
    })
}
