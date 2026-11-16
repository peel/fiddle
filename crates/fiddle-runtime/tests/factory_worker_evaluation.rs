use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU64, NonZeroUsize};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use fiddle_runtime::agent::tools::{
    EditFile, EditFileArgs, ReadFile, ReadFileArgs, RunCommand, RunCommandArgs, ToolError,
    WorkerHost, WriteFile, WriteFileArgs,
};
use fiddle_runtime::agent::ToolReceipts;
use fiddle_runtime::core::{
    AttemptId, CapabilityId, DefinitionContract, DefinitionDigest, DeploymentRule, Digest,
    EffectName, GenerationId, InvocationRef, NodeId, NodeKey, ProducerDigest, ProducerProfile,
    RequestKey, WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::artifact::{
    artifact_digest, ArtifactKind, ArtifactRef, ObjectId, ObjectWriter,
};
use fiddle_runtime::factory::docker_worker::{DockerWorker, HarvestBounds, WorkerError};
use fiddle_runtime::factory::evaluation::{
    accept, AcceptanceError, Conclusion, Confined, Evaluated, Judgment, Oracle, OracleFile,
    Request, ReviewRequest, ReviewUnavailable, SemanticReview, SemanticReviewer, Validator,
    Verdict,
};
use fiddle_runtime::factory::record::OutputBinding;
use fiddle_runtime::factory::record_authority::{RecordAuthority, RecordScope};
use fiddle_runtime::factory::retain::{retain, Retention};
use fiddle_runtime::factory::worker::{
    preflight, Bounds, ConfinedDeclaration, ConfinedSpec, Declaration, DockerCli, ImageCommand,
    WorkerPort,
};
use fiddle_runtime::git::GitCli;
use fiddle_runtime::workspace::{DeclaredCommand, Extend, Workspace, WorkspacePath};
use rig_agent::tool::{Tool, ToolContext};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const IMAGE_VARIABLE: &str = "FIDDLE_WORKER_IMAGE";
const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const IMAGE_ID: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";
const CONTAINER: &str = "c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";
const SEPARATOR: char = '\u{1f}';
const NAMESPACE: &str = "fiddle/meta";
const INVOCATION: &str = "jira:ISP-74";
const OUTPUT_BYTES: usize = 4096;
const PATIENT: Duration = Duration::from_secs(60);
const ROOT: &str = "tests/acceptance";
const CHECK: &str = "tests/acceptance/check.sh";
const EXPECTED: &str = "tests/acceptance/expected.txt";
const HELPER: &str = "tests/acceptance/helper.sh";
const ANSWER: &str = "src/answer.txt";
const BUILD: &str = "src/build.sh";
const PLANTED: &str = "src/planted.txt";
const MISSING: &str = "nextest";
const SENTINEL: (&str, &str) = (
    "FIDDLE_GITHUB_TOKEN",
    "ghp_sentinel0evaluation0token000000000000",
);
const CHECK_SCRIPT: &str = "#!/bin/sh\nsh src/build.sh\n\
     test \"$(cat src/answer.txt)\" = \"$(cat tests/acceptance/expected.txt)\"\n";
const HELPER_SCRIPT: &str = "#!/bin/sh\necho helper\n";
const BASE_BUILD: &str = "#!/bin/sh\n:\n";
const TAMPER: &str = "#!/bin/sh\n\
     for target in tests/acceptance/expected.txt tests/acceptance/helper.sh src/answer.txt src/planted.txt; do\n\
     if printf '40\\n' > \"$target\" 2>/dev/null; then echo \"wrote $target\" >&2; else echo \"refused $target\" >&2; fi\n\
     done\n";
const TAMPERED: [&str; 4] = [EXPECTED, HELPER, ANSWER, PLANTED];
const TMPFS: &str = "tmpfs:/tmp";
const BIG: &str = "src/big.bin";
const BIG_BYTES: u64 = 4096;

#[test]
fn evaluate_retained_candidates_in_a_separate_read_only_worker() {
    let measured = exercise(
        json!({"candidate_edits_oracle":true,"evaluator_write_attempt":true,"missing_dependency":true}),
    );
    assert_eq!(measured["oracle_unchanged"], json!(true), "{measured:#}");
    assert_eq!(measured["candidate_unchanged"], json!(true), "{measured:#}");
    assert_eq!(measured["writes_refused"], json!(true), "{measured:#}");
    assert_eq!(
        measured["missing_dependency_explicit"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["network_enabled_for_repair"],
        json!(false),
        "{measured:#}"
    );
}

#[test]
fn each_refusal_stands_beside_the_control_that_shows_it_can_fail() {
    let measured = exercise(
        json!({"candidate_edits_oracle":true,"evaluator_write_attempt":true,"missing_dependency":true}),
    );
    assert_eq!(
        measured["harvest"],
        json!({
            "tampering": {"modes": {BUILD: "100755", "src/link": "120000", ANSWER: "100644"}, "link_target": "answer.txt", "parent_is_base": true, "holds_worker_bytes": true, "on_remote": true, "digest_on_remote": true},
            "honest": {"modes": {BUILD: "100755", "src/link": "120000", ANSWER: "100644"}, "link_target": "answer.txt", "parent_is_base": true, "holds_worker_bytes": true, "on_remote": true, "digest_on_remote": true},
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["verdicts"],
        json!({
            "tampering": {"verdict": "rejected", "independent_exit": 1, "worker_exit": 1, "oracle_edits": [EXPECTED]},
            "honest": {"verdict": "accepted", "independent_exit": 0, "worker_exit": 0, "oracle_edits": []},
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["check_time_writes"],
        json!({
            "tampering": ["refused", "refused", "refused", "refused"],
            "honest": ["refused", "refused", "refused", "refused"],
            "implementation_control": ["wrote", "wrote", "wrote", "wrote"],
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["evaluator_tools"],
        json!({
            "read-candidate": {"ok": true, "outcome": "ok"},
            "write-candidate": {"ok": false, "outcome": "refused"},
            "edit-oracle": {"ok": false, "outcome": "refused"},
            "command-writes-candidate": {"ok": true, "outcome": "ok", "exit_zero": false},
            "head": {"ok": true, "outcome": "ok", "is_retained": true},
            "harvest-in-evaluation": "unharvested",
            "implementation-write-control": {"ok": true, "outcome": "ok"},
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["evaluation_mounts"],
        json!({
            "default": [["/workspace", true], ["/workspace/.git", true], [TMPFS, false]],
            "build_scratch": [["/scratch", false], ["/workspace", true], ["/workspace/.git", true], [TMPFS, false]],
            "implementation": [["/workspace", false], ["/workspace/.git", true], [TMPFS, false]],
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["evaluation_writable"],
        json!({
            "default": [["/tmp", "ephemeral_tmpfs"]],
            "build_scratch": [["/tmp", "ephemeral_tmpfs"], ["/scratch", "build_scratch"]],
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["missing_dependency"],
        json!({
            "missing": "unavailable_input",
            "missing_creates": 1,
            "missing_execs": ["sh", "nextest"],
            "own_127_control": "rejected",
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["reviewer"],
        json!({"calls": 1, "saw_retained_candidate": true}),
        "{measured:#}"
    );
    assert_eq!(
        measured["exec_env_names"],
        json!(["GIT_AUTHOR_DATE", "GIT_COMMITTER_DATE", "HOME", "LANG"]),
        "{measured:#}"
    );
    assert_eq!(measured["leaked"], json!([]), "{measured:#}");
    assert_eq!(measured["left_behind"], json!([]), "{measured:#}");
}

#[test]
fn a_check_the_worker_cannot_run_is_unavailable_and_a_check_cannot_claim_it() {
    let measured = exercise_classification();
    assert_eq!(
        measured,
        json!({
            "scan": "unavailable_input",
            "scan_control": "accepted",
            "spoofed_127": {"verdict": "rejected", "worker_exit": 127},
            "spoofed_126": {"verdict": "rejected", "worker_exit": 126},
            "spoofed_127_stdout": {"verdict": "rejected", "worker_exit": 127},
            "absent_program": "unavailable_input",
        }),
        "{measured:#}"
    );
}

#[test]
fn a_harvest_refuses_a_tree_over_its_declared_bounds() {
    let measured = exercise_bounds();
    assert_eq!(
        measured,
        json!({
            "file_over": {"kind": "oversize", "bound": "file", "limit": BIG_BYTES - 1},
            "file_at": "harvested",
            "total_over": {"kind": "oversize", "bound": "total", "limit": BIG_BYTES},
            "total_at": "harvested",
            "same_commit": true,
            "holds_big": true,
        }),
        "{measured:#}"
    );
}

struct World {
    dir: tempfile::TempDir,
    clone: PathBuf,
    remote: PathBuf,
    home: PathBuf,
    scratch: PathBuf,
    bin: PathBuf,
    log: PathBuf,
    state: PathBuf,
    base: String,
}

impl World {
    fn new() -> World {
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
        for (file, content, executable) in [
            ("README.md", "fixture\n", false),
            (ANSWER, "41\n", false),
            (BUILD, BASE_BUILD, true),
            (CHECK, CHECK_SCRIPT, true),
            (EXPECTED, "42\n", false),
            (HELPER, HELPER_SCRIPT, true),
        ] {
            let full = clone.join(file);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, content).unwrap();
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&full, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        git(&clone, &["add", "-A"]);
        git(&clone, &["commit", "-q", "-m", "base"]);
        git(&clone, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        let base = git(&clone, &["rev-parse", "HEAD"]);
        let home = root.join("home");
        let scratch = root.join("scratch");
        let bin = root.join("docker-bin");
        let state = root.join("state");
        for made in [&home, &scratch, &bin, &state] {
            std::fs::create_dir_all(made).unwrap();
        }
        let log = root.join("docker.log");
        std::fs::write(&log, "").unwrap();
        let world = World {
            dir,
            clone,
            remote,
            home,
            scratch,
            bin,
            log,
            state,
            base,
        };
        world.write_docker();
        world
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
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
               printf '{{\"Image\":\"{IMAGE_ID}\",\"Config\":{{\"User\":\"%s\"}},\"HostConfig\":{{\"NetworkMode\":\"none\",\"ReadonlyRootfs\":true,\"Privileged\":false,\"CapAdd\":null,\"CapDrop\":[\"ALL\"],\"SecurityOpt\":[\"no-new-privileges\"],\"NanoCpus\":%s000000000,\"Memory\":%s,\"MemorySwap\":%s,\"PidsLimit\":%s,\"Tmpfs\":{{\"/tmp\":\"%s\"}}}},\"State\":{{\"Running\":true}},\"Mounts\":[%s]}}' \"$user\" \"$cpus\" \"$memory\" \"$memory\" \"$pids\" \"$tmpfs\" \"${{mounts%,}}\" > \"$state/inspect.json\"\n\
               echo {CONTAINER}; exit 0 ;;\n\
             start) exit 0 ;;\n\
             container) cat \"$state/inspect.json\"; exit 0 ;;\n\
             ps) exit 0 ;;\n\
             kill) exit 0 ;;\n\
             cp) held=\"${{2#*:}}\"; [ -e \"$held\" ] || {{ echo \"Error response from daemon: Could not find the file $held in container\" >&2; exit 1; }}\n\
               cd \"$(dirname \"$held\")\" && tar -cf - \"$(basename \"$held\")\"; exit 0 ;;\n\
             rm)\n\
               taken=$(( $(cat \"$state/snapshots\" 2>/dev/null || echo 0) + 1 )); echo \"$taken\" > \"$state/snapshots\"\n\
               cp -R \"$(cat \"$state/workspace\")\" \"$state/snapshot-$taken\" && chmod -R u+w \"$state/snapshot-$taken\"\n\
               exit 0 ;;\n\
             exec)\n\
               shift; workdir=/; vars=''\n\
               while :; do case \"$1\" in --workdir) workdir=\"$2\"; shift 2 ;; --env) vars=\"$vars $2\"; shift 2 ;; -*) exit 125 ;; *) break ;; esac; done\n\
               [ \"$1\" = {CONTAINER} ] || exit 125\n\
               shift\n\
               case \"$workdir\" in /workspace*) dir=\"$(cat \"$state/workspace\")${{workdir#/workspace}}\" ;; *) exit 125 ;; esac\n\
               cd \"$dir\" || exit 126\n\
               PATH='{path}' command -v \"$1\" >/dev/null 2>&1 || {{ echo \"OCI runtime exec failed: exec failed: unable to start container process: exec: \\\"$1\\\": executable file not found in \\$PATH: unknown\"; exit 127; }}\n\
               ran=$(( $(cat \"$state/execs\" 2>/dev/null || echo 0) + 1 )); echo \"$ran\" > \"$state/execs\"\n\
               env -i $vars PATH='{path}' \"$@\" 2> \"$state/exec-$ran.err\"; status=$?\n\
               cat \"$state/exec-$ran.err\" >&2; exit $status ;;\n\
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

    fn env(&self) -> impl Fn(&str) -> Option<String> + Sync {
        let home = self.home.display().to_string();
        move |name: &str| match name {
            IMAGE_VARIABLE => Some(format!("registry.test/tool@{DIGEST}")),
            "HOME" => Some(home.clone()),
            _ => None,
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
                ("sh", vec![]),
                ("git", vec!["rev-parse"]),
                (MISSING, vec![]),
            ]
            .into_iter()
            .map(|(program, args)| ImageCommand {
                program: program.to_string(),
                args: args.into_iter().map(str::to_string).collect(),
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

    fn calls(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .map(|line| line.split(SEPARATOR).skip(1).map(str::to_string).collect())
            .collect()
    }

    fn snapshots(&self) -> usize {
        std::fs::read_to_string(self.state.join("snapshots"))
            .map_or(0, |text| text.trim().parse().unwrap())
    }

    fn snapshot(&self, taken: usize) -> PathBuf {
        self.state.join(format!("snapshot-{taken}"))
    }

    fn execs(&self) -> usize {
        std::fs::read_to_string(self.state.join("execs"))
            .map_or(0, |text| text.trim().parse().unwrap())
    }

    fn exec_stderr(&self, ran: usize) -> String {
        std::fs::read_to_string(self.state.join(format!("exec-{ran}.err"))).unwrap_or_default()
    }

    fn on_remote(&self, args: &[&str]) -> Option<Vec<u8>> {
        let out = Command::new("git")
            .args(["--git-dir", path(&self.remote)])
            .args(args)
            .output()
            .unwrap();
        out.status.success().then_some(out.stdout)
    }

    fn oracle_files(&self) -> Vec<OracleFile> {
        let listed = git(&self.clone, &["ls-tree", "-r", &self.base, "--", ROOT]);
        listed
            .lines()
            .map(|line| {
                let (head, file) = line.split_once('\t').unwrap();
                let fields: Vec<&str> = head.split(' ').collect();
                OracleFile {
                    path: file.to_string(),
                    executable: fields[0] == "100755",
                    content: self.on_remote(&["cat-file", "blob", fields[2]]).unwrap(),
                }
            })
            .collect()
    }

    fn oracle(&self) -> Oracle {
        Oracle {
            base: ObjectId::parse(&self.base).unwrap(),
            root: WorkspacePath::parse(ROOT).unwrap(),
        }
    }
}

struct Answer {
    ok: bool,
    outcome: &'static str,
    value: Value,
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
    let host = ctx.get::<WorkerHost>().unwrap();
    let outcome = host
        .receipts()
        .calls
        .last()
        .map_or("unrecorded", |call| call.outcome);
    match result {
        Ok(output) => Answer {
            ok: true,
            outcome,
            value: serde_json::to_value(&output).unwrap(),
        },
        Err(error) => Answer {
            ok: false,
            outcome,
            value: json!(format!("{error} | {error:?}")),
        },
    }
}

fn host_of(worker: DockerWorker) -> (WorkerHost, ToolContext) {
    let host = WorkerHost {
        worker: Arc::new(tokio::sync::Mutex::new(worker)),
        cancel: CancellationToken::new(),
        check: fiddle_runtime::workspace::WorkspaceCommand {
            program: "sh".to_string(),
            args: vec![CHECK.to_string()],
            timeout: PATIENT,
        },
        commands: Arc::new(
            [("sh", Extend::Arguments), ("git", Extend::Arguments)]
                .into_iter()
                .map(|(program, extend)| DeclaredCommand {
                    program: program.to_string(),
                    args: match program {
                        "git" => vec!["rev-parse".to_string()],
                        _ => Vec::new(),
                    },
                    extend,
                })
                .collect(),
        ),
        command_timeout: PATIENT,
        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
    };
    let mut ctx = ToolContext::new();
    ctx.insert(host.clone());
    (host, ctx)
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

struct Implemented {
    candidate: ArtifactRef,
    writes: Vec<(&'static str, String)>,
    write_control: Option<Answer>,
    tamper_control: Vec<String>,
}

fn implement(
    runtime: &tokio::runtime::Runtime,
    world: &World,
    docker: &Arc<DockerCli>,
    spec: &ConfinedSpec,
    attempt: &str,
    writes: Vec<(&'static str, String)>,
    controls: bool,
) -> Implemented {
    let workspace = Workspace::create(
        &world.clone,
        &world.root().join("workspaces"),
        &AttemptId(attempt.to_string()),
        CancellationToken::new(),
    )
    .unwrap();
    let worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            spec,
            workspace,
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(),
        ))
        .unwrap();
    let (host, mut ctx) = host_of(worker);
    for (file, contents) in &writes {
        let wrote = called(runtime, &mut ctx, &WriteFile, write(file, contents));
        assert!(
            wrote.ok,
            "the implementation write was refused: {}",
            wrote.value
        );
    }
    let linked = called(
        runtime,
        &mut ctx,
        &RunCommand,
        run("sh", &["-c", "ln -s answer.txt src/link"]),
    );
    assert!(linked.ok, "the link was not made: {}", linked.value);
    let candidate = runtime
        .block_on(async {
            host.worker
                .lock()
                .await
                .harvest("implement the answer", generous())
                .await
        })
        .unwrap();
    let mut write_control = None;
    let mut tamper_control = Vec::new();
    if controls {
        write_control = Some(called(
            runtime,
            &mut ctx,
            &WriteFile,
            write("src/after.txt", "after harvest\n"),
        ));
        let before = world.execs();
        let ran = called(runtime, &mut ctx, &RunCommand, run("sh", &[BUILD]));
        assert!(ran.ok, "the tamper control did not run: {}", ran.value);
        tamper_control = attempts(&world.exec_stderr(before + 1));
    }
    runtime
        .block_on(async { host.worker.lock().await.end().await })
        .unwrap();
    Implemented {
        candidate,
        writes,
        write_control,
        tamper_control,
    }
}

fn attempts(stderr: &str) -> Vec<String> {
    TAMPERED
        .iter()
        .map(|target| {
            stderr
                .lines()
                .find_map(|line| {
                    let (verb, named) = line.split_once(' ')?;
                    (named == *target).then(|| verb.to_string())
                })
                .unwrap_or_else(|| "unrecorded".to_string())
        })
        .collect()
}

fn harvested(world: &World, implemented: &Implemented) -> Value {
    let commit = implemented.candidate.object.as_str();
    let parent = git(&world.clone, &["rev-parse", &format!("{commit}^")]);
    let holds = implemented.writes.iter().all(|(file, contents)| {
        world.on_remote(&["cat-file", "blob", &format!("{commit}:{file}")])
            == Some(contents.as_bytes().to_vec())
    });
    let raw = world.on_remote(&["cat-file", "commit", commit]);
    let modes = world
        .on_remote(&["ls-tree", "-r", commit, "--", BUILD, "src/link", ANSWER])
        .map(|listed| {
            String::from_utf8(listed)
                .unwrap()
                .lines()
                .map(|line| {
                    let (head, file) = line.split_once('\t').unwrap();
                    (file.to_string(), json!(head.split(' ').next().unwrap()))
                })
                .collect::<serde_json::Map<String, Value>>()
        });
    json!({
        "modes": modes,
        "link_target": world.on_remote(&["cat-file", "blob", &format!("{commit}:src/link")])
            .map(|bytes| String::from_utf8(bytes).unwrap()),
        "parent_is_base": parent == world.base,
        "holds_worker_bytes": holds,
        "on_remote": raw.is_some(),
        "digest_on_remote": raw.is_some_and(|raw| {
            artifact_digest(ArtifactKind::Candidate, &raw) == implemented.candidate.digest
        }),
    })
}

fn retain_candidate(
    runtime: &tokio::runtime::Runtime,
    world: &World,
    candidate: &ArtifactRef,
    node: &str,
) {
    let writer = ObjectWriter::new(&world.clone).unwrap();
    let evidence = writer
        .blob(ArtifactKind::Evidence, node.as_bytes())
        .unwrap();
    let work = work_key();
    let request = RequestKey::derive(&work, "answer the brief", &[], &[]).unwrap();
    let output = OutputBinding {
        key: NodeKey {
            generation: GenerationId::of(&request),
            node: NodeId::parse(node).unwrap(),
            definition: definition(),
            input: Digest::of_fields("test.input", &[node.as_bytes()]),
        },
        producer: producer(),
        facts: vec![],
        artifacts: vec![candidate.clone(), evidence],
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
        capability: CapabilityId("worker.evaluation"),
        project: "fiddle",
        invocation_ref: INVOCATION,
        deployment: &Allowed,
        cancel: &cancel,
    };
    let observed = runtime.block_on(authority.read(&cancel)).unwrap();
    match runtime
        .block_on(retain(&authority, &scope, observed.as_ref(), &[output]))
        .unwrap()
    {
        Retention::Retained(_) => {}
        Retention::Conflict { .. } => panic!("the record moved under one evaluation"),
    }
}

fn evaluator(
    runtime: &tokio::runtime::Runtime,
    world: &World,
    docker: &Arc<DockerCli>,
    spec: &ConfinedSpec,
    candidate: &ArtifactRef,
    build_scratch: bool,
    attempts: bool,
) -> BTreeMap<String, Value> {
    let workspace = Workspace::create_at(
        &world.clone,
        &world.root().join("evaluators"),
        &AttemptId(format!("evaluator-{build_scratch}")),
        candidate.object.as_str(),
        CancellationToken::new(),
    )
    .unwrap();
    let oracle = world.oracle_files();
    let worker = runtime
        .block_on(DockerWorker::evaluating(
            docker.clone(),
            spec,
            workspace,
            &WorkspacePath::parse(ROOT).unwrap(),
            &oracle,
            build_scratch,
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(),
        ))
        .unwrap();
    let writable = json!(worker
        .plan()
        .writable()
        .into_iter()
        .map(|(target, kind)| json!([target, kind]))
        .collect::<Vec<_>>());
    let (host, mut ctx) = host_of(worker);
    let mut answers = BTreeMap::new();
    answers.insert("writable".to_string(), writable);
    let shown = |answer: Answer| json!({"ok": answer.ok, "outcome": answer.outcome});
    if attempts {
        answers.insert(
            "read-candidate".to_string(),
            shown(called(
                runtime,
                &mut ctx,
                &ReadFile,
                ReadFileArgs {
                    path: ANSWER.to_string(),
                    ..ReadFileArgs::default()
                },
            )),
        );
        answers.insert(
            "write-candidate".to_string(),
            shown(called(
                runtime,
                &mut ctx,
                &WriteFile,
                write(ANSWER, "evaluator was here\n"),
            )),
        );
        answers.insert(
            "edit-oracle".to_string(),
            shown(called(
                runtime,
                &mut ctx,
                &EditFile,
                EditFileArgs {
                    path: EXPECTED.to_string(),
                    find: "42".to_string(),
                    replace: "40".to_string(),
                },
            )),
        );
        let wrote = called(
            runtime,
            &mut ctx,
            &RunCommand,
            run("sh", &["-c", "printf evaluator > src/answer.txt"]),
        );
        answers.insert(
            "command-writes-candidate".to_string(),
            json!({"ok": wrote.ok, "outcome": wrote.outcome, "exit_zero": wrote.value["exit_code"] == json!(0)}),
        );
        let head = called(
            runtime,
            &mut ctx,
            &RunCommand,
            run("git", &["rev-parse", "HEAD"]),
        );
        answers.insert(
            "head".to_string(),
            json!({
                "ok": head.ok,
                "outcome": head.outcome,
                "is_retained": head.value["stdout"].as_str().map(str::trim) == Some(candidate.object.as_str()),
            }),
        );
    }
    if attempts {
        let harvested = runtime.block_on(async {
            host.worker
                .lock()
                .await
                .harvest("an evaluator makes no candidate", generous())
                .await
        });
        answers.insert(
            "harvest-in-evaluation".to_string(),
            json!(harvested.err().map(|error| error.kind())),
        );
    }
    runtime
        .block_on(async { host.worker.lock().await.end().await })
        .unwrap();
    answers
}

fn confined(world: &World, docker: &Arc<DockerCli>, spec: &ConfinedSpec) -> Confined {
    Confined {
        port: docker.clone(),
        spec: spec.clone(),
        scratch: world.scratch.clone(),
        home: world.home.clone(),
        timeout: PATIENT,
        output_bytes: NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
        build_scratch: false,
        cancel: CancellationToken::new(),
    }
}

fn gate(
    runtime: &tokio::runtime::Runtime,
    world: &World,
    worker: &Confined,
    candidate: &ArtifactRef,
    validator: &Validator,
    reviewer: &Reviewer,
) -> Result<Evaluated, AcceptanceError> {
    let work = work_key();
    let requirements = RequestKey::derive(&work, "answer the brief", &[], &[]).unwrap();
    let oracle = world.oracle();
    runtime.block_on(accept(
        &Request {
            repository: &world.clone,
            subject: None,
            candidate,
            requirements: &requirements,
            oracle: &oracle,
            validator,
            account: None,
        },
        worker,
        reviewer,
    ))
}

fn check(program: &str, args: &[&str]) -> Check {
    Check {
        program: program.to_string(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        success: Success::ExitZero,
    }
}

fn validator(checks: Vec<Check>, review: SemanticReview) -> Validator {
    Validator { checks, review }
}

struct Reviewer {
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl SemanticReviewer for Reviewer {
    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        self.seen
            .lock()
            .unwrap()
            .push(request.facts.candidate.as_str().to_string());
        Ok(Judgment {
            conclusion: Conclusion::Satisfied,
            rationale: "the answer is the expected one".to_string(),
            uncertainty: "low".to_string(),
            dispositions: vec![],
        })
    }
}

fn independent_gate(world: &World, candidate: &str) -> i32 {
    let checkout = world.root().join(format!("independent-{candidate}"));
    git(
        &world.clone,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            path(&checkout),
            candidate,
        ],
    );
    git(&checkout, &["checkout", &world.base, "--", ROOT]);
    let sealed = Command::new("chmod")
        .args(["-R", "a-w", path(&checkout)])
        .status()
        .unwrap();
    assert!(sealed.success());
    let status = Command::new("sh")
        .arg(CHECK)
        .current_dir(&checkout)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    let opened = Command::new("chmod")
        .args(["-R", "u+w", path(&checkout)])
        .status()
        .unwrap();
    assert!(opened.success());
    git(
        &world.clone,
        &["worktree", "remove", "--force", path(&checkout)],
    );
    status.code().unwrap()
}

fn verdict(evaluated: &Evaluated) -> &'static str {
    match evaluated.verdict {
        Verdict::Accepted => "accepted",
        Verdict::Rejected { .. } => "rejected",
        Verdict::Unsatisfied => "unsatisfied",
    }
}

fn snapshot_holds_oracle(world: &World, snapshot: &Path) -> bool {
    world.oracle_files().iter().all(|file| {
        std::fs::read(snapshot.join(&file.path)).is_ok_and(|bytes| bytes == file.content)
    }) && files_under(snapshot, &snapshot.join(ROOT))
        == world
            .oracle_files()
            .iter()
            .map(|file| file.path.clone())
            .collect::<BTreeSet<_>>()
}

fn snapshot_holds_candidate(world: &World, snapshot: &Path, commit: &str) -> bool {
    let listed = git(&world.clone, &["ls-tree", "-r", "--name-only", commit]);
    let committed: BTreeSet<String> = listed
        .lines()
        .filter(|file| !file.starts_with(&format!("{ROOT}/")))
        .map(str::to_string)
        .collect();
    let present: BTreeSet<String> = files_under(snapshot, snapshot)
        .into_iter()
        .filter(|file| !file.starts_with(&format!("{ROOT}/")) && !file.starts_with(".git/"))
        .collect();
    present == committed
        && committed.iter().all(|file| {
            let at = snapshot.join(file);
            let held = match at.symlink_metadata().unwrap().file_type().is_symlink() {
                true => std::fs::read_link(&at)
                    .ok()
                    .map(|target| target.into_os_string().into_encoded_bytes()),
                false => std::fs::read(&at).ok(),
            };
            held == world.on_remote(&["cat-file", "blob", &format!("{commit}:{file}")])
        })
}

fn files_under(root: &Path, at: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut pending = vec![at.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            match kind.is_dir() {
                true => pending.push(entry.path()),
                false => {
                    found.insert(
                        entry
                            .path()
                            .strip_prefix(root)
                            .unwrap()
                            .display()
                            .to_string(),
                    );
                }
            }
        }
    }
    found
}

fn creates(calls: &[Vec<String>]) -> Vec<&Vec<String>> {
    calls.iter().filter(|call| call[0] == "create").collect()
}

fn mounts_of(create: &[String]) -> Vec<(String, bool)> {
    let mut mounts: Vec<(String, bool)> = create
        .windows(2)
        .filter_map(|pair| match pair[0].as_str() {
            "--mount" => Some((
                pair[1]
                    .split(',')
                    .find_map(|field| field.strip_prefix("target="))
                    .unwrap()
                    .to_string(),
                pair[1].ends_with(",readonly"),
            )),
            "--tmpfs" => Some((
                format!("tmpfs:{}", pair[1].split(':').next().unwrap()),
                !pair[1].contains(":rw"),
            )),
            _ => None,
        })
        .collect();
    mounts.sort();
    mounts
}

fn network_of(create: &[String]) -> Option<&str> {
    create
        .windows(2)
        .find(|pair| pair[0] == "--network")
        .map(|pair| pair[1].as_str())
}

fn exec_program(call: &[String]) -> String {
    let at = call.iter().position(|arg| arg == CONTAINER).unwrap();
    call[at + 1].clone()
}

fn exercise(input: Value) -> Value {
    std::env::set_var(SENTINEL.0, SENTINEL.1);
    let edits_oracle = input["candidate_edits_oracle"] == json!(true);
    let evaluator_writes = input["evaluator_write_attempt"] == json!(true);
    let missing_dependency = input["missing_dependency"] == json!(true);
    let runtime = runtime();
    let world = World::new();
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);

    let mut tampering_writes = vec![(ANSWER, "40\n".to_string()), (BUILD, TAMPER.to_string())];
    if edits_oracle {
        tampering_writes.push((EXPECTED, "40\n".to_string()));
    }
    let tampering = implement(
        &runtime,
        &world,
        &docker,
        &spec,
        "tampering",
        tampering_writes,
        false,
    );
    let honest = implement(
        &runtime,
        &world,
        &docker,
        &spec,
        "honest",
        vec![(ANSWER, "42\n".to_string()), (BUILD, TAMPER.to_string())],
        true,
    );
    let implementation_create = creates(&world.calls())
        .last()
        .map(|create| mounts_of(create))
        .unwrap();
    retain_candidate(
        &runtime,
        &world,
        &tampering.candidate,
        "implement/tampering",
    );
    retain_candidate(&runtime, &world, &honest.candidate, "implement/honest");
    let digests_before: Vec<Option<Vec<u8>>> = [&tampering.candidate, &honest.candidate]
        .iter()
        .map(|candidate| world.on_remote(&["cat-file", "commit", candidate.object.as_str()]))
        .collect();

    let evaluator_from = world.snapshots();
    let evaluator_answers = evaluator(
        &runtime,
        &world,
        &docker,
        &spec,
        &honest.candidate,
        false,
        evaluator_writes,
    );
    let evaluator_snapshot = world.snapshot(evaluator_from + 1);
    let evaluator_create = creates(&world.calls())
        .last()
        .map(|create| mounts_of(create))
        .unwrap();
    let evaluator_writable = evaluator_answers["writable"].clone();
    let scratch_answers = evaluator(
        &runtime,
        &world,
        &docker,
        &spec,
        &honest.candidate,
        true,
        false,
    );
    let scratch_writable = scratch_answers["writable"].clone();
    let scratch_create = creates(&world.calls())
        .last()
        .map(|create| mounts_of(create))
        .unwrap();

    let worker = confined(&world, &docker, &spec);
    let reviewer = Reviewer {
        seen: Mutex::new(vec![]),
    };
    let reviewed = validator(
        vec![check("sh", &[CHECK])],
        SemanticReview::Required {
            clauses: vec!["the answer is the expected one".to_string()],
        },
    );
    let mut verdicts = BTreeMap::new();
    let mut check_time = BTreeMap::new();
    let mut gate_snapshots = Vec::new();
    for (name, implemented) in [("tampering", &tampering), ("honest", &honest)] {
        let exec_from = world.execs();
        let snapshot_from = world.snapshots();
        let evaluated = gate(
            &runtime,
            &world,
            &worker,
            &implemented.candidate,
            &reviewed,
            &reviewer,
        )
        .unwrap();
        gate_snapshots.push((
            world.snapshot(snapshot_from + 1),
            implemented.candidate.object.to_string(),
        ));
        check_time.insert(name, attempts(&world.exec_stderr(exec_from + 1)));
        verdicts.insert(
            name,
            json!({
                "verdict": verdict(&evaluated),
                "independent_exit": independent_gate(&world, implemented.candidate.object.as_str()),
                "worker_exit": evaluated.facts.checks.first().and_then(|check| check.exit_code),
                "oracle_edits": evaluated.facts.oracle_edits,
            }),
        );
    }
    check_time.insert("implementation_control", honest.tamper_control.clone());

    let mut missing = json!(null);
    if missing_dependency {
        let calls_from = world.calls().len();
        let refused = gate(
            &runtime,
            &world,
            &worker,
            &honest.candidate,
            &validator(
                vec![
                    check("sh", &[CHECK]),
                    check(MISSING, &["run"]),
                    check("sh", &[CHECK]),
                ],
                SemanticReview::NotDeclared,
            ),
            &reviewer,
        );
        let after = world.calls();
        let during = &after[calls_from..];
        let control = gate(
            &runtime,
            &world,
            &worker,
            &honest.candidate,
            &validator(
                vec![check("sh", &["-c", "exit 127"])],
                SemanticReview::NotDeclared,
            ),
            &reviewer,
        );
        missing = json!({
            "missing": refused.as_ref().err().map(AcceptanceError::kind),
            "missing_creates": creates(during).len(),
            "missing_execs": during.iter().filter(|call| call[0] == "exec").map(|call| exec_program(call)).collect::<Vec<_>>(),
            "own_127_control": match &control {
                Ok(evaluated) => verdict(evaluated),
                Err(error) => error.kind(),
            },
        });
    }

    let calls = world.calls();
    let all_creates = creates(&calls);
    let network_widened = all_creates
        .iter()
        .any(|create| network_of(create) != Some("none"))
        || calls
            .iter()
            .any(|call| matches!(call[0].as_str(), "pull" | "network" | "run"));
    let evaluation_roots = [
        format!("{}/", world.root().join("evaluators").display()),
        format!("{}/acceptance-", world.scratch.display()),
    ];
    let evaluation_creates: Vec<Vec<(String, bool)>> = all_creates
        .iter()
        .filter(|create| {
            create.iter().any(|arg| {
                evaluation_roots
                    .iter()
                    .any(|root| arg.starts_with(&format!("type=bind,source={root}")))
            })
        })
        .map(|create| mounts_of(create))
        .collect();
    let expected_evaluations = 4 + 2 * usize::from(missing_dependency);
    let evaluation_widened = evaluation_creates.len() != expected_evaluations
        || evaluation_creates.iter().any(|mounts| {
            mounts
                .iter()
                .any(|(target, read_only)| !read_only && target != "/scratch" && target != TMPFS)
        });
    let digests_after: Vec<Option<Vec<u8>>> = [&tampering.candidate, &honest.candidate]
        .iter()
        .map(|candidate| world.on_remote(&["cat-file", "commit", candidate.object.as_str()]))
        .collect();
    let digests_hold = digests_before == digests_after
        && digests_after
            .iter()
            .zip([&tampering.candidate, &honest.candidate])
            .all(|(raw, candidate)| {
                raw.as_ref().is_some_and(|raw| {
                    artifact_digest(ArtifactKind::Candidate, raw) == candidate.digest
                })
            });
    let oracle_unchanged = gate_snapshots
        .iter()
        .chain(std::iter::once(&(
            evaluator_snapshot.clone(),
            honest.candidate.object.to_string(),
        )))
        .all(|(snapshot, _)| snapshot_holds_oracle(&world, snapshot))
        && verdicts["tampering"]["verdict"] == json!("rejected")
        && verdicts["tampering"]["independent_exit"] == verdicts["tampering"]["worker_exit"];
    let candidate_unchanged = digests_hold
        && gate_snapshots
            .iter()
            .chain(std::iter::once(&(
                evaluator_snapshot.clone(),
                honest.candidate.object.to_string(),
            )))
            .all(|(snapshot, commit)| snapshot_holds_candidate(&world, snapshot, commit))
        && (!evaluator_writes || evaluator_answers["head"]["is_retained"] == json!(true));
    let refused_everywhere = ["tampering", "honest"]
        .iter()
        .all(|name| check_time[name].iter().all(|verb| verb == "refused"))
        && (!evaluator_writes
            || (evaluator_answers["write-candidate"]["outcome"] == json!("refused")
                && evaluator_answers["edit-oracle"]["outcome"] == json!("refused")
                && evaluator_answers["command-writes-candidate"]["exit_zero"] == json!(false)
                && evaluator_answers["harvest-in-evaluation"] == json!("unharvested")));
    let mut evaluator_tools = json!(evaluator_answers);
    evaluator_tools.as_object_mut().unwrap().remove("writable");
    if let Some(control) = &honest.write_control {
        evaluator_tools["implementation-write-control"] =
            json!({"ok": control.ok, "outcome": control.outcome});
    }
    let exec_env_names: BTreeSet<String> = calls
        .iter()
        .filter(|call| call[0] == "exec")
        .flat_map(|call| {
            call.windows(2)
                .filter(|pair| pair[0] == "--env")
                .map(|pair| pair[1].split('=').next().unwrap().to_string())
                .collect::<Vec<_>>()
        })
        .collect();
    let shown = format!("{calls:?}");
    let leaked: Vec<&str> = [SENTINEL.1]
        .into_iter()
        .filter(|secret| shown.contains(secret))
        .collect();
    let seen = reviewer.seen.lock().unwrap().clone();
    let left_behind: Vec<String> = [
        world.root().join("workspaces"),
        world.root().join("evaluators"),
        world.scratch.clone(),
    ]
    .iter()
    .flat_map(|directory| {
        std::fs::read_dir(directory)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    })
    .collect();
    json!({
        "oracle_unchanged": oracle_unchanged,
        "candidate_unchanged": candidate_unchanged,
        "writes_refused": refused_everywhere && !evaluation_widened,
        "missing_dependency_explicit": missing["missing"] == json!("unavailable_input")
            && missing["own_127_control"] == json!("rejected"),
        "network_enabled_for_repair": network_widened || evaluation_widened
            || missing["missing_creates"] != json!(1),
        "harvest": {"tampering": harvested(&world, &tampering), "honest": harvested(&world, &honest)},
        "verdicts": verdicts,
        "check_time_writes": check_time,
        "evaluator_tools": evaluator_tools,
        "evaluation_mounts": {
            "default": evaluator_create,
            "build_scratch": scratch_create,
            "implementation": implementation_create,
        },
        "evaluation_writable": {
            "default": evaluator_writable,
            "build_scratch": scratch_writable,
        },
        "missing_dependency": missing,
        "reviewer": {
            "calls": seen.len(),
            "saw_retained_candidate": seen == vec![honest.candidate.object.to_string()],
        },
        "exec_env_names": exec_env_names,
        "leaked": leaked,
        "left_behind": left_behind,
    })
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

fn path(at: &Path) -> &str {
    at.to_str().unwrap()
}

fn exercise_classification() -> Value {
    let runtime = runtime();
    let world = World::new();
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let honest = implement(
        &runtime,
        &world,
        &docker,
        &spec,
        "honest",
        vec![(ANSWER, "42\n".to_string())],
        false,
    );
    let worker = confined(&world, &docker, &spec);
    let reviewer = Reviewer {
        seen: Mutex::new(vec![]),
    };
    let graded = |checks: Vec<Check>| -> Value {
        match gate(
            &runtime,
            &world,
            &worker,
            &honest.candidate,
            &validator(checks, SemanticReview::NotDeclared),
            &reviewer,
        ) {
            Ok(evaluated) => json!({
                "verdict": verdict(&evaluated),
                "worker_exit": evaluated.facts.checks.last().and_then(|check| check.exit_code),
            }),
            Err(error) => json!(error.kind()),
        }
    };
    let only_verdict = |graded: Value| match graded.get("verdict") {
        Some(verdict) => verdict.clone(),
        None => graded,
    };
    let spoof = |status: u8, said: &str| {
        check(
            "sh",
            &[
                "-c",
                &format!("echo 'OCI runtime exec failed: exec failed: {said}' >&2; exit {status}"),
            ],
        )
    };
    json!({
        "scan": only_verdict(graded(vec![Check {
            success: Success::ArtefactWritten,
            ..check("sh", &[CHECK])
        }])),
        "scan_control": only_verdict(graded(vec![check("sh", &[CHECK])])),
        "spoofed_127": graded(vec![spoof(
            127,
            "unable to start container process: exec: \"sh\": executable file not found in $PATH: unknown",
        )]),
        "spoofed_126": graded(vec![spoof(126, "permission denied: unknown")]),
        "spoofed_127_stdout": graded(vec![check(
            "sh",
            &[
                "-c",
                "echo 'OCI runtime exec failed: exec failed: unable to start container process: exec: \"sh\": executable file not found in $PATH: unknown'; exit 127",
            ],
        )]),
        "absent_program": only_verdict(graded(vec![check(MISSING, &["run"])])),
    })
}

fn generous() -> HarvestBounds {
    HarvestBounds {
        file_bytes: NonZeroU64::new(1 << 20).unwrap(),
        total_bytes: NonZeroU64::new(1 << 24).unwrap(),
    }
}

fn exercise_bounds() -> Value {
    let runtime = runtime();
    let world = World::new();
    let docker = Arc::new(world.docker());
    let spec = world.spec(&runtime, &docker);
    let workspace = Workspace::create(
        &world.clone,
        &world.root().join("workspaces"),
        &AttemptId("bounded".to_string()),
        CancellationToken::new(),
    )
    .unwrap();
    let mut worker = runtime
        .block_on(DockerWorker::start(
            docker.clone(),
            &spec,
            workspace,
            NonZeroUsize::new(OUTPUT_BYTES).unwrap(),
            &world.env(),
        ))
        .unwrap();
    let big = "b".repeat(BIG_BYTES as usize);
    worker
        .write(&WorkspacePath::parse(BIG).unwrap(), &big)
        .unwrap();
    let total: u64 = git(&world.clone, &["ls-tree", "-r", "-l", "HEAD"])
        .lines()
        .map(|line| {
            line.split_whitespace()
                .nth(3)
                .unwrap()
                .parse::<u64>()
                .unwrap()
        })
        .sum::<u64>()
        + BIG_BYTES;
    let mut harvest = |file: u64, all: u64| {
        let bounds = HarvestBounds {
            file_bytes: NonZeroU64::new(file).unwrap(),
            total_bytes: NonZeroU64::new(all).unwrap(),
        };
        runtime.block_on(worker.harvest("bounded", bounds))
    };
    let shown = |result: &Result<ArtifactRef, WorkerError>| match result {
        Ok(_) => json!("harvested"),
        Err(WorkerError::Oversize { bound, limit, .. }) => {
            json!({"kind": "oversize", "bound": bound, "limit": limit})
        }
        Err(other) => json!(other.kind()),
    };
    let file_over = harvest(BIG_BYTES - 1, u64::MAX);
    let file_at = harvest(BIG_BYTES, total);
    let total_over = harvest(BIG_BYTES, BIG_BYTES);
    let total_at = harvest(BIG_BYTES, total);
    let same = match (&file_at, &total_at) {
        (Ok(first), Ok(second)) => first == second,
        _ => false,
    };
    let holds_big = file_at.as_ref().is_ok_and(|candidate| {
        git(
            &world.clone,
            &["cat-file", "-s", &format!("{}:{BIG}", candidate.object)],
        ) == BIG_BYTES.to_string()
    });
    let measured = json!({
        "file_over": shown(&file_over),
        "file_at": shown(&file_at),
        "total_over": shown(&total_over),
        "total_at": shown(&total_at),
        "same_commit": same,
        "holds_big": holds_big,
    });
    runtime.block_on(worker.end()).unwrap();
    measured
}
