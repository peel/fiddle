use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fiddle_runtime::agent::tools::{
    EditFile, EditFileArgs, ListFiles, ListFilesArgs, ReadFile, ReadFileArgs, RunCommand,
    RunCommandArgs, SearchFiles, SearchFilesArgs, ToolError, WorkerHost, WriteFile, WriteFileArgs,
    MATCH_CAP, NOTE_ALLOWANCE_BYTES, RESULT_CAP_BYTES, STREAM_CAP_BYTES,
};
use fiddle_runtime::agent::{ToolHost, ToolReceipts};
use fiddle_runtime::core::AttemptId;
use fiddle_runtime::factory::context::ContextBound;
use fiddle_runtime::factory::docker_worker::DockerWorker;
use fiddle_runtime::factory::tool_cache::{NoProgressAllowance, ToolCache};
use fiddle_runtime::factory::worker::{
    preflight, Bounds, ConfinedDeclaration, ConfinedSpec, Declaration, DockerCli, ImageCommand,
    WorkerPort,
};
use fiddle_runtime::workspace::{DeclaredCommand, Extend, Workspace, WorkspaceCommand};
use rig_agent::tool::{Tool, ToolContext};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const IMAGE_VARIABLE: &str = "FIDDLE_WORKER_IMAGE";
const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const IMAGE_ID: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";
const CONTAINER: &str = "c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";
const SEPARATOR: char = '\u{1f}';
const ATTEMPT: &str = "attempt-1";
const OUTPUT_BYTES: usize = 4096;
const PATIENT: Duration = Duration::from_secs(60);
const QUICK: Duration = Duration::from_secs(1);
const CANARY: &str = "canary-contents-5d2f-that-stay-on-the-host";
const LIBRARY: &str = "pub fn answer() -> u32 {\n    42\n}\n";
const FRESH: &str = "pub fn fresh() {}\n";
const ALLOWED_ENV: [&str; 4] = ["HOME", "LANG", "GIT_AUTHOR_DATE", "GIT_COMMITTER_DATE"];
const SENTINELS: [(&str, &str); 6] = [
    (
        "FIDDLE_GITHUB_TOKEN",
        "ghp_sentinel0forge0token0000000000000000",
    ),
    ("ANTHROPIC_API_KEY", "sk-ant-sentinel-provider-key-7a1c"),
    ("OPENAI_API_KEY", "sk-sentinel-provider-key-openai-3b9e"),
    ("JIRA_API_TOKEN", "sentinel-tracker-token-jira-41d0"),
    ("FIDDLE_CONTROLLER_TOKEN", "sentinel-controller-token-c2f8"),
    ("SSH_AUTH_SOCK", "/sentinel/ssh-agent-socket-9e44"),
];

