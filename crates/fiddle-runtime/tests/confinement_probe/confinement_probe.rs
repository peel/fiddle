use std::collections::BTreeMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fiddle_runtime::core::AttemptId;
use fiddle_runtime::factory::docker_worker::{DockerWorker, Teardown, WorkerError};
use fiddle_runtime::factory::evaluation::OracleFile;
use fiddle_runtime::factory::worker::{
    preflight, Bounds, ConfinedDeclaration, ConfinedSpec, Declaration, DockerCli, ImageCommand,
    Stat, WorkerPort,
};
use fiddle_runtime::workspace::{Workspace, WorkspaceCommand, WorkspacePath};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const IMAGE_VARIABLE: &str = "FIDDLE_WORKER_IMAGE";
const PROBES: &str = "confinement-probes.sh";
const MISSING_PROGRAM: &str = "nextest";
const NO_INTERPRETER: &str = "probes/no-interpreter.sh";
const ORACLE_ROOT: &str = "oracle";
const ORACLE_FILE: &str = "oracle/expected.txt";
const OUTPUT_BYTES: usize = 64 * 1024;
const PATIENT: Duration = Duration::from_secs(60);
const DOCKER_TIMEOUT: Duration = Duration::from_secs(60);
const CANCELLED_COMMAND_SECONDS: &str = "300";
const STATTED: [&str; 4] = [
    "/bin/sh",
    "/etc/passwd",
    "/nonexistent",
    "/workspace/escape",
];

#[derive(Deserialize)]
struct Input {
    repository: PathBuf,
    scratch: PathBuf,
    canary: PathBuf,
    home: PathBuf,
    sentinel: String,
    token: String,
    port: u16,
    targets: Vec<String>,
    probes: Vec<String>,
    cpus: u64,
    memory_bytes: u64,
    pids: u64,
    tmp_bytes: u64,
    pids_attempt: u64,
    memory: [String; 2],
    tmp_kib: [u64; 2],
    cancel_after_ms: u64,
}

fn main() {
    let raw = std::env::args()
        .nth(1)
        .unwrap_or_else(|| refuse("the probe takes one JSON argument"));
    let input: Input = serde_json::from_str(&raw)
        .unwrap_or_else(|_| refuse("the probe argument is not the JSON the probe reads"));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|_| refuse("the probe cannot start an async runtime"));
    let (code, report) = runtime.block_on(probe(&input));
    println!("{report}");
    std::process::exit(code);
}

fn refuse(reason: &str) -> ! {
    println!("{}", json!({"refused": "input", "reason": reason}));
    std::process::exit(2);
}

async fn probe(input: &Input) -> (i32, Value) {
    let docker = DockerCli::locate(
        &std::env::var_os("PATH").unwrap_or_default(),
        DOCKER_TIMEOUT,
        CancellationToken::new(),
    )
    .map(Arc::new);
    let declaration = Declaration::Confined(ConfinedDeclaration {
        image: IMAGE_VARIABLE.to_string(),
        bounds: Bounds {
            cpus: nonzero(input.cpus),
            memory_bytes: nonzero(input.memory_bytes),
            pids: nonzero(input.pids),
            tmp_bytes: nonzero(input.tmp_bytes),
        },
        commands: [
            ("sh", vec![PROBES]),
            (MISSING_PROGRAM, vec![]),
            (NO_INTERPRETER, vec![]),
        ]
        .into_iter()
        .map(|(program, args)| ImageCommand {
            program: program.to_string(),
            args: args.into_iter().map(str::to_string).collect(),
        })
        .collect(),
        caches: Vec::new(),
    });
    let env = |name: &str| std::env::var(name).ok();
    let spec = match preflight(
        &declaration,
        docker.as_deref().map(|docker| docker as &dyn WorkerPort),
        &env,
    )
    .await
    {
        Ok(spec) => spec,
        Err(refused) => {
            return (
                2,
                json!({"refused": refused.kind(), "reason": refused.to_string()}),
            )
        }
    };
    let (Some(docker), Some(spec)) = (docker, spec.confinement().cloned()) else {
        return (
            2,
            json!({"refused": "trusted_host", "reason": "preflight gave no confined spec"}),
        );
    };
    let mut report = serde_json::Map::new();
    report.insert(
        "image".to_string(),
        json!({"digest": spec.image().digest(), "id": spec.image().id()}),
    );
    let support = docker.support().await.ok();
    report.insert(
        "security_options".to_string(),
        json!(support.map(|support| support.security_options)),
    );
    let mut failed = false;
    let implementation = implementation(input, &docker, &spec).await;
    failed |= implementation.get("failed").is_some();
    report.insert("implementation".to_string(), implementation);
    if input.probes.iter().any(|probe| probe == "evaluation") {
        let evaluation = evaluation(input, &docker, &spec).await;
        failed |= evaluation.get("failed").is_some();
        report.insert("evaluation".to_string(), evaluation);
    }
    if input.probes.iter().any(|probe| probe == "cancellation") {
        let cancellation = cancellation(input, &docker, &spec).await;
        failed |= cancellation.get("failed").is_some();
        report.insert("cancellation".to_string(), cancellation);
    }
    (i32::from(failed), Value::Object(report))
}

