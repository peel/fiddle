use std::collections::BTreeMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fiddle_runtime::core::{
    AttemptId, CapabilityId, DefinitionContract, DefinitionDigest, DeploymentRule, Digest,
    EffectName, GenerationId, InvocationRef, NodeId, NodeKey, ProducerDigest, ProducerProfile,
    RequestKey, WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::artifact::{
    artifact_digest, ArtifactKind, ArtifactRef, ObjectId, ObjectWriter,
};
use fiddle_runtime::factory::docker_worker::{
    unprivileged, ContainerId, ContainerPlan, DockerWorker, Exec, Executed, Inspected, WorkerError,
};
use fiddle_runtime::factory::record::OutputBinding;
use fiddle_runtime::factory::record_authority::{RecordAuthority, RecordScope};
use fiddle_runtime::factory::retain::{retain, Retention};
use fiddle_runtime::factory::worker::{
    preflight, Bounds, Cache, ConfinedDeclaration, ConfinedSpec, Declaration, DockerCli,
    ImageCommand, LocalImage, PortFault, Stat, Support, WorkerPort,
};
use fiddle_runtime::git::GitCli;
use fiddle_runtime::workspace::{Workspace, WorkspaceCommand};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const IMAGE_VARIABLE: &str = "FIDDLE_WORKER_IMAGE";
const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const IMAGE_ID: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";
const CONTAINER: &str = "c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";
const SEPARATOR: char = '\u{1f}';
const NAMESPACE: &str = "fiddle/meta";
const INVOCATION: &str = "jira:ISP-71";
const ATTEMPT: &str = "attempt-1";
const OUTPUT_BYTES: usize = 4096;
const CPUS: u64 = 2;
const MEMORY: u64 = 1 << 30;
const PIDS: u64 = 256;
const TMP: u64 = 64 << 20;
const PATIENT: Duration = Duration::from_secs(60);
const QUICK: Duration = Duration::from_secs(1);

#[test]
fn own_one_bounded_worker_lifecycle_per_attempt() {
    let measured =
        exercise(json!({"repository_commands":3,"cancel_during_command":true,"attempts":1}));
    assert_eq!(measured["containers_created"], json!(1), "{measured:#}");
    assert_eq!(
        measured["all_commands_use_worker"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["host_direct_execs"], json!(0), "{measured:#}");
    assert_eq!(
        measured["cancel_removes_worker"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["accepted_artifacts_removed"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(
        measured["candidate_holds_worker_answer"],
        json!(true),
        "{measured:#}"
    );
}

#[test]
fn cancellation_kills_the_command_group_then_the_container_then_the_workspace_once() {
    let measured = exercise(
        json!({"repository_commands":3,"cancel_during_command":true,"attempts":1,"host_control":true}),
    );
    assert_eq!(
        measured["verbs"],
        json!([
            "info",
            "image",
            "create",
            "start",
            "container",
            "exec",
            "exec",
            "exec",
            "kill",
            "rm"
        ]),
        "{measured:#}"
    );
    assert_eq!(measured["cancelled"], json!("cancelled"), "{measured:#}");
    assert_eq!(
        measured["spawned_child_alive"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(measured["exec_client_alive"], json!(false), "{measured:#}");
    assert_eq!(measured["workspace_left"], json!(false), "{measured:#}");
    assert_eq!(measured["second_end_records"], json!(0), "{measured:#}");
    assert_eq!(measured["run_after_end"], json!("ended"), "{measured:#}");
    assert_eq!(measured["candidate_on_remote"], json!(true), "{measured:#}");
    assert_eq!(measured["evidence_on_remote"], json!(true), "{measured:#}");
    assert_eq!(
        measured["unretained_on_remote"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(
        measured["host_control_direct_execs"],
        json!(1),
        "{measured:#}"
    );
}

#[test]
fn the_constructed_create_argv_and_the_inspect_comparison_hold_every_declared_bound() {
    let measured =
        exercise(json!({"repository_commands":2,"cancel_during_command":false,"attempts":1}));
    let create = &measured["create"];
    assert_eq!(
        create["user"],
        json!(unprivileged(id("-u"), id("-g"))),
        "{measured:#}"
    );
    assert_ne!(create["user_uid"], json!("0"), "{measured:#}");
    assert_eq!(create["--pull"], json!("never"), "{measured:#}");
    assert_eq!(create["--network"], json!("none"), "{measured:#}");
    assert_eq!(create["--cap-drop"], json!("ALL"), "{measured:#}");
    assert_eq!(
        create["--security-opt"],
        json!("no-new-privileges"),
        "{measured:#}"
    );
    assert_eq!(create["--read-only"], json!(true), "{measured:#}");
    assert_eq!(
        create["--tmpfs"],
        json!(format!("/tmp:rw,nosuid,nodev,size={TMP}")),
        "{measured:#}"
    );
    assert_eq!(create["--cpus"], json!(CPUS.to_string()), "{measured:#}");
    assert_eq!(
        create["--memory"],
        json!(MEMORY.to_string()),
        "{measured:#}"
    );
    assert_eq!(
        create["--memory-swap"],
        json!(MEMORY.to_string()),
        "{measured:#}"
    );
    assert_eq!(
        create["--pids-limit"],
        json!(PIDS.to_string()),
        "{measured:#}"
    );
    assert_eq!(create["--entrypoint"], json!("sleep"), "{measured:#}");
    assert!(
        create["--label"].as_str().is_some_and(|label| {
            label.strip_prefix("fiddle.worker=").is_some_and(|value| {
                value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
            })
        }),
        "{measured:#}"
    );
    assert_eq!(create["image"], json!(IMAGE_ID), "{measured:#}");
    assert_eq!(
        create["mounts"],
        json!([
            {"source": "tree", "target": "/workspace", "read_only": false},
            {"source": "history", "target": "/workspace/.git", "read_only": true},
            {"source": "cache", "target": "/caches/cargo", "read_only": true},
        ]),
        "{measured:#}"
    );
    assert_eq!(create["unexpected_flags"], json!([]), "{measured:#}");
    assert_eq!(create["host_sources_exposed"], json!([]), "{measured:#}");
    assert_eq!(
        measured["exec_env"],
        json!([
            "HOME=/tmp",
            "LANG=C",
            "GIT_AUTHOR_DATE=stamp",
            "GIT_COMMITTER_DATE=stamp"
        ]),
        "{measured:#}"
    );
    assert_eq!(measured["exec_shape"], json!(true), "{measured:#}");
    assert_eq!(
        measured["environment"],
        json!({
            "profile": "confined",
            "image_digest": DIGEST,
            "image_id": IMAGE_ID,
            "user": unprivileged(id("-u"), id("-g")),
            "network": "none",
            "read_only_root": true,
            "privileged": false,
            "cap_add": [],
            "cap_drop": ["ALL"],
            "security_options": ["no-new-privileges"],
            "nano_cpus": CPUS * 1_000_000_000,
            "memory_bytes": MEMORY,
            "memory_swap_bytes": MEMORY,
            "pids": PIDS,
            "scratch": format!("rw,nosuid,nodev,size={TMP}"),
            "mounts": [
                {"target": "/workspace", "writable": true},
                {"target": "/workspace/.git", "writable": false},
                {"target": "/caches/cargo", "writable": false},
            ],
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["verbs"],
        json!([
            "info",
            "image",
            "create",
            "start",
            "container",
            "exec",
            "exec",
            "kill",
            "rm"
        ]),
        "{measured:#}"
    );
    assert_eq!(measured["leaked"], json!([]), "{measured:#}");
}

#[test]
fn each_unsafe_start_or_command_is_refused_beside_the_control_that_corrects_it() {
    let measured = exercise_refusals();
    assert_eq!(
        measured["refusals"],
        json!({
            "diverged-network": "diverged:network",
            "diverged-memory": "diverged:memory bound",
            "diverged-capabilities": "diverged:capabilities",
            "diverged-root": "diverged:read-only root",
            "diverged-user": "diverged:user",
            "diverged-image": "diverged:image",
            "diverged-mounts": "diverged:mounts",
            "diverged-privileged": "diverged:unprivileged mode",
            "diverged-pids": "diverged:process bound",
            "diverged-scratch": "diverged:scratch bound",
            "diverged-security": "diverged:no-new-privileges option",
            "diverged-cpus": "diverged:CPU bound",
            "diverged-swap": "diverged:swap bound",
            "diverged-mount-source": "diverged:mounts",
            "comma-in-workspace": "unmountable_path",
            "cache-removed": "unsafe_mount",
            "cache-socket": "unsafe_mount",
            "home-unset": "home_unset",
            "undeclared": "undeclared",
            "undeclared-arguments": "undeclared",
            "timeout": "timed_out",
            "create-unreadable": "docker_unavailable",
            "cancelled-before": "cancelled",
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["controls"],
        json!({
            "valid": "started",
            "declared-prefix": "ran",
            "socket-in-workspace": "started",
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["verbs"],
        json!({
            "diverged-network": ["create", "start", "container", "kill", "rm"],
            "socket-in-workspace": ["create", "start", "container"],
            "comma-in-workspace": [],
            "cache-removed": [],
            "cache-socket": [],
            "home-unset": [],
            "undeclared": ["create", "start", "container"],
            "timeout": ["create", "start", "container", "exec", "kill", "rm", "create", "start", "container", "exec"],
            "create-unreadable": ["create"],
            "cancelled-before": ["create", "start", "container", "kill", "rm"],
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["refused_start_left_workspace"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(
        measured["timeout_child_alive"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(measured["after_timeout"], json!("ran"), "{measured:#}");
    assert_eq!(measured["socket_carried"], json!(false), "{measured:#}");
    assert_eq!(measured["cancelled_before_execs"], json!(0), "{measured:#}");
    assert_eq!(
        measured["cancelled_left_workspace"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(
        measured["flood"],
        json!({"bytes": OUTPUT_BYTES, "truncated": true}),
        "{measured:#}"
    );
    assert_eq!(
        measured["quiet"],
        json!({"stdout": "quiet\n", "truncated": false}),
        "{measured:#}"
    );
    assert_eq!(
        measured["dropped_worker_removed"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["leaked"], json!([]), "{measured:#}");
}

#[test]
fn a_failed_teardown_keeps_the_primary_fault_and_cancellation_reaches_create_start_inspect_and_exec(
) {
    let measured = exercise_teardown();
    assert_eq!(
        measured,
        json!({
            "failed_rm": {"end": "docker_unavailable", "rm_calls": 2, "second_end_ok": true, "second_end_records": 0},
            "cancel_with_failed_rm": {"kind": "cancelled", "cleanup_reported": true},
            "timeout_with_failed_rm": {"kind": "timed_out", "cleanup_reported": true},
            "cancel_before_create": {"kind": "cancelled", "creates": 0, "says_no_worker": true, "says_ended": false, "verbs": []},
            "cancel_in_create": {"kind": "cancelled", "prompt": true, "verbs": ["create", "ps", "rm"], "says_ended": true, "cleanup_reported": false},
            "cancel_in_start": {"kind": "cancelled", "prompt": true, "verbs": ["create", "start", "kill", "rm"], "says_ended": true, "cleanup_reported": false},
            "cancel_in_inspect": {"kind": "cancelled", "prompt": true, "verbs": ["create", "start", "container", "kill", "rm"], "says_ended": true, "cleanup_reported": false},
            "cancel_in_start_with_failed_rm": {"kind": "cancelled", "prompt": true, "verbs": ["create", "start", "kill", "rm", "rm"], "says_ended": false, "cleanup_reported": true},
            "diverged_with_failed_rm": {"kind": "diverged", "prompt": true, "verbs": ["create", "start", "container", "kill", "rm", "rm"], "says_ended": false, "cleanup_reported": true},
            "leaked": [],
        }),
        "{measured:#}"
    );
}

#[test]
fn docker_exec_failures_are_told_apart_from_the_command_exit_status() {
    let measured = exercise_exec_statuses();
    assert_eq!(
        measured,
        json!({
            "daemon-125": {"outcome": "exec_refused", "after": ["exec"]},
            "own-125": {"outcome": {"exit": 125}, "after": ["exec"]},
            "runtime-126-executable": {"outcome": {"exit": 126}, "after": ["exec"]},
            "runtime-126-plain": {"outcome": "not_invocable", "after": ["exec"]},
            "own-126": {"outcome": {"exit": 126}, "after": ["exec"]},
            "runtime-127-executable": {"outcome": {"exit": 127}, "after": ["exec"]},
            "runtime-127-absent": {"outcome": "not_found", "after": ["exec", "cp", "cp", "cp", "cp", "cp", "cp"]},
            "runtime-127-on-path": {"outcome": {"exit": 127}, "after": ["exec", "cp"]},
            "own-127": {"outcome": {"exit": 127}, "after": ["exec"]},
            "gone-137": {"outcome": "container_gone", "after": ["exec", "container", "kill", "rm"]},
            "own-137": {"outcome": {"exit": 137}, "after": ["exec", "container"]},
            "leaked": [],
        }),
        "{measured:#}"
    );
}

#[test]
fn a_root_or_root_group_host_maps_to_an_unprivileged_worker_user() {
    assert_eq!(unprivileged(0, 0), "65534:65534");
    assert_eq!(unprivileged(0, 20), "65534:65534");
    assert_eq!(unprivileged(501, 0), "501:65534");
    assert_eq!(unprivileged(501, 20), "501:20");
}

type Answer = fn(&mut Value);

type Prepare = Box<dyn Fn(&World)>;

struct World {
    dir: tempfile::TempDir,
    clone: PathBuf,
    remote: PathBuf,
    workspaces: PathBuf,
    home: PathBuf,
    cache: PathBuf,
    bin: PathBuf,
    log: PathBuf,
    ran: PathBuf,
    state: PathBuf,
}

impl World {
    fn new(workspaces: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let remote = root.join("remote.git");
        git(
            &root,
            &["init", "-q", "--bare", "-b", "main", path(&remote)],
        );
        let clone = root.join("clone");
        git(&root, &["clone", "-q", path(&remote), path(&clone)]);
        git(&clone, &["config", "user.name", "fiddle test"]);
        git(&clone, &["config", "user.email", "test@example.invalid"]);
        git(&clone, &["config", "commit.gpgsign", "false"]);
        let ran = root.join("ran.log");
        let pid = root.join("child.pid");
        let scripts = clone.join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        let script = |name: &str, body: String| {
            let file = scripts.join(name);
            std::fs::write(&file, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let log_line = |name: &str| {
            format!(
                "echo \"${{FIDDLE_RECORDER:-host}} {name} $$\" >> '{}'\n",
                ran.display()
            )
        };
        script(
            "answer.sh",
            format!("{}echo 'the answer' > answer.txt\n", log_line("answer")),
        );
        script(
            "spawn.sh",
            format!(
                "{}sleep 300 &\necho $! > '{pid}.tmp'\nmv '{pid}.tmp' '{pid}'\nwait\n",
                log_line("spawn"),
                pid = pid.display()
            ),
        );
        script(
            "flood.sh",
            "head -c 100000 /dev/zero | tr '\\000' a\n".to_string(),
        );
        script("quiet.sh", "echo quiet\n".to_string());
        script("other.sh", log_line("other"));
        git(&clone, &["add", "-A"]);
        git(&clone, &["commit", "-q", "-m", "base"]);
        let home = root.join("home");
        let cache = root.join("cache");
        let bin = root.join("bin");
        let state = root.join("state");
        for made in [&home, &cache, &bin, &state] {
            std::fs::create_dir_all(made).unwrap();
        }
        let log = root.join("docker.log");
        std::fs::write(&log, "").unwrap();
        let world = World {
            workspaces: root.join(workspaces),
            dir,
            clone,
            remote,
            home,
            cache,
            bin,
            log,
            ran,
            state,
        };
        world.write_docker();
        world.answer_inspect(&world.inspected());
        world
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn child_pid(&self) -> PathBuf {
        self.root().join("child.pid")
    }

    fn write_docker(&self) {
        let info = self.state.join("info.json");
        std::fs::write(
            &info,
            json!({
                "MemoryLimit": true,
                "PidsLimit": true,
                "CpuCfsQuota": true,
                "SecurityOptions": ["name=seccomp,profile=builtin"],
            })
            .to_string(),
        )
        .unwrap();
        let image = self.state.join("image.json");
        std::fs::write(
            &image,
            json!({"Id": IMAGE_ID, "RepoDigests": [format!("registry.test/tool@{DIGEST}")]})
                .to_string(),
        )
        .unwrap();
        let script = format!(
            "#!/bin/sh\n\
             {{ printf '%s' \"$$\"; for a in \"$@\"; do printf '\\037%s' \"$a\"; done; printf '\\n'; }} >> '{log}'\n\
             state='{state}'\n\
             case \"$1\" in\n\
             info) cat \"$state/info.json\"; exit 0 ;;\n\
             image) cat \"$state/image.json\"; exit 0 ;;\n\
             create)\n\
               prev=''; for a in \"$@\"; do [ \"$prev\" = --label ] && printf '%s' \"$a\" > \"$state/label\"; prev=\"$a\"; done\n\
               : > \"$state/created\"\n\
               for a in \"$@\"; do case \"$a\" in type=bind,source=*,target=/workspace) s=\"${{a#type=bind,source=}}\"; printf '%s' \"${{s%,target=/workspace}}\" > \"$state/workspace\" ;; esac; done\n\
               [ -f \"$state/create.slow\" ] && sleep 300\n\
               [ -f \"$state/create.answer\" ] && {{ cat \"$state/create.answer\"; exit 0; }}\n\
               echo {CONTAINER}; exit 0 ;;\n\
             start) [ -f \"$state/start.slow\" ] && sleep 300; exit 0 ;;\n\
             container) [ -f \"$state/inspect.slow\" ] && sleep 300; cat \"$state/inspect.json\"; exit 0 ;;\n\
             ps) [ -f \"$state/created\" ] && [ \"$5\" = \"label=$(cat \"$state/label\" 2>/dev/null)\" ] && echo {CONTAINER}; exit 0 ;;\n\
             kill) exit 0 ;;\n\
             cp) [ -f \"$state/cp.answer\" ] || {{ echo \"Error response from daemon: Could not find the file ${{2#*:}} in container\" >&2; exit 1; }}\n\
               held=\"$(cat \"$state/cp.answer\")\"; cd \"$(dirname \"$held\")\" && tar -cf - \"$(basename \"$held\")\"; exit 0 ;;\n\
             rm) [ -f \"$state/rm.fail\" ] && exit 1; exit 0 ;;\n\
             exec)\n\
               [ -f \"$state/exec.answer\" ] && {{ tail -n +2 \"$state/exec.answer\" >&2; exit \"$(head -n 1 \"$state/exec.answer\")\"; }}\n\
               shift; workdir=/; vars=''\n\
               while :; do case \"$1\" in --workdir) workdir=\"$2\"; shift 2 ;; --env) vars=\"$vars $2\"; shift 2 ;; -*) exit 125 ;; *) break ;; esac; done\n\
               [ \"$1\" = {CONTAINER} ] || exit 125\n\
               shift\n\
               case \"$workdir\" in /workspace*) dir=\"$(cat \"$state/workspace\")${{workdir#/workspace}}\" ;; *) exit 125 ;; esac\n\
               cd \"$dir\" || exit 126\n\
               exec env -i $vars PATH='{path}' FIDDLE_RECORDER=exec \"$@\" ;;\n\
             esac\n\
             exit 99\n",
            log = self.log.display(),
            state = self.state.display(),
            path = std::env::var("PATH").unwrap(),
        );
        let program = self.bin.join("docker");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn answer_inspect(&self, answer: &Value) {
        std::fs::write(self.state.join("inspect.json"), answer.to_string()).unwrap();
    }

    fn docker(&self) -> DockerCli {
        DockerCli::locate(self.bin.as_os_str(), PATIENT, CancellationToken::new()).unwrap()
    }

    fn env(&self, home: bool) -> impl Fn(&str) -> Option<String> {
        let home = home.then(|| self.home.display().to_string());
        move |name: &str| match name {
            IMAGE_VARIABLE => Some(format!("registry.test/tool@{DIGEST}")),
            "HOME" => home.clone(),
            _ => None,
        }
    }

    fn spec(&self, runtime: &tokio::runtime::Runtime, docker: &DockerCli) -> ConfinedSpec {
        let declared = Declaration::Confined(ConfinedDeclaration {
            image: IMAGE_VARIABLE.to_string(),
            bounds: Bounds {
                cpus: NonZeroU64::new(CPUS).unwrap(),
                memory_bytes: NonZeroU64::new(MEMORY).unwrap(),
                pids: NonZeroU64::new(PIDS).unwrap(),
                tmp_bytes: NonZeroU64::new(TMP).unwrap(),
            },
            commands: [
                ("scripts/answer.sh", vec![]),
                ("git", vec!["rev-parse"]),
                ("scripts/spawn.sh", vec![]),
                ("scripts/flood.sh", vec![]),
                ("scripts/quiet.sh", vec!["--quietly"]),
            ]
            .into_iter()
            .map(|(program, args)| ImageCommand {
                program: program.to_string(),
                args: args.into_iter().map(str::to_string).collect(),
            })
            .collect(),
            caches: vec![Cache {
                name: "cargo".to_string(),
                source: self.cache.clone(),
            }],
        });
        let spec = runtime
            .block_on(preflight(
                &declared,
                Some(docker as &dyn WorkerPort),
                &self.env(true),
            ))
            .unwrap();
        spec.confinement().unwrap().clone()
    }

    fn workspace(&self, cancel: CancellationToken) -> Workspace {
        Workspace::create(
            &self.clone,
            &self.workspaces,
            &AttemptId(ATTEMPT.to_string()),
            cancel,
        )
        .unwrap()
    }

    fn workspace_root(&self) -> PathBuf {
        self.workspaces.join(ATTEMPT)
    }

    fn tree_root(&self) -> PathBuf {
        self.workspaces.join(format!("{ATTEMPT}.worker"))
    }

    fn left(&self) -> bool {
        self.workspace_root().exists() || self.tree_root().exists()
    }

    fn calls(&self) -> Vec<(u32, Vec<String>)> {
        std::fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .map(|line| {
                let mut fields = line.split(SEPARATOR);
                let pid = fields.next().unwrap().parse().unwrap();
                (pid, fields.map(str::to_string).collect())
            })
            .collect()
    }

    fn verbs(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .map(|(_, call)| call[0].clone())
            .collect()
    }

    fn ran(&self) -> Vec<String> {
        std::fs::read_to_string(&self.ran)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn secrets(&self) -> Vec<String> {
        vec![
            self.root().display().to_string(),
            self.dir.path().display().to_string(),
            "registry.test".to_string(),
        ]
    }
}

impl World {
    fn inspected(&self) -> Value {
        json!({
            "Image": IMAGE_ID,
            "Config": {"User": unprivileged(id("-u"), id("-g"))},
            "HostConfig": {
                "NetworkMode": "none",
                "ReadonlyRootfs": true,
                "Privileged": false,
                "CapAdd": null,
                "CapDrop": ["ALL"],
                "SecurityOpt": ["no-new-privileges"],
                "NanoCpus": CPUS * 1_000_000_000,
                "Memory": MEMORY,
                "MemorySwap": MEMORY,
                "PidsLimit": PIDS,
                "Tmpfs": {"/tmp": format!("rw,nosuid,nodev,size={TMP}")},
            },
            "State": {"Running": true},
            "Mounts": [
                {"Source": self.tree_root().display().to_string(), "Destination": "/workspace", "RW": true},
                {"Source": self.tree_root().join(".git").display().to_string(), "Destination": "/workspace/.git", "RW": false},
                {"Source": self.cache.display().to_string(), "Destination": "/caches/cargo", "RW": false},
            ],
        })
    }
}

fn command(program: &str, args: &[&str], timeout: Duration) -> WorkspaceCommand {
    WorkspaceCommand {
        program: program.to_string(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        timeout,
    }
}

fn exercise(input: Value) -> Value {
    let runtime = runtime();
    let world = World::new("workspaces");
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let cancel = CancellationToken::new();
    let commands: Vec<WorkspaceCommand> = [
        command("scripts/answer.sh", &[], PATIENT),
        command("git", &["rev-parse", "HEAD"], PATIENT),
        command("scripts/spawn.sh", &[], PATIENT),
    ]
    .into_iter()
    .take(input["repository_commands"].as_u64().unwrap() as usize)
    .collect();
    let cancelling = input["cancel_during_command"] == json!(true);
    let attempts = input["attempts"].as_u64().unwrap();
    assert_eq!(attempts, 1, "this driver measures one attempt");

    let mut worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(cancel.clone()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(true),
        ))
        .unwrap();
    let environment = worker.environment().clone();
    let evidence = environment.evidence().unwrap();
    let stamp = git(&world.clone, &["log", "-1", "--format=%cI", "HEAD"]);

    let mut outcomes = Vec::new();
    let mut candidate = None;
    let mut retained = None;
    for (index, step) in commands.iter().enumerate() {
        let last = index + 1 == commands.len();
        if last && cancelling {
            let pid_file = world.child_pid();
            let token = cancel.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + PATIENT;
                while !pid_file.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                token.cancel();
            });
        }
        let outcome = runtime.block_on(worker.run(step));
        if step.program == "git" {
            if let Ok(result) = &outcome {
                let made = committed_from_tree(&world, result.stdout.trim());
                retained = Some(retain_candidate(&runtime, &world, &made, &evidence));
                candidate = Some(made);
            }
        }
        outcomes.push(match &outcome {
            Ok(result) => json!({"exit": result.exit_code}),
            Err(error) => json!(error.kind()),
        });
    }
    if !cancelling {
        runtime.block_on(worker.end()).unwrap();
    }
    let ended_at = world.calls().len();
    let second_end = runtime.block_on(worker.end());
    let run_after_end = runtime
        .block_on(worker.run(&commands[0]))
        .err()
        .map(|error| error.kind());
    drop(worker);
    let second_end_records = world.calls().len() - ended_at;

    let calls = world.calls();
    let verbs = world.verbs();
    let execs: Vec<&(u32, Vec<String>)> =
        calls.iter().filter(|(_, call)| call[0] == "exec").collect();
    let ran = world.ran();
    let host_direct = ran.iter().filter(|line| !line.starts_with("exec ")).count();
    let programs: Vec<String> = execs.iter().map(|(_, call)| program_of(call)).collect();
    let expected_programs: Vec<String> = commands.iter().map(|step| step.program.clone()).collect();
    let scripted = commands
        .iter()
        .filter(|step| step.program.starts_with("scripts/"))
        .count();
    let all_use_worker = programs == expected_programs
        && ran.len() == scripted
        && ran.iter().all(|line| line.starts_with("exec "));

    let child = std::fs::read_to_string(world.child_pid())
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok());
    let child_alive = child.map(still_alive);
    let client_alive = cancelling.then(|| execs.last().is_some_and(|(pid, _)| still_alive(*pid)));
    let tail: Vec<&str> = verbs
        .iter()
        .skip_while(|verb| *verb != "exec")
        .skip(execs.len())
        .map(String::as_str)
        .collect();
    let workspace_left = world.left();
    let cancelled = outcomes.last().cloned();
    let on_remote = |object: &str| {
        Command::new("git")
            .args(["--git-dir", path(&world.remote), "cat-file", "-e", object])
            .status()
            .unwrap()
            .success()
    };
    let unretained = git_input(
        &world.clone,
        &["hash-object", "-w", "--stdin"],
        b"never retained",
    );
    let unretained_on_remote = on_remote(&unretained);
    let candidate_on_remote = candidate
        .as_deref()
        .is_some_and(|commit| on_remote(&format!("{commit}^{{commit}}")));
    let evidence_on_remote = retained.as_ref().is_some_and(|object: &String| {
        Command::new("git")
            .args(["--git-dir", path(&world.remote), "cat-file", "blob", object])
            .output()
            .unwrap()
            .stdout
            == evidence
    });

    let create = calls
        .iter()
        .find(|(_, call)| call[0] == "create")
        .map(|(_, call)| described_create(call, &world))
        .unwrap_or(Value::Null);
    let exec_env: Vec<String> = execs
        .first()
        .map(|(_, call)| {
            call.windows(2)
                .filter(|pair| pair[0] == "--env")
                .map(|pair| pair[1].replace(&stamp, "stamp"))
                .collect()
        })
        .unwrap_or_default();
    let exec_shape = execs.iter().zip(&commands).all(|((_, call), step)| {
        let envs = call.iter().filter(|arg| *arg == "--env").count();
        let mut expected = vec![
            "exec".to_string(),
            "--workdir".to_string(),
            "/workspace".to_string(),
        ];
        expected.extend(call[3..3 + 2 * envs].iter().cloned());
        expected.push(CONTAINER.to_string());
        expected.push(step.program.clone());
        expected.extend(step.args.iter().cloned());
        *call == expected && envs == 4
    });
    let shown = format!("{:?} {:?}", environment, second_end);
    let leaked: Vec<String> = world
        .secrets()
        .into_iter()
        .filter(|secret| shown.contains(secret.as_str()))
        .collect();

    let mut measured = json!({
        "containers_created": verbs.iter().filter(|verb| *verb == "create").count(),
        "all_commands_use_worker": all_use_worker,
        "host_direct_execs": host_direct,
        "cancel_removes_worker": cancelling
            && cancelled == Some(json!("cancelled"))
            && tail == ["kill", "rm"]
            && child_alive == Some(false)
            && client_alive == Some(false)
            && !workspace_left
            && second_end_records == 0
            && second_end.is_ok(),
        "accepted_artifacts_removed": !(candidate_on_remote && evidence_on_remote),
        "verbs": verbs,
        "outcomes": outcomes,
        "cancelled": cancelled,
        "spawned_child_alive": child_alive,
        "exec_client_alive": client_alive,
        "workspace_left": workspace_left,
        "second_end_records": second_end_records,
        "run_after_end": run_after_end,
        "candidate_on_remote": candidate_on_remote,
        "candidate_holds_worker_answer": candidate.as_deref().is_some_and(|commit| {
            commit != git(&world.clone, &["rev-parse", "HEAD"]) && Command::new("git")
                .args(["--git-dir", path(&world.remote), "cat-file", "blob", &format!("{commit}:answer.txt")])
                .output()
                .is_ok_and(|out| out.status.success() && out.stdout == b"the answer\n")
        }),
        "unretained_on_remote": unretained_on_remote,
        "evidence_on_remote": evidence_on_remote,
        "create": create,
        "exec_env": exec_env,
        "exec_shape": exec_shape,
        "environment": serde_json::from_slice::<Value>(&evidence).unwrap(),
        "leaked": leaked,
    });

    if input["host_control"] == json!(true) {
        let control = World::new("workspaces");
        let workspace = control.workspace(CancellationToken::new());
        let ran = runtime.block_on(workspace.run(&command("scripts/other.sh", &[], PATIENT)));
        assert!(ran.is_ok(), "the host control did not run: {ran:?}");
        measured["host_control_direct_execs"] = json!(control
            .ran()
            .iter()
            .filter(|line| !line.starts_with("exec "))
            .count());
    }
    measured
}

fn exercise_refusals() -> Value {
    let runtime = runtime();
    let mut refusals = serde_json::Map::new();
    let mut controls = serde_json::Map::new();
    let mut verbs = serde_json::Map::new();
    let mut leaked = Vec::new();
    let mut refused_start_left_workspace = false;
    let mut socket_carried = true;

    let diverged: [(&str, Answer); 14] = [
        ("diverged-network", |answer| {
            answer["HostConfig"]["NetworkMode"] = json!("bridge")
        }),
        ("diverged-memory", |answer| {
            answer["HostConfig"]["Memory"] = json!(0)
        }),
        ("diverged-capabilities", |answer| {
            answer["HostConfig"]["CapDrop"] = json!(null)
        }),
        ("diverged-root", |answer| {
            answer["HostConfig"]["ReadonlyRootfs"] = json!(false)
        }),
        ("diverged-user", |answer| {
            answer["Config"]["User"] = json!("0:0")
        }),
        ("diverged-image", |answer| {
            answer["Image"] = json!(format!("sha256:{}", "4".repeat(64)))
        }),
        ("diverged-mounts", |answer| {
            answer["Mounts"][1]["RW"] = json!(true)
        }),
        ("diverged-privileged", |answer| {
            answer["HostConfig"]["Privileged"] = json!(true)
        }),
        ("diverged-pids", |answer| {
            answer["HostConfig"]["PidsLimit"] = json!(null)
        }),
        ("diverged-scratch", |answer| {
            answer["HostConfig"]["Tmpfs"] = json!({"/tmp": "rw"})
        }),
        ("diverged-security", |answer| {
            answer["HostConfig"]["SecurityOpt"] = json!(["label=disable"])
        }),
        ("diverged-cpus", |answer| {
            answer["HostConfig"]["NanoCpus"] = json!(0)
        }),
        ("diverged-mount-source", |answer| {
            answer["Mounts"][1]["Source"] = json!("/srv/elsewhere")
        }),
        ("diverged-swap", |answer| {
            answer["HostConfig"]["MemorySwap"] = json!(-1)
        }),
    ];
    let mut cases: Vec<(&str, Prepare)> = vec![("valid", Box::new(|_: &World| {}))];
    for (name, mutate) in diverged {
        cases.push((
            name,
            Box::new(move |world: &World| {
                let mut answer = world.inspected();
                mutate(&mut answer);
                world.answer_inspect(&answer);
            }),
        ));
    }
    cases.push((
        "create-unreadable",
        Box::new(|world: &World| {
            std::fs::write(world.state.join("create.answer"), "not-a-container\n").unwrap()
        }),
    ));
    cases.push((
        "cache-removed",
        Box::new(|world: &World| std::fs::remove_dir_all(&world.cache).unwrap()),
    ));
    cases.push((
        "cache-socket",
        Box::new(|world: &World| {
            drop(std::os::unix::net::UnixListener::bind(world.cache.join("s")).unwrap())
        }),
    ));
    for (case, prepare) in &cases {
        let world = World::new("workspaces");
        let docker = Arc::new(world.docker());
        let spec = world.spec(&runtime, &docker);
        prepare(&world);
        let started = world.calls().len();
        let outcome = runtime.block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(CancellationToken::new()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(true),
        ));
        let made: Vec<String> = world.verbs()[started..].to_vec();
        match outcome {
            Ok(mut worker) => {
                controls.insert(case.to_string(), json!("started"));
                runtime.block_on(worker.end()).unwrap();
            }
            Err(error) => {
                record_refusal(&mut refusals, &mut leaked, &world, case, &error);
                refused_start_left_workspace |= world.left();
                if *case == "diverged-network"
                    || case.starts_with("cache-")
                    || case.starts_with("create-")
                {
                    verbs.insert(case.to_string(), json!(made));
                }
            }
        }
    }

    for case in ["socket-in-workspace", "comma-in-workspace", "home-unset"] {
        let world = World::new(match case {
            "comma-in-workspace" => "work,spaces",
            _ => "workspaces",
        });
        let docker = Arc::new(world.docker());
        let spec = world.spec(&runtime, &docker);
        let workspace = world.workspace(CancellationToken::new());
        if case == "socket-in-workspace" {
            drop(std::os::unix::net::UnixListener::bind(workspace.root().join("s")).unwrap());
        }
        let started = world.calls().len();
        let outcome = runtime.block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            workspace,
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(case != "home-unset"),
        ));
        verbs.insert(case.to_string(), json!(world.verbs()[started..].to_vec()));
        match outcome {
            Ok(mut worker) if case == "socket-in-workspace" => {
                controls.insert(case.to_string(), json!("started"));
                socket_carried = holds_socket(&world.tree_root());
                runtime.block_on(worker.end()).unwrap();
            }
            Ok(_) => {
                refusals.insert(case.to_string(), json!(null));
            }
            Err(error) => record_refusal(&mut refusals, &mut leaked, &world, case, &error),
        }
        refused_start_left_workspace |= world.left();
    }

    let world = World::new("workspaces");
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let started = world.calls().len();
    let mut worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(CancellationToken::new()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(true),
        ))
        .unwrap();
    for (case, step) in [
        ("undeclared", command("scripts/other.sh", &[], PATIENT)),
        (
            "undeclared-arguments",
            command("scripts/quiet.sh", &[], PATIENT),
        ),
    ] {
        match runtime.block_on(worker.run(&step)) {
            Ok(_) => {
                refusals.insert(case.to_string(), json!(null));
            }
            Err(error) => record_refusal(&mut refusals, &mut leaked, &world, case, &error),
        }
    }
    verbs.insert(
        "undeclared".to_string(),
        json!(world.verbs()[started..].to_vec()),
    );
    let quiet = runtime
        .block_on(worker.run(&command("scripts/quiet.sh", &["--quietly", "now"], PATIENT)))
        .unwrap();
    controls.insert(
        "declared-prefix".to_string(),
        json!(match quiet.exit_code {
            0 => "ran",
            _ => "failed",
        }),
    );
    let flood = runtime
        .block_on(worker.run(&command("scripts/flood.sh", &[], PATIENT)))
        .unwrap();
    runtime.block_on(worker.end()).unwrap();

    let world = World::new("workspaces");
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let started = world.calls().len();
    let mut worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(CancellationToken::new()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(true),
        ))
        .unwrap();
    let timed = runtime.block_on(worker.run(&command("scripts/spawn.sh", &[], QUICK)));
    let child = std::fs::read_to_string(world.child_pid())
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok());
    match &timed {
        Ok(_) => {
            refusals.insert("timeout".to_string(), json!(null));
        }
        Err(error) => record_refusal(&mut refusals, &mut leaked, &world, "timeout", error),
    }
    let after =
        match runtime.block_on(worker.run(&command("scripts/quiet.sh", &["--quietly"], PATIENT))) {
            Ok(result) if result.exit_code == 0 => "ran".to_string(),
            Ok(_) => "failed".to_string(),
            Err(error) => error.kind().to_string(),
        };
    verbs.insert(
        "timeout".to_string(),
        json!(world.verbs()[started..].to_vec()),
    );
    drop(worker);

    let world = World::new("workspaces");
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(CancellationToken::new()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(true),
        ))
        .unwrap();
    drop(worker);
    let deadline = Instant::now() + PATIENT;
    let removed = |world: &World| {
        world
            .calls()
            .iter()
            .any(|(_, call)| call == &["rm", "-f", CONTAINER])
    };
    while !removed(&world) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let dropped_worker_removed = removed(&world);

    let world = World::new("workspaces");
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let cancel = CancellationToken::new();
    let started = world.calls().len();
    let counting = Arc::new(Counting::over(Arc::clone(&docker)));
    let mut worker = runtime
        .block_on(DockerWorker::start(
            counting.clone(),
            &spec,
            world.workspace(cancel.clone()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(true),
        ))
        .unwrap();
    cancel.cancel();
    match runtime.block_on(worker.run(&command("scripts/quiet.sh", &["--quietly"], PATIENT))) {
        Ok(_) => {
            refusals.insert("cancelled-before".to_string(), json!(null));
        }
        Err(error) => record_refusal(
            &mut refusals,
            &mut leaked,
            &world,
            "cancelled-before",
            &error,
        ),
    }
    verbs.insert(
        "cancelled-before".to_string(),
        json!(world.verbs()[started..].to_vec()),
    );
    let cancelled_left_workspace = world.left();
    drop(worker);
    let cancelled_before_execs = counting.execs.load(Ordering::SeqCst);

    json!({
        "refusals": refusals,
        "controls": controls,
        "cancelled_left_workspace": cancelled_left_workspace,
        "cancelled_before_execs": cancelled_before_execs,
        "verbs": verbs,
        "refused_start_left_workspace": refused_start_left_workspace,
        "timeout_child_alive": child.map(still_alive),
        "after_timeout": after,
        "socket_carried": socket_carried,
        "flood": {"bytes": flood.stdout.len(), "truncated": flood.truncated},
        "quiet": {"stdout": quiet.stdout, "truncated": quiet.truncated},
        "dropped_worker_removed": dropped_worker_removed,
        "leaked": leaked,
    })
}

fn exercise_teardown() -> Value {
    let runtime = runtime();
    let mut measured = serde_json::Map::new();
    let mut leaked = Vec::new();
    let rm_count = |world: &World, from: usize| {
        world.verbs()[from..]
            .iter()
            .filter(|verb| *verb == "rm")
            .count()
    };

    let world = World::new("workspaces");
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let mut worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(CancellationToken::new()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(true),
        ))
        .unwrap();
    std::fs::write(world.state.join("rm.fail"), "").unwrap();
    let before = world.calls().len();
    let ended = runtime.block_on(worker.end());
    let deadline = Instant::now() + Duration::from_secs(10);
    while rm_count(&world, before) < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let after_first = world.calls().len();
    let second = runtime.block_on(worker.end());
    measured.insert(
        "failed_rm".to_string(),
        json!({
            "end": ended.as_ref().err().map(WorkerError::kind),
            "rm_calls": rm_count(&world, before),
            "second_end_ok": second.is_ok(),
            "second_end_records": world.calls().len() - after_first,
        }),
    );
    if let Err(error) = &ended {
        noted(&mut leaked, &world, "failed_rm", error);
    }
    drop(worker);

    for (case, timeout) in [
        ("cancel_with_failed_rm", PATIENT),
        ("timeout_with_failed_rm", QUICK),
    ] {
        let world = World::new("workspaces");
        let docker = Arc::new(world.docker());
        let spec = world.spec(&runtime, &docker);
        let cancel = CancellationToken::new();
        let mut worker = runtime
            .block_on(DockerWorker::start(
                docker.clone(),
                &spec,
                world.workspace(cancel.clone()),
                NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
                &world.env(true),
            ))
            .unwrap();
        std::fs::write(world.state.join("rm.fail"), "").unwrap();
        if timeout == PATIENT {
            cancel_when(world.child_pid(), None, cancel.clone());
        }
        let outcome = runtime.block_on(worker.run(&command("scripts/spawn.sh", &[], timeout)));
        measured.insert(
            case.to_string(),
            match &outcome {
                Ok(_) => json!(null),
                Err(error) => {
                    noted(&mut leaked, &world, case, error);
                    json!({
                        "kind": error.kind(),
                        "cleanup_reported": error.to_string().contains("`docker rm` failed"),
                    })
                }
            },
        );
        drop(worker);
    }

    let world = World::new("workspaces");
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let counting = Arc::new(Counting::over(Arc::clone(&docker)));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let started = world.calls().len();
    let outcome = runtime.block_on(DockerWorker::start(
        counting.clone(),
        &spec,
        world.workspace(cancel.clone()),
        NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
        &world.env(true),
    ));
    measured.insert(
        "cancel_before_create".to_string(),
        match &outcome {
            Ok(_) => json!(null),
            Err(error) => {
                noted(&mut leaked, &world, "cancel_before_create", error);
                json!({
                    "kind": error.kind(),
                    "creates": counting.creates.load(Ordering::SeqCst),
                    "says_no_worker": error.to_string().contains("no worker container existed"),
                    "says_ended": error.to_string().contains("fiddle ended the worker"),
                    "verbs": world.verbs()[started..].to_vec(),
                })
            }
        },
    );

    for (case, slow, verb, rm_fails) in [
        ("cancel_in_create", Some("create"), "create", false),
        ("cancel_in_start", Some("start"), "start", false),
        ("cancel_in_inspect", Some("inspect"), "container", false),
        (
            "cancel_in_start_with_failed_rm",
            Some("start"),
            "start",
            true,
        ),
        ("diverged_with_failed_rm", None, "container", true),
    ] {
        let world = World::new("workspaces");
        let docker = Arc::new(world.docker());
        let spec = world.spec(&runtime, &docker);
        let cancel = CancellationToken::new();
        match slow {
            Some(slow) => {
                std::fs::write(world.state.join(format!("{slow}.slow")), "").unwrap();
                cancel_when(world.log.clone(), Some(verb), cancel.clone());
            }
            None => {
                let mut answer = world.inspected();
                answer["HostConfig"]["NetworkMode"] = json!("bridge");
                world.answer_inspect(&answer);
            }
        }
        if rm_fails {
            std::fs::write(world.state.join("rm.fail"), "").unwrap();
        }
        let started = world.calls().len();
        let clock = Instant::now();
        let outcome = runtime.block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(cancel.clone()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(true),
        ));
        let elapsed = clock.elapsed();
        let wanted = match rm_fails {
            true => 2,
            false => 1,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while rm_count(&world, started) < wanted && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        measured.insert(
            case.to_string(),
            match &outcome {
                Ok(_) => json!(null),
                Err(error) => {
                    noted(&mut leaked, &world, case, error);
                    json!({
                        "kind": error.kind(),
                        "prompt": elapsed < Duration::from_secs(30),
                        "verbs": world.verbs()[started..].to_vec(),
                        "says_ended": error.to_string().contains("fiddle ended the worker"),
                        "cleanup_reported": error.to_string().contains("`docker rm` failed"),
                    })
                }
            },
        );
    }
    measured.insert("leaked".to_string(), json!(leaked));
    Value::Object(measured)
}

fn exercise_exec_statuses() -> Value {
    let runtime = runtime();
    let mut measured = serde_json::Map::new();
    let mut leaked = Vec::new();
    let marker = "stderr-marker-must-not-be-echoed";
    let refused_126 = "OCI runtime exec failed: exec failed: permission denied: unknown";
    let refused_127 = "OCI runtime exec failed: exec failed: unable to start container process: exec: \"x\": executable file not found in $PATH: unknown";
    let quiet = ("scripts/quiet.sh", vec!["--quietly"]);
    let git = ("git", vec!["rev-parse", "HEAD"]);
    for (case, status, stderr, running, (program, args), setup) in [
        (
            "daemon-125",
            125,
            "Error response from daemon: refused",
            true,
            quiet.clone(),
            "",
        ),
        ("own-125", 125, "the tool failed", true, quiet.clone(), ""),
        (
            "runtime-126-executable",
            126,
            refused_126,
            true,
            quiet.clone(),
            "",
        ),
        (
            "runtime-126-plain",
            126,
            refused_126,
            true,
            quiet.clone(),
            "plain",
        ),
        (
            "own-126",
            126,
            "the tool denied it",
            true,
            quiet.clone(),
            "",
        ),
        (
            "runtime-127-executable",
            127,
            refused_127,
            true,
            quiet.clone(),
            "",
        ),
        (
            "runtime-127-absent",
            127,
            refused_127,
            true,
            git.clone(),
            "",
        ),
        (
            "runtime-127-on-path",
            127,
            refused_127,
            true,
            git.clone(),
            "on-path",
        ),
        ("own-127", 127, "sh: x: not found", true, quiet.clone(), ""),
        ("gone-137", 137, "", false, quiet.clone(), ""),
        ("own-137", 137, "", true, quiet.clone(), ""),
    ] {
        let world = World::new("workspaces");
        let docker = Arc::new(world.docker());
        let spec = world.spec(&runtime, &docker);
        let mut worker = runtime
            .block_on(DockerWorker::start(
                docker.clone(),
                &spec,
                world.workspace(CancellationToken::new()),
                NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
                &world.env(true),
            ))
            .unwrap();
        std::fs::write(
            world.state.join("exec.answer"),
            format!("{status}\n{stderr} {marker}\n"),
        )
        .unwrap();
        let script = world.tree_root().join("scripts/quiet.sh");
        match setup {
            "plain" => {
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap()
            }
            "on-path" => std::fs::write(world.state.join("cp.answer"), path(&script)).unwrap(),
            _ => {}
        }
        let mut answer = world.inspected();
        answer["State"]["Running"] = json!(running);
        world.answer_inspect(&answer);
        let before = world.calls().len();
        let outcome = runtime.block_on(worker.run(&command(program, &args, PATIENT)));
        let after = world.verbs()[before..].to_vec();
        measured.insert(
            case.to_string(),
            json!({
                "outcome": match &outcome {
                    Ok(result) => json!({"exit": result.exit_code}),
                    Err(error) => {
                        noted(&mut leaked, &world, case, error);
                        if error.to_string().contains(marker) {
                            leaked.push(format!("{case}: stderr"));
                        }
                        json!(error.kind())
                    }
                },
                "after": after,
            }),
        );
        std::fs::remove_file(world.state.join("exec.answer")).unwrap();
        let _ = std::fs::remove_file(world.state.join("cp.answer"));
        let _ = runtime.block_on(worker.end());
    }
    measured.insert("leaked".to_string(), json!(leaked));
    Value::Object(measured)
}

fn holds_socket(root: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_socket() => return true,
                Ok(kind) if kind.is_dir() => pending.push(entry.path()),
                _ => {}
            }
        }
    }
    false
}

fn cancel_when(watched: PathBuf, verb: Option<&'static str>, token: CancellationToken) {
    std::thread::spawn(move || {
        let deadline = Instant::now() + PATIENT;
        let seen = || match verb {
            None => watched.exists(),
            Some(verb) => std::fs::read_to_string(&watched)
                .unwrap_or_default()
                .lines()
                .any(|line| line.split(SEPARATOR).nth(1) == Some(verb)),
        };
        while !seen() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        token.cancel();
    });
}

struct Counting {
    inner: Arc<DockerCli>,
    execs: AtomicUsize,
    creates: AtomicUsize,
}

impl Counting {
    fn over(inner: Arc<DockerCli>) -> Counting {
        Counting {
            inner,
            execs: AtomicUsize::new(0),
            creates: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl WorkerPort for Counting {
    async fn support(&self) -> Result<Support, PortFault> {
        self.inner.support().await
    }

    async fn image(&self, reference: &str) -> Result<LocalImage, PortFault> {
        self.inner.image(reference).await
    }

    async fn create(
        &self,
        plan: &ContainerPlan,
        cancel: &CancellationToken,
    ) -> Result<ContainerId, PortFault> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        self.inner.create(plan, cancel).await
    }

    async fn start(
        &self,
        container: &ContainerId,
        cancel: &CancellationToken,
    ) -> Result<(), PortFault> {
        self.inner.start(container, cancel).await
    }

    async fn inspect(
        &self,
        container: &ContainerId,
        cancel: &CancellationToken,
    ) -> Result<Inspected, PortFault> {
        self.inner.inspect(container, cancel).await
    }

    async fn exec(
        &self,
        container: &ContainerId,
        exec: &Exec,
        timeout: Duration,
        cancel: &CancellationToken,
        output_bytes: usize,
    ) -> Result<Executed, PortFault> {
        self.execs.fetch_add(1, Ordering::SeqCst);
        self.inner
            .exec(container, exec, timeout, cancel, output_bytes)
            .await
    }

    async fn kill(&self, container: &ContainerId) -> Result<(), PortFault> {
        self.inner.kill(container).await
    }

    async fn remove(&self, container: &ContainerId) -> Result<(), PortFault> {
        self.inner.remove(container).await
    }

    async fn remove_labelled(&self, label: &str) -> Result<usize, PortFault> {
        self.inner.remove_labelled(label).await
    }

    async fn stat(
        &self,
        container: &ContainerId,
        path: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Stat>, PortFault> {
        self.inner.stat(container, path, cancel).await
    }

    fn abandon(&self, container: &ContainerId) {
        self.inner.abandon(container)
    }
}

fn noted(leaked: &mut Vec<String>, world: &World, case: &str, error: &WorkerError) {
    let shown = format!("{error} {error:?}");
    if world
        .secrets()
        .iter()
        .any(|secret| shown.contains(secret.as_str()))
    {
        leaked.push(case.to_string());
    }
}

fn record_refusal(
    refusals: &mut serde_json::Map<String, Value>,
    leaked: &mut Vec<String>,
    world: &World,
    case: &str,
    error: &WorkerError,
) {
    let named = match error {
        WorkerError::Diverged { field, .. } => format!("diverged:{field}"),
        other => other.kind().to_string(),
    };
    refusals.insert(case.to_string(), json!(named));
    let shown = format!("{error} {error:?}");
    if world
        .secrets()
        .iter()
        .any(|secret| shown.contains(secret.as_str()))
    {
        leaked.push(case.to_string());
    }
}

fn described_create(call: &[String], world: &World) -> Value {
    let valued = [
        "--pull",
        "--label",
        "--user",
        "--network",
        "--cap-drop",
        "--security-opt",
        "--tmpfs",
        "--cpus",
        "--memory",
        "--memory-swap",
        "--pids-limit",
        "--workdir",
        "--entrypoint",
    ];
    let mut described = serde_json::Map::new();
    let mut mounts = Vec::new();
    let mut unexpected = Vec::new();
    let mut positional = Vec::new();
    let mut exposed = Vec::new();
    let tree = Some(world.tree_root());
    let history = Some(world.tree_root().join(".git"));
    let cache = world.cache.canonicalize().ok();
    let mut args = call[1..].iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--read-only" => {
                described.insert(arg.clone(), json!(true));
            }
            "--mount" => {
                let spec = args.next().unwrap();
                let fields: BTreeMap<&str, &str> = spec
                    .split(',')
                    .map(|field| field.split_once('=').unwrap_or((field, "")))
                    .collect();
                let source = PathBuf::from(fields["source"]);
                let named = [(&tree, "tree"), (&history, "history"), (&cache, "cache")]
                    .into_iter()
                    .find(|(known, _)| known.as_ref() == Some(&source))
                    .map_or("other", |(_, name)| name);
                if world.home.starts_with(&source)
                    || source.starts_with("/var/run")
                    || source.starts_with("/run")
                    || spec.contains("docker.sock")
                {
                    exposed.push(named.to_string());
                }
                mounts.push(json!({
                    "source": named,
                    "target": fields["target"],
                    "read_only": fields.contains_key("readonly"),
                }));
            }
            flag if valued.contains(&flag) => {
                described.insert(flag.to_string(), json!(args.next().unwrap()));
            }
            flag if flag.starts_with('-') => unexpected.push(flag.to_string()),
            value => positional.push(value.to_string()),
        }
    }
    let user = described.get("--user").cloned().unwrap_or(Value::Null);
    described.insert("user".to_string(), user.clone());
    described.insert(
        "user_uid".to_string(),
        json!(user.as_str().and_then(|user| user.split(':').next())),
    );
    described.insert("image".to_string(), json!(positional.first()));
    described.insert("idle".to_string(), json!(positional.get(1..)));
    described.insert("mounts".to_string(), json!(mounts));
    described.insert("unexpected_flags".to_string(), json!(unexpected));
    described.insert("host_sources_exposed".to_string(), json!(exposed));
    Value::Object(described)
}

fn program_of(call: &[String]) -> String {
    let at = call.iter().position(|arg| arg == CONTAINER).unwrap();
    call[at + 1].clone()
}

fn committed_from_tree(world: &World, parent: &str) -> String {
    let index = world.root().join("candidate.index");
    let tree = world.tree_root();
    let host_git = |args: &[&str]| {
        let out = Command::new("git")
            .args([
                "--git-dir",
                path(&world.clone.join(".git")),
                "--work-tree",
                path(&tree),
            ])
            .args(args)
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "fiddle test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "fiddle test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    host_git(&["read-tree", parent]);
    host_git(&["add", "-A"]);
    let written = host_git(&["write-tree"]);
    host_git(&[
        "commit-tree",
        &written,
        "-p",
        parent,
        "-m",
        "candidate from the worker tree",
    ])
}

fn retain_candidate(
    runtime: &tokio::runtime::Runtime,
    world: &World,
    commit: &str,
    evidence: &[u8],
) -> String {
    let writer = ObjectWriter::new(&world.clone).unwrap();
    let environment = writer.blob(ArtifactKind::Evidence, evidence).unwrap();
    let raw = Command::new("git")
        .args(["cat-file", "commit", commit])
        .current_dir(&world.clone)
        .output()
        .unwrap()
        .stdout;
    let work = work_key();
    let request = RequestKey::derive(&work, "answer the brief", &[], &[]).unwrap();
    let output = OutputBinding {
        key: NodeKey {
            generation: GenerationId::of(&request),
            node: NodeId::parse("implement/candidate").unwrap(),
            definition: definition(),
            input: Digest::of_fields("test.input", &[b"brief"]),
        },
        producer: producer(),
        facts: vec![],
        artifacts: vec![
            ArtifactRef {
                object: ObjectId::parse(commit).unwrap(),
                digest: artifact_digest(ArtifactKind::Candidate, &raw),
                kind: ArtifactKind::Candidate,
            },
            environment.clone(),
        ],
        evidence: vec![],
    };
    let cancel = CancellationToken::new();
    let authority = runtime
        .block_on(RecordAuthority::open(
            &world.clone,
            path(&world.remote),
            NAMESPACE,
            work,
            GitCli::new(
                PathBuf::from("git"),
                String::new(),
                "FIDDLE_GITHUB_TOKEN",
                PATIENT,
            ),
            &cancel,
        ))
        .unwrap();
    let scope = RecordScope {
        capability: CapabilityId("worker.lifecycle"),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: &Allowed,
        cancel: &cancel,
    };
    match runtime
        .block_on(retain(&authority, &scope, None, &[output]))
        .unwrap()
    {
        Retention::Retained(_) => environment.object.to_string(),
        Retention::Conflict { .. } => panic!("the record moved under a single worker"),
    }
}

struct Allowed;

impl DeploymentPolicy for Allowed {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        DeploymentRule::Allow
    }
}

fn work_key() -> WorkKey {
    WorkKey::derive("fiddle", &INVOCATION.parse::<InvocationRef>().unwrap()).unwrap()
}

fn definition() -> DefinitionDigest {
    DefinitionDigest::derive(&DefinitionContract {
        step_kind: "implement".into(),
        input_schema: "brief.v1".into(),
        output_schema: "candidate.v1".into(),
        required_facts: vec![],
        minimum_authority: "Automatic".into(),
        acceptance: "the candidate answers the brief".into(),
    })
    .unwrap()
}

fn producer() -> ProducerDigest {
    ProducerDigest::derive(&ProducerProfile {
        model: "model".into(),
        reasoning: "medium".into(),
        prompt: "implement".into(),
        tools: vec![],
        guides: vec![],
        context_policy: "bounded".into(),
        feedback: "none".into(),
    })
    .unwrap()
}

fn still_alive(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&state.stdout).trim().to_string();
        let alive = !state.is_empty() && !state.starts_with('Z');
        if !alive || Instant::now() >= deadline {
            return alive;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn id(flag: &str) -> u32 {
    String::from_utf8(Command::new("id").arg(flag).output().unwrap().stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fiddle test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "fiddle test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_input(dir: &Path, args: &[&str], input: &[u8]) -> String {
    use std::io::Write;
    let mut child = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn path(at: &Path) -> &str {
    at.to_str().unwrap()
}