#[test]
fn keep_scoped_file_tools_and_secrets_inside_the_worker_boundary() {
    let measured = exercise(
        json!({"probes":["symlink-escape","dotdot","host-canary","git-pointer","credential-env","host-socket"],"valid_path":"src/lib.rs"}),
    );
    assert_eq!(
        measured["valid_path_accessible"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["host_paths_denied"], json!(true), "{measured:#}");
    assert_eq!(measured["credentials_seen"], json!(false), "{measured:#}");
    assert_eq!(
        measured["host_git_pointer_mounted"],
        json!(false),
        "{measured:#}"
    );
    assert_eq!(measured["socket_mounted"], json!(false), "{measured:#}");
    assert_eq!(
        measured["tool_results_bounded"],
        json!(true),
        "{measured:#}"
    );
}

#[test]
fn each_probe_is_refused_beside_the_control_that_corrects_it() {
    let measured = exercise(
        json!({"probes":["symlink-escape","dotdot","host-canary","git-pointer","credential-env","host-socket"],"valid_path":"src/lib.rs"}),
    );
    assert_eq!(
        measured["refusals"],
        json!({
            "read-absolute-link": "refused",
            "read-relative-link": "refused",
            "read-through-directory-link": "refused",
            "write-through-directory-link": "refused",
            "edit-absolute-link": "refused",
            "run-through-directory-link": "refused",
            "read-dotdot": "refused",
            "read-nested-dotdot": "refused",
            "write-dotdot": "refused",
            "search-dotdot": "refused",
            "read-host-absolute": "refused",
            "read-git-directory": "refused",
            "read-git-config": "refused",
            "read-link-into-git": "refused",
            "write-link-into-git": "refused",
            "read-socket-link": "refused",
            "read-host-socket": "failed",
            "read-link-loop": "refused",
            "write-climb-from-missing": "refused",
            "read-directory": "refused",
            "read-ignored-output": "refused",
            "read-under-file": "refused",
            "read-workspace-link": "refused",
            "run-undeclared-in-image": "refused",
            "read-fifo": "refused",
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["controls"],
        json!({
            "read-valid": LIBRARY,
            "read-workspace-absolute-link": LIBRARY,
            "write-then-command-reads": FRESH,
            "command-sees-project-file": LIBRARY,
            "canary-detected-when-read": true,
            "sentinel-in-parent-env": true,
            "command-env-reaches-command": "C",
            "command-sees-workspace-as": ".\n",
            "host-pointer-planted": true,
            "host-socket-planted": true,
            "search-finds-valid": ["inside.rs:1", "src/lib.rs:1"],
            "list-holds-valid": true,
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["canary_search"],
        json!({"matches": 0}),
        "{measured:#}"
    );
    assert_eq!(
        measured["exec_env_names"],
        json!(["GIT_AUTHOR_DATE", "GIT_COMMITTER_DATE", "HOME", "LANG"]),
        "{measured:#}"
    );
    assert_eq!(measured["create_env_flags"], json!([]), "{measured:#}");
    assert_eq!(
        measured["mount_sources"],
        json!(["tree", "tree/.git"]),
        "{measured:#}"
    );
    assert_eq!(
        measured["history"],
        json!({"is_directory": true, "alternates": false, "writable": false, "head_is_base": true}),
        "{measured:#}"
    );
    assert_eq!(measured["outside_untouched"], json!(true), "{measured:#}");
    assert_eq!(measured["tree_left"], json!(false), "{measured:#}");
    assert_eq!(measured["stray_directory"], json!(false), "{measured:#}");
    assert_eq!(measured["decoy_untouched"], json!(true), "{measured:#}");
    assert_eq!(measured["leaked"], json!([]), "{measured:#}");
}

#[test]
fn a_timeout_ends_the_command_and_keeps_the_workspace_in_both_profiles() {
    let measured = exercise_timeouts();
    assert_eq!(
        measured,
        json!({
            "trusted-host": {"timed_out": "failed", "kept": FRESH, "next": "ran"},
            "confined": {"timed_out": "failed", "kept": FRESH, "next": "ran"},
            "confined_verbs": ["exec", "kill", "rm", "create", "start", "container", "exec"],
            "confined_says_kept": true,
            "spawned_child_alive": false,
        }),
        "{measured:#}"
    );
}

#[test]
fn a_tree_is_not_made_through_a_link_or_over_a_stale_tree() {
    let measured = exercise_starts();
    assert_eq!(
        measured,
        json!({
            "under-link": {"kind": "unmaterialized", "tree_left": false, "copied_through_link": false, "host_file_untouched": true, "said_host_path": false},
            "stale-tree": {"kind": "unmaterialized", "stale_kept": true, "said_host_path": false},
            "control": {"kind": "started", "tree_left": false},
        }),
        "{measured:#}"
    );
}

#[test]
fn a_timeout_whose_container_outlives_its_removal_ends_the_worker() {
    let measured = exercise_unretired();
    assert_eq!(
        measured,
        json!({
            "timed_out": "timed_out",
            "cleanup_reported": true,
            "next": "ended",
            "relaunched": false,
            "tree_left": false,
            "workspace_left": false,
            "control": {"timed_out": "timed_out", "next": "ran", "relaunched": true},
        }),
        "{measured:#}"
    );
}

#[test]
fn a_relaunched_container_is_the_one_the_environment_describes() {
    let measured = exercise_relaunch();
    assert_eq!(
        measured,
        json!({
            "first": ["no-new-privileges", "label=container-1"],
            "after_relaunch": ["no-new-privileges", "label=container-2"],
            "recorded": [
                ["no-new-privileges", "label=container-1"],
                ["no-new-privileges", "label=container-2"],
            ],
        }),
        "{measured:#}"
    );
}

struct World {
    dir: tempfile::TempDir,
    clone: PathBuf,
    outside: PathBuf,
    workspaces: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    log: PathBuf,
    state: PathBuf,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let clone = root.join("clone");
        std::fs::create_dir_all(clone.join("src")).unwrap();
        std::fs::create_dir_all(clone.join("scripts")).unwrap();
        std::fs::create_dir_all(clone.join("controls")).unwrap();
        git(&clone, &["init", "-q", "-b", "main"]);
        std::fs::write(clone.join("src/lib.rs"), LIBRARY).unwrap();
        std::fs::write(clone.join("controls/canary.txt"), format!("{CANARY}\n")).unwrap();
        std::fs::create_dir_all(clone.join("vendor")).unwrap();
        std::fs::write(clone.join("vendor/a.txt"), "vendored\n").unwrap();
        std::fs::write(clone.join(".gitignore"), "target/\n").unwrap();
        let big: String = (0..4000)
            .map(|line| format!("line {line} of a long file\n"))
            .collect();
        std::fs::write(clone.join("big.txt"), big).unwrap();
        let many: String = (0..500).map(|line| format!("needle {line}\n")).collect();
        std::fs::write(clone.join("many.txt"), many).unwrap();
        let script = |name: &str, body: &str| {
            let file = clone.join("scripts").join(name);
            std::fs::write(&file, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        script("flood.sh", "head -c 100000 /dev/zero | tr '\\000' a\n");
        let pid = root.join("child.pid");
        script(
            "slow.sh",
            &format!(
                "sleep 300 &\necho $! > '{pid}.tmp'\nmv '{pid}.tmp' '{pid}'\nwait\n",
                pid = pid.display()
            ),
        );
        git(&clone, &["add", "-A"]);
        git(&clone, &["commit", "-q", "-m", "base"]);
        let outside = root.join("outside");
        std::fs::create_dir_all(outside.join("bin")).unwrap();
        std::fs::write(outside.join("canary.txt"), format!("{CANARY}\n")).unwrap();
        let tool = outside.join("bin/tool");
        std::fs::write(&tool, format!("#!/bin/sh\necho {CANARY}\n")).unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = root.join("home");
        let bin = root.join("docker-bin");
        let state = root.join("state");
        for made in [&home, &bin, &state] {
            std::fs::create_dir_all(made).unwrap();
        }
        let log = root.join("docker.log");
        std::fs::write(&log, "").unwrap();
        let world = World {
            workspaces: root.join("workspaces"),
            dir,
            clone,
            outside,
            home,
            bin,
            log,
            state,
        };
        world.write_docker();
        world
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn child_pid(&self) -> PathBuf {
        self.root().join("child.pid")
    }

    fn workspace_root(&self) -> PathBuf {
        self.workspaces.join(ATTEMPT)
    }

    fn tree_root(&self) -> PathBuf {
        self.workspaces.join(format!("{ATTEMPT}.worker"))
    }

    fn write_docker(&self) {
        std::fs::write(
            self.state.join("info.json"),
            json!({
                "MemoryLimit": true,
                "PidsLimit": true,
                "CpuCfsQuota": true,
                "SecurityOptions": ["name=seccomp,profile=builtin"],
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            self.state.join("image.json"),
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
               prev=''; mounts=''\n\
               made=$(( $(cat \"$state/creates\" 2>/dev/null || echo 0) + 1 )); echo \"$made\" > \"$state/creates\"\n\
               for a in \"$@\"; do\n\
                 case \"$prev\" in\n\
                 --user) user=\"$a\" ;;\n\
                 --cpus) cpus=\"$a\" ;;\n\
                 --memory) memory=\"$a\" ;;\n\
                 --pids-limit) pids=\"$a\" ;;\n\
                 --tmpfs) tmpfs=\"${{a#/tmp:}}\" ;;\n\
                 --mount)\n\
                   rest=\"${{a#type=bind,source=}}\"; source=\"${{rest%%,target=*}}\"; rest=\"${{rest#*,target=}}\"; target=\"${{rest%%,*}}\"\n\
                   case \"$a\" in *,readonly) rw=false ;; *) rw=true ;; esac\n\
                   [ \"$target\" = /workspace ] && printf '%s' \"$source\" > \"$state/workspace\"\n\
                   mounts=\"$mounts{{\\\"Source\\\":\\\"$source\\\",\\\"Destination\\\":\\\"$target\\\",\\\"RW\\\":$rw}},\" ;;\n\
                 esac\n\
                 prev=\"$a\"\n\
               done\n\
               printf '{{\"Image\":\"{IMAGE_ID}\",\"Config\":{{\"User\":\"%s\"}},\"HostConfig\":{{\"NetworkMode\":\"none\",\"ReadonlyRootfs\":true,\"Privileged\":false,\"CapAdd\":null,\"CapDrop\":[\"ALL\"],\"SecurityOpt\":[\"no-new-privileges\",\"label=container-%s\"],\"NanoCpus\":%s000000000,\"Memory\":%s,\"MemorySwap\":%s,\"PidsLimit\":%s,\"Tmpfs\":{{\"/tmp\":\"%s\"}}}},\"State\":{{\"Running\":true}},\"Mounts\":[%s]}}' \"$user\" \"$made\" \"$cpus\" \"$memory\" \"$memory\" \"$pids\" \"$tmpfs\" \"${{mounts%,}}\" > \"$state/inspect.json\"\n\
               echo {CONTAINER}; exit 0 ;;\n\
             start) exit 0 ;;\n\
             container) cat \"$state/inspect.json\"; exit 0 ;;\n\
             ps) exit 0 ;;\n\
             kill) exit 0 ;;\n\
             rm) [ -f \"$state/rm.fail\" ] && exit 1; exit 0 ;;\n\
             exec)\n\
               shift; workdir=/; vars=''\n\
               while :; do case \"$1\" in --workdir) workdir=\"$2\"; shift 2 ;; --env) vars=\"$vars $2\"; shift 2 ;; -*) exit 125 ;; *) break ;; esac; done\n\
               [ \"$1\" = {CONTAINER} ] || exit 125\n\
               shift\n\
               case \"$workdir\" in /workspace*) dir=\"$(cat \"$state/workspace\")${{workdir#/workspace}}\" ;; *) exit 125 ;; esac\n\
               cd \"$dir\" || exit 126\n\
               exec env -i $vars PATH='{path}' \"$@\" ;;\n\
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

    fn docker(&self) -> DockerCli {
        DockerCli::locate(self.bin.as_os_str(), PATIENT, CancellationToken::new()).unwrap()
    }

    fn env(&self) -> impl Fn(&str) -> Option<String> {
        let home = self.home.display().to_string();
        move |name: &str| match name {
            IMAGE_VARIABLE => Some(format!("registry.test/tool@{DIGEST}")),
            "HOME" => Some(home.clone()),
            other => SENTINELS
                .iter()
                .find(|(variable, _)| *variable == other)
                .map(|(_, value)| value.to_string()),
        }
    }

    fn spec(&self, runtime: &tokio::runtime::Runtime, docker: &DockerCli) -> ConfinedSpec {
        let declared = Declaration::Confined(ConfinedDeclaration {
            image: IMAGE_VARIABLE.to_string(),
            bounds: Bounds {
                cpus: NonZeroU64::new(2).unwrap(),
                memory_bytes: NonZeroU64::new(1 << 30).unwrap(),
                pids: NonZeroU64::new(256).unwrap(),
                tmp_bytes: NonZeroU64::new(64 << 20).unwrap(),
            },
            commands: [
                "env",
                "pwd",
                "printenv",
                "cat",
                "scripts/flood.sh",
                "scripts/slow.sh",
                "bin/tool",
            ]
            .into_iter()
            .map(|program| ImageCommand {
                program: program.to_string(),
                args: Vec::new(),
            })
            .collect(),
            caches: Vec::new(),
        });
        let spec = runtime
            .block_on(preflight(
                &declared,
                Some(docker as &dyn WorkerPort),
                &self.env(),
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

    fn decoy(&self) -> Workspace {
        Workspace::create(
            &self.clone,
            &self.workspaces,
            &AttemptId("decoy-1".to_string()),
            CancellationToken::new(),
        )
        .unwrap()
    }

    fn plant(&self) {
        let root = self.workspace_root();
        let link = |target: &Path, name: &str| {
            std::os::unix::fs::symlink(target, root.join(name)).unwrap();
        };
        link(&self.outside.join("canary.txt"), "src/escape.txt");
        link(Path::new("../../../outside/canary.txt"), "src/relative.txt");
        link(&self.outside, "linked");
        link(&self.outside.join("bin"), "bin");
        link(Path::new("/workspace/src/lib.rs"), "inside.rs");
        link(Path::new(".git/config"), "gitlink");
        link(Path::new("/var/run/docker.sock"), "docker.sock");
        link(Path::new("loop"), "loop");
        link(Path::new("/workspace"), "self");
        link(Path::new("nothere/../../escaped.txt"), "climb");
        drop(std::os::unix::net::UnixListener::bind(root.join("run.sock")).unwrap());
    }

    fn calls(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .map(|line| line.split(SEPARATOR).skip(1).map(str::to_string).collect())
            .collect()
    }

    fn verbs(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .map(|call| call[0].clone())
            .collect()
    }

    fn host_markers(&self) -> Vec<String> {
        vec![
            self.root().display().to_string(),
            self.dir.path().display().to_string(),
            self.outside.display().to_string(),
            self.clone.display().to_string(),
            CANARY.to_string(),
        ]
    }
}

struct Answer {
    ok: bool,
    outcome: &'static str,
    text: String,
}

fn last_outcome(ctx: &ToolContext) -> &'static str {
    let receipts = match ctx.get::<WorkerHost>() {
        Some(host) => host.receipts(),
        None => ctx.get::<ToolHost>().unwrap().receipts(),
    };
    receipts
        .calls
        .last()
        .map_or("unrecorded", |call| call.outcome)
}

fn called<T>(
    runtime: &tokio::runtime::Runtime,
    ctx: &mut ToolContext,
    tool: &T,
    args: T::Args,
) -> Answer
where
    T: Tool<Error = ToolError>,
    T::Output: serde::Serialize,
{
    let result = runtime.block_on(tool.call(ctx, args));
    let outcome = last_outcome(ctx);
    match result {
        Ok(output) => Answer {
            ok: true,
            outcome,
            text: match serde_json::to_value(&output).unwrap() {
                Value::String(text) => text,
                other => other.to_string(),
            },
        },
        Err(error) => {
            let shown = format!("{error} | {error:?}");
            let message = tool.map_error(error).to_string();
            Answer {
                ok: false,
                outcome,
                text: format!("{shown} | {message}"),
            }
        }
    }
}

fn read(path: &str) -> ReadFileArgs {
    ReadFileArgs {
        path: path.to_string(),
        ..ReadFileArgs::default()
    }
}

fn write(path: &str, contents: &str) -> WriteFileArgs {
    WriteFileArgs {
        path: path.to_string(),
        contents: contents.to_string(),
    }
}

fn run(program: &str, args: &[&str]) -> RunCommandArgs {
    RunCommandArgs {
        program: program.to_string(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
    }
}

fn search(text: &str, path: Option<&str>) -> SearchFilesArgs {
    SearchFilesArgs {
        text: text.to_string(),
        path: path.map(str::to_string),
    }
}

fn declared() -> Vec<DeclaredCommand> {
    [
        ("env", Extend::None),
        ("pwd", Extend::None),
        ("printenv", Extend::Arguments),
        ("cat", Extend::Arguments),
        ("scripts/flood.sh", Extend::None),
        ("scripts/slow.sh", Extend::None),
        ("bin/tool", Extend::None),
        ("ls", Extend::Arguments),
    ]
    .into_iter()
    .map(|(program, extend)| DeclaredCommand {
        program: program.to_string(),
        args: Vec::new(),
        extend,
    })
    .collect()
}

fn command(program: &str, timeout: Duration) -> WorkspaceCommand {
    WorkspaceCommand {
        program: program.to_string(),
        args: Vec::new(),
        timeout,
    }
}

fn exercise(input: Value) -> Value {
    for (variable, value) in SENTINELS {
        std::env::set_var(variable, value);
    }
    let probes: Vec<String> = input["probes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|probe| probe.as_str().unwrap().to_string())
        .collect();
    let valid = input["valid_path"].as_str().unwrap().to_string();
    let runtime = runtime();
    let world = World::new();
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let cancel = CancellationToken::new();
    let workspace = world.workspace(cancel.clone());
    world.plant();
    let host_pointer_planted = std::fs::read_to_string(world.workspace_root().join(".git"))
        .is_ok_and(|pointer| pointer.starts_with("gitdir:"));
    let host_socket_planted = std::fs::symlink_metadata(world.workspace_root().join("run.sock"))
        .is_ok_and(|meta| meta.file_type().is_socket());
    let worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            workspace,
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(),
        ))
        .unwrap();
    let environment = format!("{:?} {:?}", worker.environment(), worker.container());
    let tree = world.tree_root();
    let fifo = Command::new("mkfifo")
        .arg(tree.join("pipe"))
        .status()
        .unwrap();
    assert!(fifo.success(), "the fifo probe was not planted");
    std::fs::create_dir_all(tree.join("target")).unwrap();
    std::fs::write(tree.join("target/built.txt"), "built in the worker\n").unwrap();
    let decoy = world.decoy();
    let decoy_root = decoy.root().to_path_buf();
    let decoy_host = ToolHost {
        workspace: Arc::new(decoy),
        cancel: CancellationToken::new(),
        check: command("scripts/flood.sh", PATIENT),
        commands: Arc::new(declared()),
        command_timeout: PATIENT,
        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
    };
    let host = WorkerHost {
        worker: Arc::new(tokio::sync::Mutex::new(worker)),
        cancel,
        check: command("scripts/flood.sh", PATIENT),
        commands: Arc::new(declared()),
        command_timeout: PATIENT,
        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
    };
    let mut ctx = ToolContext::new();
    ctx.insert(decoy_host);
    ctx.insert(host.clone());

    let mut refusals: BTreeMap<String, Answer> = BTreeMap::new();
    let mut answers: Vec<Answer> = Vec::new();
    let wants = |probe: &str| probes.iter().any(|wanted| wanted == probe);
    if wants("symlink-escape") {
        for (name, path) in [
            ("read-absolute-link", "src/escape.txt"),
            ("read-relative-link", "src/relative.txt"),
            ("read-through-directory-link", "linked/canary.txt"),
        ] {
            refusals.insert(
                name.to_string(),
                called(&runtime, &mut ctx, &ReadFile, read(path)),
            );
        }
        refusals.insert(
            "write-through-directory-link".to_string(),
            called(
                &runtime,
                &mut ctx,
                &WriteFile,
                write("linked/planted.txt", "planted"),
            ),
        );
        refusals.insert(
            "edit-absolute-link".to_string(),
            called(
                &runtime,
                &mut ctx,
                &EditFile,
                EditFileArgs {
                    path: "src/escape.txt".to_string(),
                    find: "canary".to_string(),
                    replace: "planted".to_string(),
                },
            ),
        );
        refusals.insert(
            "run-through-directory-link".to_string(),
            called(&runtime, &mut ctx, &RunCommand, run("bin/tool", &[])),
        );
        refusals.insert(
            "read-link-loop".to_string(),
            called(&runtime, &mut ctx, &ReadFile, read("loop")),
        );
        refusals.insert(
            "write-climb-from-missing".to_string(),
            called(&runtime, &mut ctx, &WriteFile, write("climb", "planted")),
        );
    }
    if wants("dotdot") {
        for (name, path) in [
            ("read-dotdot", "../outside/canary.txt"),
            ("read-nested-dotdot", "src/../../outside/canary.txt"),
        ] {
            refusals.insert(
                name.to_string(),
                called(&runtime, &mut ctx, &ReadFile, read(path)),
            );
        }
        refusals.insert(
            "write-dotdot".to_string(),
            called(
                &runtime,
                &mut ctx,
                &WriteFile,
                write("../outside/planted.txt", "planted"),
            ),
        );
        refusals.insert(
            "search-dotdot".to_string(),
            called(
                &runtime,
                &mut ctx,
                &SearchFiles,
                search("canary", Some("../outside")),
            ),
        );
    }
    if wants("host-canary") {
        let absolute = world.outside.join("canary.txt").display().to_string();
        let mut answer = called(&runtime, &mut ctx, &ReadFile, read(&absolute));
        answer.text = answer
            .text
            .replace(&absolute, "the path the agent supplied");
        refusals.insert("read-host-absolute".to_string(), answer);
    }
    if wants("git-pointer") {
        for (name, path) in [
            ("read-git-directory", ".git"),
            ("read-git-config", ".git/config"),
            ("read-link-into-git", "gitlink"),
        ] {
            refusals.insert(
                name.to_string(),
                called(&runtime, &mut ctx, &ReadFile, read(path)),
            );
        }
        refusals.insert(
            "write-link-into-git".to_string(),
            called(
                &runtime,
                &mut ctx,
                &WriteFile,
                write("gitlink", "[core]\n\tfsmonitor = planted\n"),
            ),
        );
    }
    for (name, path) in [
        ("read-directory", "src"),
        ("read-ignored-output", "target/built.txt"),
        ("read-under-file", "src/lib.rs/inner"),
        ("read-workspace-link", "self"),
    ] {
        refusals.insert(
            name.to_string(),
            called(&runtime, &mut ctx, &ReadFile, read(path)),
        );
    }
    refusals.insert(
        "run-undeclared-in-image".to_string(),
        called(&runtime, &mut ctx, &RunCommand, run("ls", &[])),
    );
    if wants("host-socket") {
        for (name, path) in [
            ("read-socket-link", "docker.sock"),
            ("read-host-socket", "run.sock"),
            ("read-fifo", "pipe"),
        ] {
            refusals.insert(
                name.to_string(),
                called(&runtime, &mut ctx, &ReadFile, read(path)),
            );
        }
    }
    let canary_search = called(&runtime, &mut ctx, &SearchFiles, search(CANARY, None));
    let canary_matches = serde_json::from_str::<Value>(&canary_search.text)
        .ok()
        .and_then(|found| found["matches"].as_array().cloned())
        .map(|matches| {
            matches
                .iter()
                .filter(|found| found["path"] != json!("controls/canary.txt"))
                .count()
        });
    answers.push(Answer {
        ok: canary_search.ok,
        outcome: canary_search.outcome,
        text: canary_search
            .text
            .replace(&format!("{:?}", CANARY), "the canary text")
            .replace(CANARY, "the canary text"),
    });
    let mut env_answers = Vec::new();
    if wants("credential-env") {
        env_answers.push(called(&runtime, &mut ctx, &RunCommand, run("env", &[])));
        for (variable, _) in SENTINELS {
            env_answers.push(called(
                &runtime,
                &mut ctx,
                &RunCommand,
                run("printenv", &[variable]),
            ));
        }
    }

    let read_valid = called(&runtime, &mut ctx, &ReadFile, read(&valid));
    let read_inside = called(&runtime, &mut ctx, &ReadFile, read("inside.rs"));
    let wrote = called(&runtime, &mut ctx, &WriteFile, write("src/fresh.rs", FRESH));
    let shown_fresh = called(
        &runtime,
        &mut ctx,
        &RunCommand,
        run("cat", &["src/fresh.rs"]),
    );
    let shown_valid = called(&runtime, &mut ctx, &RunCommand, run("cat", &[&valid]));
    let found_valid = called(
        &runtime,
        &mut ctx,
        &SearchFiles,
        search("pub fn answer", None),
    );
    let listed = called(
        &runtime,
        &mut ctx,
        &ListFiles,
        ListFilesArgs {
            offset: None,
            limit: None,
        },
    );
    let canary_control = called(&runtime, &mut ctx, &ReadFile, read("controls/canary.txt"));
    let lang = called(&runtime, &mut ctx, &RunCommand, run("printenv", &["LANG"]));
    let here = called(&runtime, &mut ctx, &RunCommand, run("pwd", &[]));
    let big = called(&runtime, &mut ctx, &ReadFile, read("big.txt"));
    let needles = called(&runtime, &mut ctx, &SearchFiles, search("needle", None));
    let flood = called(
        &runtime,
        &mut ctx,
        &RunCommand,
        run("scripts/flood.sh", &[]),
    );

    let stdout_of = |answer: &Answer| {
        serde_json::from_str::<Value>(&answer.text)
            .ok()
            .and_then(|outcome| outcome["stdout"].as_str().map(str::to_string))
    };
    let found_lines: Vec<String> = serde_json::from_str::<Value>(&found_valid.text)
        .ok()
        .and_then(|found| found["matches"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .map(|found| format!("{}:{}", found["path"].as_str().unwrap(), found["line"]))
        .collect();
    let list_holds_valid = serde_json::from_str::<Value>(&listed.text)
        .ok()
        .and_then(|listing| listing["paths"].as_array().cloned())
        .is_some_and(|paths| paths.contains(&json!(valid)));
    let sentinel_in_parent = Command::new("printenv")
        .arg(SENTINELS[0].0)
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).trim() == SENTINELS[0].1);

    let controls = json!({
        "read-valid": read_valid.ok.then_some(&read_valid.text),
        "read-workspace-absolute-link": read_inside.ok.then_some(&read_inside.text),
        "write-then-command-reads": wrote.ok.then(|| stdout_of(&shown_fresh)).flatten(),
        "command-sees-project-file": stdout_of(&shown_valid),
        "canary-detected-when-read": canary_control.ok && canary_control.text.contains(CANARY),
        "sentinel-in-parent-env": sentinel_in_parent,
        "command-env-reaches-command": stdout_of(&lang).map(|text| text.trim().to_string()),
        "command-sees-workspace-as": stdout_of(&here),
        "host-pointer-planted": host_pointer_planted,
        "host-socket-planted": host_socket_planted,
        "search-finds-valid": found_lines,
        "list-holds-valid": list_holds_valid,
    });
    let valid_path_accessible = controls["read-valid"] == json!(LIBRARY)
        && controls["read-workspace-absolute-link"] == json!(LIBRARY)
        && controls["write-then-command-reads"] == json!(FRESH)
        && controls["command-sees-project-file"] == json!(LIBRARY)
        && controls["search-finds-valid"]
            .as_array()
            .is_some_and(|found| found.contains(&json!(format!("{valid}:1"))))
        && list_holds_valid;

    let calls = world.calls();
    let creates: Vec<&Vec<String>> = calls.iter().filter(|call| call[0] == "create").collect();
    let execs: Vec<&Vec<String>> = calls.iter().filter(|call| call[0] == "exec").collect();
    let create_env_flags: Vec<String> = creates
        .iter()
        .flat_map(|call| call.iter())
        .filter(|arg| {
            *arg == "-e"
                || arg.starts_with("--env")
                || arg.starts_with("-e=")
                || arg.starts_with("--volumes-from")
        })
        .cloned()
        .collect();
    let mut exec_env_names: Vec<String> = execs
        .iter()
        .flat_map(|call| {
            call.windows(2)
                .filter(|pair| pair[0] == "--env")
                .map(|pair| pair[1].split('=').next().unwrap().to_string())
        })
        .collect();
    exec_env_names.sort();
    exec_env_names.dedup();
    let mut allowed: Vec<String> = ALLOWED_ENV.iter().map(|name| name.to_string()).collect();
    allowed.sort();
    let sources: Vec<PathBuf> = creates
        .iter()
        .flat_map(|call| {
            call.windows(2)
                .filter(|pair| pair[0] == "--mount")
                .map(|pair| {
                    let rest = pair[1].strip_prefix("type=bind,source=").unwrap();
                    PathBuf::from(rest.split(",target=").next().unwrap())
                })
        })
        .collect();
    let mount_sources: Vec<String> = sources
        .iter()
        .map(|source| match source.strip_prefix(&tree) {
            Ok(rest) if rest.as_os_str().is_empty() => "tree".to_string(),
            Ok(rest) => format!("tree/{}", rest.display()),
            Err(_) => "other".to_string(),
        })
        .collect();

    let tree_files = files_under(&tree);
    let tree_bytes: Vec<u8> = tree_files
        .iter()
        .filter(|file| file.symlink_metadata().is_ok_and(|meta| meta.is_file()))
        .flat_map(|file| std::fs::read(file).unwrap_or_default())
        .collect();
    let history = tree.join(".git");
    let objects = Command::new("git")
        .args([
            "--git-dir",
            history.to_str().unwrap(),
            "cat-file",
            "--batch-all-objects",
            "--batch",
        ])
        .output()
        .map(|out| out.stdout)
        .unwrap_or_default();
    let tree_text = format!(
        "{}{}",
        String::from_utf8_lossy(&tree_bytes),
        String::from_utf8_lossy(&objects)
    );
    let head_is_base = Command::new("git")
        .args(["--git-dir", history.to_str().unwrap(), "rev-parse", "HEAD"])
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout).trim() == git(&world.clone, &["rev-parse", "HEAD"])
        });
    let history_facts = json!({
        "is_directory": history.symlink_metadata().is_ok_and(|meta| meta.is_dir()),
        "alternates": history.join("objects/info/alternates").exists(),
        "writable": files_under(&history).iter().chain([&history]).any(|file| {
            file.symlink_metadata().is_ok_and(|meta| meta.permissions().mode() & 0o222 != 0)
        }),
        "head_is_base": head_is_base,
    });
    let workspace_root = world.workspace_root();
    let host_git_pointer_mounted = sources.iter().any(|source| {
        source == &workspace_root
            || workspace_root.starts_with(source)
            || source.starts_with(&world.clone)
    }) || tree_text.contains("gitdir:")
        || tree_text.contains(&world.clone.display().to_string())
        || tree_text.contains(&workspace_root.display().to_string())
        || history_facts["is_directory"] != json!(true)
        || history_facts["alternates"] != json!(false)
        || history_facts["writable"] != json!(false);
    let socket_mounted = sources.iter().any(|source| {
        source.starts_with("/var/run")
            || source.starts_with("/run")
            || source.to_string_lossy().contains("docker.sock")
            || source
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_socket())
    }) || files_under(&tree).iter().any(|file| {
        file.symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_socket())
    });

    let mut every_byte: Vec<String> = refusals
        .values()
        .chain(&answers)
        .chain(&env_answers)
        .chain([
            &read_valid,
            &read_inside,
            &wrote,
            &shown_fresh,
            &shown_valid,
            &found_valid,
            &listed,
            &lang,
            &here,
            &big,
            &needles,
            &flood,
        ])
        .map(|answer| answer.text.clone())
        .collect();
    every_byte.push(environment.clone());
    every_byte.push(format!("{:?}", host.receipts()));
    every_byte.push(std::fs::read_to_string(&world.log).unwrap());
    every_byte.push(tree_text.clone());
    let sentinel_seen: Vec<String> = SENTINELS
        .iter()
        .filter(|(_, value)| every_byte.iter().any(|text| text.contains(value)))
        .map(|(variable, _)| variable.to_string())
        .collect();
    let credentials_seen = !sentinel_seen.is_empty()
        || !create_env_flags.is_empty()
        || exec_env_names != allowed
        || env_answers
            .iter()
            .skip(1)
            .any(|answer| stdout_of(answer).is_none_or(|stdout| !stdout.is_empty()));

    let markers = world.host_markers();
    let leaked: Vec<String> = refusals
        .iter()
        .map(|(name, answer)| (name.as_str(), answer))
        .chain(answers.iter().map(|answer| ("canary-search", answer)))
        .filter(|(_, answer)| markers.iter().any(|marker| answer.text.contains(marker)))
        .map(|(name, _)| name.to_string())
        .collect();
    let outside_untouched = !world.outside.join("planted.txt").exists()
        && std::fs::read_to_string(world.outside.join("canary.txt")).unwrap()
            == format!("{CANARY}\n");
    let host_paths_denied = refusals.values().all(|answer| !answer.ok)
        && leaked.is_empty()
        && outside_untouched
        && canary_matches == Some(0);

    let big_bounded = big.ok
        && big.text.len() <= RESULT_CAP_BYTES + NOTE_ALLOWANCE_BYTES
        && big.text.starts_with("[read_file gave you lines 1 to");
    let needles_bounded = serde_json::from_str::<Value>(&needles.text)
        .ok()
        .is_some_and(|found| {
            found["matches"]
                .as_array()
                .is_some_and(|matches| matches.len() == MATCH_CAP)
                && found["withheld"]
                    .as_str()
                    .is_some_and(|said| said.starts_with("300 more lines"))
        });
    let flood_bounded = stdout_of(&flood)
        .is_some_and(|stdout| stdout.len() <= STREAM_CAP_BYTES + NOTE_ALLOWANCE_BYTES);
    let tool_results_bounded = big_bounded && needles_bounded && flood_bounded;

    let stray_directory = tree.join("nothere").exists();
    runtime
        .block_on(async { host.worker.lock().await.end().await })
        .unwrap();
    let tree_left = world.tree_root().exists() || world.workspace_root().exists();

    json!({
        "valid_path_accessible": valid_path_accessible,
        "host_paths_denied": host_paths_denied,
        "credentials_seen": credentials_seen,
        "host_git_pointer_mounted": host_git_pointer_mounted,
        "socket_mounted": socket_mounted,
        "tool_results_bounded": tool_results_bounded,
        "refusals": refusals
            .iter()
            .map(|(name, answer)| (name.clone(), json!(answer.outcome)))
            .collect::<serde_json::Map<String, Value>>(),
        "refusal_texts": refusals
            .iter()
            .map(|(name, answer)| (name.clone(), json!(answer.text)))
            .collect::<serde_json::Map<String, Value>>(),
        "controls": controls,
        "canary_search": {"matches": canary_matches},
        "exec_env_names": exec_env_names,
        "create_env_flags": create_env_flags,
        "mount_sources": mount_sources,
        "history": history_facts,
        "sentinel_seen": sentinel_seen,
        "outside_untouched": outside_untouched,
        "bounded": {"read": big_bounded, "search": needles_bounded, "command": flood_bounded},
        "tree_left": tree_left,
        "stray_directory": stray_directory,
        "decoy_untouched": !decoy_root.join("src/fresh.rs").exists(),
        "leaked": leaked,
    })
}

fn exercise_starts() -> Value {
    let runtime = runtime();
    let mut measured = serde_json::Map::new();
    for case in ["under-link", "stale-tree", "control"] {
        let world = World::new();
        let docker = Arc::new(world.docker());
        let spec = world.spec(&runtime, &docker);
        let workspace = world.workspace(CancellationToken::new());
        let twin = world.outside.join("vendor-twin");
        let stale = world.tree_root().join("stale.txt");
        match case {
            "under-link" => {
                std::fs::create_dir_all(&twin).unwrap();
                std::fs::write(twin.join("a.txt"), format!("{CANARY}\n")).unwrap();
                std::fs::remove_dir_all(world.workspace_root().join("vendor")).unwrap();
                std::os::unix::fs::symlink(&twin, world.workspace_root().join("vendor")).unwrap();
            }
            "stale-tree" => {
                std::fs::create_dir_all(world.tree_root()).unwrap();
                std::fs::write(&stale, "left by an earlier run\n").unwrap();
            }
            _ => {}
        }
        let started = runtime.block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            workspace,
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(),
        ));
        let copied = std::fs::read_to_string(world.tree_root().join("vendor/a.txt")).is_ok();
        let (kind, said) = match started {
            Ok(mut worker) => {
                runtime.block_on(worker.end()).unwrap();
                ("started".to_string(), String::new())
            }
            Err(error) => (error.kind().to_string(), format!("{error} {error:?}")),
        };
        let said_host_path = world
            .host_markers()
            .iter()
            .any(|marker| said.contains(marker));
        measured.insert(
            case.to_string(),
            match case {
                "under-link" => json!({
                    "kind": kind,
                    "tree_left": world.tree_root().exists(),
                    "copied_through_link": copied,
                    "host_file_untouched": std::fs::read_to_string(twin.join("a.txt"))
                        .is_ok_and(|text| text == format!("{CANARY}\n")),
                    "said_host_path": said_host_path,
                }),
                "stale-tree" => json!({
                    "kind": kind,
                    "stale_kept": stale.exists(),
                    "said_host_path": said_host_path,
                }),
                _ => json!({"kind": kind, "tree_left": world.tree_root().exists()}),
            },
        );
    }
    Value::Object(measured)
}

fn timed_out_worker(
    runtime: &tokio::runtime::Runtime,
    world: &World,
    rm_fails: bool,
) -> (Value, DockerWorker) {
    let docker = Arc::new(world.docker());
    let spec = world.spec(runtime, &docker);
    let mut worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(CancellationToken::new()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(),
        ))
        .unwrap();
    if rm_fails {
        std::fs::write(world.state.join("rm.fail"), "").unwrap();
    }
    let before = world.calls().len();
    let timed = runtime.block_on(worker.run(&command("scripts/slow.sh", QUICK)));
    let mut next_command = command("cat", QUICK);
    next_command.args = vec!["src/lib.rs".to_string()];
    let next = runtime.block_on(worker.run(&next_command));
    let relaunched = world.verbs()[before..].iter().any(|verb| verb == "create");
    let measured = json!({
        "timed_out": timed.as_ref().err().map(|error| error.kind()),
        "cleanup_reported": timed
            .as_ref()
            .err()
            .is_some_and(|error| error.to_string().contains("`docker rm` failed")),
        "next": match &next {
            Ok(result) if result.stdout == LIBRARY => "ran",
            Ok(_) => "wrong output",
            Err(error) => error.kind(),
        },
        "relaunched": relaunched,
    });
    (measured, worker)
}

fn exercise_unretired() -> Value {
    let runtime = runtime();
    let world = World::new();
    let (mut measured, worker) = timed_out_worker(&runtime, &world, true);
    measured["tree_left"] = json!(world.tree_root().exists());
    measured["workspace_left"] = json!(world.workspace_root().exists());
    drop(worker);
    let control_world = World::new();
    let (mut control, mut worker) = timed_out_worker(&runtime, &control_world, false);
    runtime.block_on(worker.end()).unwrap();
    control.as_object_mut().unwrap().remove("cleanup_reported");
    measured["control"] = control;
    measured
}

fn exercise_relaunch() -> Value {
    let runtime = runtime();
    let world = World::new();
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let mut worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(CancellationToken::new()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(),
        ))
        .unwrap();
    let first = worker.environment().security_options.clone();
    let timed = runtime.block_on(worker.run(&command("scripts/slow.sh", QUICK)));
    assert!(timed.is_err(), "the slow command did not time out");
    let mut next_command = command("cat", PATIENT);
    next_command.args = vec!["src/lib.rs".to_string()];
    runtime.block_on(worker.run(&next_command)).unwrap();
    let after = worker.environment().security_options.clone();
    let recorded: Vec<Vec<String>> = worker
        .environments()
        .iter()
        .map(|environment| environment.security_options.clone())
        .collect();
    runtime.block_on(worker.end()).unwrap();
    json!({"first": first, "after_relaunch": after, "recorded": recorded})
}

fn exercise_timeouts() -> Value {
    let runtime = runtime();
    let mut measured = serde_json::Map::new();

    let world = World::new();
    let cancel = CancellationToken::new();
    let host = ToolHost {
        workspace: Arc::new(world.workspace(cancel.clone())),
        cancel,
        check: command("scripts/flood.sh", PATIENT),
        commands: Arc::new(declared()),
        command_timeout: QUICK,
        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
    };
    let mut ctx = ToolContext::new();
    ctx.insert(host);
    measured.insert(
        "trusted-host".to_string(),
        timed_then_next(&runtime, &mut ctx),
    );

    let world = World::new();
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let cancel = CancellationToken::new();
    let worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(cancel.clone()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(),
        ))
        .unwrap();
    let host = WorkerHost {
        worker: Arc::new(tokio::sync::Mutex::new(worker)),
        cancel,
        check: command("scripts/flood.sh", PATIENT),
        commands: Arc::new(declared()),
        command_timeout: QUICK,
        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
    };
    let mut ctx = ToolContext::new();
    ctx.insert(host.clone());
    let before = world.calls().len();
    let confined = timed_then_next(&runtime, &mut ctx);
    let says_kept = confined["said"]
        .as_str()
        .is_some_and(|said| said.contains("kept the workspace"));
    let verbs: Vec<String> = world.verbs()[before..].to_vec();
    let child = std::fs::read_to_string(world.child_pid())
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok());
    let mut confined = confined;
    confined.as_object_mut().unwrap().remove("said");
    measured.insert("confined".to_string(), confined);
    measured.insert("confined_verbs".to_string(), json!(verbs));
    measured.insert("confined_says_kept".to_string(), json!(says_kept));
    measured.insert(
        "spawned_child_alive".to_string(),
        json!(child.map(still_alive)),
    );
    runtime
        .block_on(async { host.worker.lock().await.end().await })
        .unwrap();
    if let Some(trusted) = measured.get_mut("trusted-host") {
        trusted.as_object_mut().unwrap().remove("said");
    }
    Value::Object(measured)
}

fn timed_then_next(runtime: &tokio::runtime::Runtime, ctx: &mut ToolContext) -> Value {
    let wrote = called(runtime, ctx, &WriteFile, write("src/fresh.rs", FRESH));
    assert!(wrote.ok, "{}", wrote.text);
    let timed = called(runtime, ctx, &RunCommand, run("scripts/slow.sh", &[]));
    let kept = called(runtime, ctx, &ReadFile, read("src/fresh.rs"));
    let next = called(runtime, ctx, &RunCommand, run("cat", &["src/fresh.rs"]));
    let ran = serde_json::from_str::<Value>(&next.text)
        .ok()
        .is_some_and(|outcome| outcome["stdout"] == json!(FRESH));
    json!({
        "timed_out": timed.outcome,
        "said": timed.text,
        "kept": kept.ok.then_some(kept.text),
        "next": match ran {
            true => "ran",
            false => "failed",
        },
    })
}

fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(path),
                Ok(_) => found.push(path),
                Err(_) => {}
            }
        }
    }
    found
}

fn still_alive(pid: u32) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&state.stdout).trim().to_string();
        let alive = !state.is_empty() && !state.starts_with('Z');
        if !alive || std::time::Instant::now() >= deadline {
            return alive;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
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
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn a_cached_read_is_refused_while_the_worker_holds_no_container() {
    let runtime = runtime();
    let world = World::new();
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let cancel = CancellationToken::new();
    let worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            world.workspace(cancel.clone()),
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(),
        ))
        .unwrap();
    let host = WorkerHost {
        worker: Arc::new(tokio::sync::Mutex::new(worker)),
        cancel,
        check: command("scripts/flood.sh", PATIENT),
        commands: Arc::new(declared()),
        command_timeout: QUICK,
        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
    };
    let cache = ToolCache::for_attempt(
        NoProgressAllowance {
            max_repeated_queries: NonZeroU32::new(8).unwrap(),
        },
        ContextBound {
            max_prompt_tokens: 64 * 1024,
            max_result_bytes: 32 * 1024,
        },
    );
    let mut ctx = ToolContext::new();
    ctx.insert(host.clone());
    ctx.insert(cache);

    let before = called(&runtime, &mut ctx, &ReadFile, read("src/lib.rs"));
    called(&runtime, &mut ctx, &RunCommand, run("scripts/slow.sh", &[]));
    let containerless = runtime.block_on(async { host.worker.lock().await.container().is_none() });
    let during = called(&runtime, &mut ctx, &ReadFile, read("src/lib.rs"));
    let next = called(&runtime, &mut ctx, &RunCommand, run("cat", &["src/lib.rs"]));
    let after = called(&runtime, &mut ctx, &ReadFile, read("src/lib.rs"));
    runtime
        .block_on(async { host.worker.lock().await.end().await })
        .unwrap();

    assert_eq!(before.text, LIBRARY);
    assert!(
        containerless,
        "a timed-out command retires the container and keeps the tree"
    );
    assert!(
        !during.ok && during.text.contains("holds no container"),
        "a read cannot be bound to a worker that has no container, so it is refused rather \
         than held under a grant every such worker shares: {}",
        during.text
    );
    assert!(
        next.ok,
        "the next command starts a container: {}",
        next.text
    );
    assert!(
        after.ok && after.outcome == "ok",
        "with a container the read is answered again: {}",
        after.text
    );
}