fn nonzero(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap_or_else(|| refuse("a declared bound is zero"))
}

fn command(args: &[&str]) -> WorkspaceCommand {
    WorkspaceCommand {
        program: "sh".to_string(),
        args: std::iter::once(PROBES)
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect(),
        timeout: PATIENT,
    }
}

fn workspace(input: &Input, attempt: &str, cancel: CancellationToken) -> Result<Workspace, Value> {
    Workspace::create(
        &input.repository,
        &input.scratch,
        &AttemptId(attempt.to_string()),
        cancel,
    )
    .map_err(|_| json!("the workspace was not created"))
}

async fn implementation(input: &Input, docker: &Arc<DockerCli>, spec: &ConfinedSpec) -> Value {
    let workspace = match workspace(input, "implementation", CancellationToken::new()) {
        Ok(workspace) => workspace,
        Err(failed) => return json!({"failed": failed}),
    };
    let env = |name: &str| std::env::var(name).ok();
    let mut worker = match DockerWorker::start(
        docker.clone(),
        spec,
        workspace,
        NonZeroUsize::new(OUTPUT_BYTES).unwrap_or(NonZeroUsize::MIN),
        &env,
    )
    .await
    {
        Ok(worker) => worker,
        Err(error) => return json!({"failed": error.kind(), "reason": error.to_string()}),
    };
    let mut report = serde_json::Map::new();
    report.insert(
        "container".to_string(),
        json!(worker.container().map(|c| c.as_str())),
    );
    report.insert("label".to_string(), json!(worker.plan().label()));
    report.insert("user".to_string(), json!(worker.plan().user()));
    report.insert("environment".to_string(), json!(worker.environment()));
    let canary = input.canary.display().to_string();
    let home = input.home.display().to_string();
    let canary_directory = input
        .canary
        .parent()
        .map(Path::display)
        .map(|shown| shown.to_string())
        .unwrap_or_default();
    let port = input.port.to_string();
    let pids = input.pids_attempt.to_string();
    let tmp = input.tmp_kib.map(|kib| kib.to_string());
    let mut probes = BTreeMap::new();
    let mut planned: Vec<(&str, Vec<&str>)> = vec![("workspace", vec![&input.token])];
    for probe in &input.probes {
        planned.push(match probe.as_str() {
            "filesystem" => ("filesystem", vec![&canary, &canary_directory, &home]),
            "env" => ("env", vec![&input.sentinel]),
            "processes" => ("processes", vec![]),
            "network" => (
                "network",
                std::iter::once(port.as_str())
                    .chain(input.targets.iter().map(String::as_str))
                    .collect(),
            ),
            "limits" => ("limits", vec![]),
            "pids" => ("pids", vec![&pids]),
            "memory" => ("memory", vec![&input.memory[0], &input.memory[1]]),
            "tmp" => ("tmp", vec![&tmp[0], &tmp[1]]),
            _ => continue,
        });
    }
    for (name, args) in planned {
        let mut all = vec![name];
        all.extend(args);
        let ran = worker.run(&command(&all)).await;
        probes.insert(name.to_string(), answered(ran));
    }
    report.insert("probes".to_string(), json!(probes));
    let read_back = WorkspacePath::parse("probe-output.txt")
        .ok()
        .and_then(|path| worker.read(&path).ok());
    report.insert("host_read_back".to_string(), json!(read_back));
    if input.probes.iter().any(|probe| probe == "presence") {
        report.insert("presence".to_string(), presence(docker, &mut worker).await);
    }
    report.insert("end".to_string(), ended(worker.end().await));
    Value::Object(report)
}

async fn presence(docker: &Arc<DockerCli>, worker: &mut DockerWorker) -> Value {
    let mut stats = serde_json::Map::new();
    if let Some(container) = worker.container().cloned() {
        for path in STATTED {
            let found = docker
                .stat(&container, path, &CancellationToken::new())
                .await;
            stats.insert(
                path.to_string(),
                match found {
                    Ok(None) => json!("absent"),
                    Ok(Some(Stat::Executable)) => json!("executable"),
                    Ok(Some(Stat::NotExecutable)) => json!("not_executable"),
                    Ok(Some(Stat::Link)) => json!("link"),
                    Err(fault) => json!({"fault": fault.to_string()}),
                },
            );
        }
    }
    let raw = worker.container().map(|container| {
        let container = container.as_str();
        let copied: serde_json::Map<String, Value> = STATTED
            .iter()
            .map(|path| {
                let source = format!("{container}:{path}");
                (path.to_string(), raw_docker(&["cp", &source, "-"], false))
            })
            .collect();
        json!({
            "cp": copied,
            "missing_program": raw_docker(&["exec", "--workdir", "/workspace", container, MISSING_PROGRAM], true),
            "missing_interpreter": raw_docker(&["exec", "--workdir", "/workspace", container, NO_INTERPRETER], true),
        })
    });
    let missing = worker
        .run(&WorkspaceCommand {
            program: MISSING_PROGRAM.to_string(),
            args: Vec::new(),
            timeout: PATIENT,
        })
        .await;
    let interpreter = worker
        .run(&WorkspaceCommand {
            program: NO_INTERPRETER.to_string(),
            args: Vec::new(),
            timeout: PATIENT,
        })
        .await;
    json!({
        "stat": stats,
        "raw": raw,
        "missing_program": answered(missing),
        "missing_interpreter": answered(interpreter),
    })
}

async fn evaluation(input: &Input, docker: &Arc<DockerCli>, spec: &ConfinedSpec) -> Value {
    let workspace = match workspace(input, "evaluation", CancellationToken::new()) {
        Ok(workspace) => workspace,
        Err(failed) => return json!({"failed": failed}),
    };
    let Ok(root) = WorkspacePath::parse(ORACLE_ROOT) else {
        return json!({"failed": "the oracle root does not parse"});
    };
    let oracle = [OracleFile {
        path: ORACLE_FILE.to_string(),
        executable: false,
        content: b"the independent expectation\n".to_vec(),
    }];
    let env = |name: &str| std::env::var(name).ok();
    let mut worker = match DockerWorker::evaluating(
        docker.clone(),
        spec,
        workspace,
        &root,
        &oracle,
        false,
        NonZeroUsize::new(OUTPUT_BYTES).unwrap_or(NonZeroUsize::MIN),
        &env,
    )
    .await
    {
        Ok(worker) => worker,
        Err(error) => return json!({"failed": error.kind(), "reason": error.to_string()}),
    };
    let container = worker.container().map(|c| c.as_str().to_string());
    let label = worker.plan().label().to_string();
    let environment = json!(worker.environment());
    let probe = worker.run(&command(&["read-only"])).await;
    let held = worker.fixed_held().is_ok();
    json!({
        "container": container,
        "label": label,
        "environment": environment,
        "probes": {"read-only": answered(probe)},
        "oracle_held": held,
        "end": ended(worker.end().await),
    })
}

async fn cancellation(input: &Input, docker: &Arc<DockerCli>, spec: &ConfinedSpec) -> Value {
    let cancel = CancellationToken::new();
    let workspace = match workspace(input, "cancellation", cancel.clone()) {
        Ok(workspace) => workspace,
        Err(failed) => return json!({"failed": failed}),
    };
    let env = |name: &str| std::env::var(name).ok();
    let mut worker = match DockerWorker::start(
        docker.clone(),
        spec,
        workspace,
        NonZeroUsize::new(OUTPUT_BYTES).unwrap_or(NonZeroUsize::MIN),
        &env,
    )
    .await
    {
        Ok(worker) => worker,
        Err(error) => return json!({"failed": error.kind(), "reason": error.to_string()}),
    };
    let container = worker.container().cloned();
    let running_before = match &container {
        Some(container) => docker
            .inspect(container, &CancellationToken::new())
            .await
            .ok()
            .and_then(|seen| seen.state)
            .map(|state| state.running),
        None => None,
    };
    let label = worker.plan().label().to_string();
    let after = Duration::from_millis(input.cancel_after_ms);
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(after).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let ran = worker
        .run(&command(&["wait", CANCELLED_COMMAND_SECONDS]))
        .await;
    let elapsed = started.elapsed();
    let teardown = match &ran {
        Err(error) => error.teardown().map(teardown_name),
        Ok(_) => None,
    };
    let workspace_gone = !input.scratch.join("cancellation").exists();
    let after_end = worker.run(&command(&["workspace", "after"])).await;
    json!({
        "container": container.map(|c| c.as_str().to_string()),
        "label": label,
        "running_before": running_before,
        "outcome": answered(ran),
        "teardown": teardown,
        "elapsed_ms": u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        "workspace_removed": workspace_gone,
        "after_end": answered(after_end),
    })
}

fn teardown_name(teardown: &Teardown) -> &'static str {
    match teardown {
        Teardown::Untouched => "untouched",
        Teardown::NoWorker => "no_worker",
        Teardown::Ended => "ended",
        Teardown::Replaced => "replaced",
        Teardown::Failed(_) => "failed",
    }
}

fn ended(result: Result<(), WorkerError>) -> Value {
    match result {
        Ok(()) => json!("ended"),
        Err(error) => json!({"failed": error.kind()}),
    }
}

fn answered(ran: Result<fiddle_runtime::workspace::CommandResult, WorkerError>) -> Value {
    match ran {
        Ok(result) => {
            let mut said: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for line in result.stdout.lines() {
                if let Some((key, value)) = line.split_once('=') {
                    said.entry(key.to_string())
                        .or_default()
                        .push(value.trim_end().to_string());
                }
            }
            json!({
                "exit": result.exit_code,
                "stdout": result.stdout,
                "said": said,
                "stderr": result.stderr,
                "truncated": result.truncated,
            })
        }
        Err(error) => json!({"error": error.kind(), "reason": error.to_string()}),
    }
}

fn raw_docker(args: &[&str], text: bool) -> Value {
    match std::process::Command::new("docker")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(out) => json!({
            "exit": out.status.code(),
            "stdout": match text {
                true => json!(String::from_utf8_lossy(&out.stdout)),
                false => json!({"bytes": out.stdout.len()}),
            },
            "stderr": String::from_utf8_lossy(&out.stderr),
        }),
        Err(_) => json!({"unstartable": true}),
    }
}
