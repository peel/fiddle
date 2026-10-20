use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fiddle_core::Digest;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::worker::{
    current_gid, current_uid, exposes_host, Bounds, ConfinedSpec, ImageCommand, PortFault,
    WorkerPort,
};
use crate::workspace::command::relativised;
use crate::workspace::{CommandResult, Workspace, WorkspaceCommand, WorkspaceError};

pub const WORKSPACE_TARGET: &str = "/workspace";
pub const CACHE_TARGETS: &str = "/caches";
pub const SCRATCH_TARGET: &str = "/tmp";
const IDLE_PROGRAM: &str = "sleep";
const IDLE_ARGUMENT: &str = "infinity";
const NOBODY: u32 = 65534;
const NETWORK: &str = "none";
const DROPPED: &str = "ALL";
const NO_NEW_PRIVILEGES: &str = "no-new-privileges";
const NANOS_PER_CPU: u64 = 1_000_000_000;
const ENVIRONMENT: &str = "worker.environment";
const CONFINED: &str = "confined";
const HOME: &str = "HOME";
const CONTAINER_ID_HEX: usize = 64;
const LABEL_KEY: &str = "fiddle.worker";
const LABEL_DOMAIN: &str = "worker.label";
const DAEMON_REFUSED: &str = "Error response from daemon";
const RUNTIME_REFUSED: &str = "OCI runtime exec failed";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContainerId(String);

impl ContainerId {
    pub fn parse(text: &str) -> Option<ContainerId> {
        (text.len() == CONTAINER_ID_HEX
            && text
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)))
        .then(|| ContainerId(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct Mount {
    source: PathBuf,
    target: String,
    read_only: bool,
}

impl Mount {
    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }
}

impl std::fmt::Debug for Mount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mount")
            .field("target", &self.target)
            .field("read_only", &self.read_only)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContainerPlan {
    label: String,
    user: String,
    image: String,
    bounds: Bounds,
    mounts: Vec<Mount>,
}

impl ContainerPlan {
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn mounts(&self) -> &[Mount] {
        &self.mounts
    }

    pub fn args(&self) -> Vec<String> {
        let memory = self.bounds.memory_bytes.to_string();
        let mut args: Vec<String> = [
            "create",
            "--pull",
            "never",
            "--label",
            &self.label,
            "--user",
            &self.user,
            "--network",
            NETWORK,
            "--cap-drop",
            DROPPED,
            "--security-opt",
            NO_NEW_PRIVILEGES,
            "--read-only",
            "--tmpfs",
            &scratch(self.bounds),
            "--cpus",
            &self.bounds.cpus.to_string(),
            "--memory",
            &memory,
            "--memory-swap",
            &memory,
            "--pids-limit",
            &self.bounds.pids.to_string(),
            "--workdir",
            WORKSPACE_TARGET,
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        for mount in &self.mounts {
            args.push("--mount".to_string());
            args.push(format!(
                "type=bind,source={},target={}{}",
                mount.source.display(),
                mount.target,
                match mount.read_only {
                    true => ",readonly",
                    false => "",
                }
            ));
        }
        args.extend(["--entrypoint", IDLE_PROGRAM, &self.image, IDLE_ARGUMENT].map(str::to_string));
        args
    }
}

fn scratch(bounds: Bounds) -> String {
    format!("{SCRATCH_TARGET}:rw,nosuid,nodev,size={}", bounds.tmp_bytes)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Exec {
    pub workdir: String,
    pub env: Vec<(String, String)>,
    pub program: String,
    pub args: Vec<String>,
}

impl Exec {
    pub fn args(&self, container: &ContainerId) -> Vec<String> {
        let mut args = vec![
            "exec".to_string(),
            "--workdir".to_string(),
            self.workdir.clone(),
        ];
        for (name, value) in &self.env {
            args.push("--env".to_string());
            args.push(format!("{name}={value}"));
        }
        args.push(container.as_str().to_string());
        args.push(self.program.clone());
        args.extend(self.args.iter().cloned());
        args
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Executed {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Inspected {
    #[serde(rename = "Image")]
    pub image: String,
    #[serde(rename = "Config")]
    pub config: InspectedConfig,
    #[serde(rename = "HostConfig")]
    pub host: InspectedHost,
    #[serde(rename = "Mounts", default)]
    pub mounts: Vec<InspectedMount>,
    #[serde(rename = "State", default)]
    pub state: Option<InspectedState>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct InspectedState {
    #[serde(rename = "Running", default)]
    pub running: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct InspectedConfig {
    #[serde(rename = "User", default)]
    pub user: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct InspectedHost {
    #[serde(rename = "NetworkMode", default)]
    pub network_mode: String,
    #[serde(rename = "ReadonlyRootfs", default)]
    pub read_only_root: bool,
    #[serde(rename = "Privileged", default)]
    pub privileged: bool,
    #[serde(rename = "CapAdd", default)]
    pub cap_add: Option<Vec<String>>,
    #[serde(rename = "CapDrop", default)]
    pub cap_drop: Option<Vec<String>>,
    #[serde(rename = "SecurityOpt", default)]
    pub security_options: Option<Vec<String>>,
    #[serde(rename = "NanoCpus", default)]
    pub nano_cpus: u64,
    #[serde(rename = "Memory", default)]
    pub memory: u64,
    #[serde(rename = "MemorySwap", default)]
    pub memory_swap: i64,
    #[serde(rename = "PidsLimit", default)]
    pub pids_limit: Option<i64>,
    #[serde(rename = "Tmpfs", default)]
    pub tmpfs: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct InspectedMount {
    #[serde(rename = "Source", default)]
    pub source: PathBuf,
    #[serde(rename = "Destination")]
    pub destination: String,
    #[serde(rename = "RW")]
    pub writable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MountFact {
    pub target: String,
    pub writable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkerEnvironment {
    pub profile: &'static str,
    pub image_digest: String,
    pub image_id: String,
    pub user: String,
    pub network: String,
    pub read_only_root: bool,
    pub privileged: bool,
    pub cap_add: Vec<String>,
    pub cap_drop: Vec<String>,
    pub security_options: Vec<String>,
    pub nano_cpus: u64,
    pub memory_bytes: u64,
    pub memory_swap_bytes: i64,
    pub pids: Option<i64>,
    pub scratch: Option<String>,
    pub mounts: Vec<MountFact>,
}

impl WorkerEnvironment {
    fn observed(spec: &ConfinedSpec, seen: &Inspected) -> WorkerEnvironment {
        WorkerEnvironment {
            profile: CONFINED,
            image_digest: spec.image().digest().to_string(),
            image_id: seen.image.clone(),
            user: seen.config.user.clone(),
            network: seen.host.network_mode.clone(),
            read_only_root: seen.host.read_only_root,
            privileged: seen.host.privileged,
            cap_add: seen.host.cap_add.clone().unwrap_or_default(),
            cap_drop: seen.host.cap_drop.clone().unwrap_or_default(),
            security_options: seen.host.security_options.clone().unwrap_or_default(),
            nano_cpus: seen.host.nano_cpus,
            memory_bytes: seen.host.memory,
            memory_swap_bytes: seen.host.memory_swap,
            pids: seen.host.pids_limit,
            scratch: seen
                .host
                .tmpfs
                .as_ref()
                .and_then(|tmpfs| tmpfs.get(SCRATCH_TARGET).cloned()),
            mounts: seen
                .mounts
                .iter()
                .map(|mount| MountFact {
                    target: mount.destination.clone(),
                    writable: mount.writable,
                })
                .collect(),
        }
    }

    pub fn evidence(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    pub fn digest(&self) -> Result<Digest, serde_json::Error> {
        Ok(Digest::of_fields(ENVIRONMENT, &[&self.evidence()?]))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error(
        "the confined worker cannot mount the {mount}: its host path holds a comma, a quote or \
         a control character, which the Docker mount syntax reads as an option"
    )]
    UnmountablePath { mount: String },

    #[error(
        "the confined worker does not mount the {mount}: it is not a directory fiddle can \
         resolve, or it is the host root, the home directory or an ancestor of it or of a \
         socket directory, or it holds a socket file, or fiddle cannot list every entry under it"
    )]
    UnsafeMount { mount: String },

    #[error(
        "HOME is not set to an absolute path, so the confined worker cannot tell whether a \
         mount exposes the home directory"
    )]
    HomeUnset,

    #[error("`docker {step}` failed for the confined worker: {fault}{}", ending(.teardown))]
    Docker {
        step: &'static str,
        fault: PortFault,
        teardown: Teardown,
    },

    #[error(
        "the created worker container does not hold the declared {field}, so fiddle runs \
         nothing in it{}",
        ending(.teardown)
    )]
    Diverged {
        field: &'static str,
        teardown: Teardown,
    },

    #[error("`docker exec` did not run the command: {refusal}{}", ending(.teardown))]
    Unrun {
        refusal: ExecRefusal,
        teardown: Teardown,
    },

    #[error("the command is not one the confined worker declares, so it does not run")]
    Undeclared,

    #[error(
        "the command did not finish within {timeout:?}, and a command inside the container \
         outlives its Docker client{}",
        ending(.teardown)
    )]
    TimedOut {
        timeout: Duration,
        teardown: Teardown,
    },

    #[error("the attempt was cancelled{}", ending(.teardown))]
    Cancelled { teardown: Teardown },

    #[error("the worker has ended, and an ended worker runs no command")]
    Ended,

    #[error("the worker workspace was not removed: {0}")]
    Workspace(&'static str),
}

#[derive(Debug)]
pub enum Teardown {
    Untouched,
    NoWorker,
    Ended,
    Failed(Box<WorkerError>),
}

impl Teardown {
    fn of(result: Result<(), WorkerError>) -> Teardown {
        match result {
            Ok(()) => Teardown::Ended,
            Err(failed) => Teardown::Failed(Box::new(failed)),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecRefusal {
    Daemon,
    NotInvocable,
    NotFound,
    ContainerGone,
}

impl std::fmt::Display for ExecRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ExecRefusal::Daemon => "the Docker daemon refused the exec (status 125)",
            ExecRefusal::NotInvocable => {
                "the container runtime could not invoke the program (status 126)"
            }
            ExecRefusal::NotFound => {
                "the container runtime found no such program in the worker (status 127)"
            }
            ExecRefusal::ContainerGone => {
                "the worker container stopped while the command ran (status 137)"
            }
        })
    }
}

fn ending(teardown: &Teardown) -> String {
    match teardown {
        Teardown::Untouched => String::new(),
        Teardown::NoWorker => "; no worker container existed, so fiddle removed none".to_string(),
        Teardown::Ended => "; fiddle ended the worker".to_string(),
        Teardown::Failed(failed) => format!("; fiddle tried to end the worker, and {failed}"),
    }
}

impl WorkerError {
    pub fn teardown(&self) -> Option<&Teardown> {
        match self {
            WorkerError::Docker { teardown, .. }
            | WorkerError::Diverged { teardown, .. }
            | WorkerError::Unrun { teardown, .. }
            | WorkerError::TimedOut { teardown, .. }
            | WorkerError::Cancelled { teardown } => Some(teardown),
            _ => None,
        }
    }

    pub fn cleanup(&self) -> Option<&WorkerError> {
        match self.teardown() {
            Some(Teardown::Failed(failed)) => Some(failed),
            _ => None,
        }
    }

    fn torn_down(self, done: Teardown) -> WorkerError {
        match self {
            WorkerError::Docker { step, fault, .. } => WorkerError::Docker {
                step,
                fault,
                teardown: done,
            },
            WorkerError::Diverged { field, .. } => WorkerError::Diverged {
                field,
                teardown: done,
            },
            WorkerError::Cancelled { .. } => WorkerError::Cancelled { teardown: done },
            other => other,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            WorkerError::UnmountablePath { .. } => "unmountable_path",
            WorkerError::UnsafeMount { .. } => "unsafe_mount",
            WorkerError::HomeUnset => "home_unset",
            WorkerError::Docker { .. } => "docker_unavailable",
            WorkerError::Diverged { .. } => "diverged",
            WorkerError::Unrun { refusal, .. } => match refusal {
                ExecRefusal::Daemon => "exec_refused",
                ExecRefusal::NotInvocable => "not_invocable",
                ExecRefusal::NotFound => "not_found",
                ExecRefusal::ContainerGone => "container_gone",
            },
            WorkerError::Undeclared => "undeclared",
            WorkerError::TimedOut { .. } => "timed_out",
            WorkerError::Cancelled { .. } => "cancelled",
            WorkerError::Ended => "ended",
            WorkerError::Workspace(_) => "workspace",
        }
    }
}

pub struct DockerWorker<'p> {
    port: &'p dyn WorkerPort,
    container: Option<ContainerId>,
    workspace: Option<Workspace>,
    commands: Vec<ImageCommand>,
    environment: WorkerEnvironment,
    output_bytes: NonZeroUsize,
    cancel: CancellationToken,
}

impl<'p> DockerWorker<'p> {
    pub async fn start(
        port: &'p dyn WorkerPort,
        spec: &ConfinedSpec,
        workspace: Workspace,
        output_bytes: NonZeroUsize,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<DockerWorker<'p>, WorkerError> {
        let home = env(HOME)
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or(WorkerError::HomeUnset)?;
        let mut mounts = vec![mounted(
            "workspace".to_string(),
            workspace.root(),
            WORKSPACE_TARGET.to_string(),
            false,
            &home,
        )?];
        for cache in spec.caches() {
            mounts.push(mounted(
                format!("dependency cache `{}`", cache.name),
                &cache.source,
                format!("{CACHE_TARGETS}/{}", cache.name),
                true,
                &home,
            )?);
        }
        let plan = ContainerPlan {
            label: label(&workspace),
            user: unprivileged(current_uid(), current_gid()),
            image: spec.image().id().to_string(),
            bounds: spec.bounds(),
            mounts,
        };
        let cancel = workspace.cancel().clone();
        if cancel.is_cancelled() {
            return Err(WorkerError::Cancelled {
                teardown: Teardown::NoWorker,
            });
        }
        let container = match port.create(&plan, &cancel).await {
            Ok(container) => container,
            Err(PortFault::Cancelled) => {
                let teardown = match port.remove_labelled(plan.label()).await {
                    Ok(0) => Teardown::NoWorker,
                    Ok(_) => Teardown::Ended,
                    Err(fault) => Teardown::Failed(Box::new(WorkerError::Docker {
                        step: "rm",
                        fault,
                        teardown: Teardown::Untouched,
                    })),
                };
                return Err(WorkerError::Cancelled { teardown });
            }
            Err(fault) => return Err(unstarted("create", fault)),
        };
        match started(port, &container, &plan, spec, &cancel).await {
            Ok(seen) => Ok(DockerWorker {
                port,
                container: Some(container),
                cancel: workspace.cancel().clone(),
                workspace: Some(workspace),
                commands: spec.commands().to_vec(),
                environment: WorkerEnvironment::observed(spec, &seen),
                output_bytes,
            }),
            Err(error) => {
                let _ = port.kill(&container).await;
                let teardown = match port.remove(&container).await {
                    Ok(()) => Teardown::Ended,
                    Err(fault) => {
                        port.abandon(&container);
                        Teardown::Failed(Box::new(WorkerError::Docker {
                            step: "rm",
                            fault,
                            teardown: Teardown::Untouched,
                        }))
                    }
                };
                Err(error.torn_down(teardown))
            }
        }
    }

    pub fn environment(&self) -> &WorkerEnvironment {
        &self.environment
    }

    pub fn container(&self) -> Option<&ContainerId> {
        self.container.as_ref()
    }

    pub async fn run(&mut self, command: &WorkspaceCommand) -> Result<CommandResult, WorkerError> {
        self.run_dated(command, None).await
    }

    pub async fn run_dated(
        &mut self,
        command: &WorkspaceCommand,
        dated: Option<&str>,
    ) -> Result<CommandResult, WorkerError> {
        let (Some(container), Some(workspace)) = (self.container.clone(), &self.workspace) else {
            return Err(WorkerError::Ended);
        };
        if self.cancel.is_cancelled() {
            let teardown = Teardown::of(self.end().await);
            return Err(WorkerError::Cancelled { teardown });
        }
        if !self.declares(command) {
            return Err(WorkerError::Undeclared);
        }
        let exec = Exec {
            workdir: WORKSPACE_TARGET.to_string(),
            env: workspace
                .command_env(OsStr::new(SCRATCH_TARGET), dated)
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string_lossy().into_owned()))
                .collect(),
            program: command.program.clone(),
            args: command.args.clone(),
        };
        let host = workspace.root().to_path_buf();
        let shown = |bytes: &[u8]| {
            relativised(
                &relativised(&String::from_utf8_lossy(bytes), &host),
                Path::new(WORKSPACE_TARGET),
            )
        };
        let executed = self
            .port
            .exec(
                &container,
                &exec,
                command.timeout,
                &self.cancel,
                self.output_bytes.get(),
            )
            .await;
        match executed {
            Ok(executed) => match self.refusal(&container, &executed).await? {
                Some(ExecRefusal::ContainerGone) => {
                    let teardown = Teardown::of(self.end().await);
                    Err(WorkerError::Unrun {
                        refusal: ExecRefusal::ContainerGone,
                        teardown,
                    })
                }
                Some(refusal) => Err(WorkerError::Unrun {
                    refusal,
                    teardown: Teardown::Untouched,
                }),
                None => Ok(CommandResult {
                    exit_code: executed.status.unwrap_or(-1),
                    stdout: shown(&executed.stdout),
                    stderr: shown(&executed.stderr),
                    truncated: executed.truncated,
                }),
            },
            Err(PortFault::TimedOut) => {
                let teardown = Teardown::of(self.end().await);
                Err(WorkerError::TimedOut {
                    timeout: command.timeout,
                    teardown,
                })
            }
            Err(PortFault::Cancelled) => {
                let teardown = Teardown::of(self.end().await);
                Err(WorkerError::Cancelled { teardown })
            }
            Err(fault) => Err(WorkerError::Docker {
                step: "exec",
                fault,
                teardown: Teardown::Untouched,
            }),
        }
    }

    pub async fn end(&mut self) -> Result<(), WorkerError> {
        let mut failed = None;
        if let Some(container) = self.container.take() {
            let _ = self.port.kill(&container).await;
            if let Err(fault) = self.port.remove(&container).await {
                self.port.abandon(&container);
                failed = Some(WorkerError::Docker {
                    step: "rm",
                    fault,
                    teardown: Teardown::Untouched,
                });
            }
        }
        if let Some(mut workspace) = self.workspace.take() {
            if let Err(error) = workspace.remove() {
                failed.get_or_insert(WorkerError::Workspace(removal(&error)));
            }
        }
        failed.map_or(Ok(()), Err)
    }

    async fn refusal(
        &self,
        container: &ContainerId,
        executed: &Executed,
    ) -> Result<Option<ExecRefusal>, WorkerError> {
        let said = String::from_utf8_lossy(&executed.stderr);
        let docker_said = said.starts_with(DAEMON_REFUSED) || said.contains(RUNTIME_REFUSED);
        Ok(match executed.status {
            Some(125) if docker_said => Some(ExecRefusal::Daemon),
            Some(126) if docker_said => Some(ExecRefusal::NotInvocable),
            Some(127) if docker_said => Some(ExecRefusal::NotFound),
            Some(137) => {
                let seen = self
                    .port
                    .inspect(container, &self.cancel)
                    .await
                    .map_err(|fault| unstarted("container inspect", fault))?;
                match seen.state {
                    Some(state) if state.running => None,
                    Some(_) => Some(ExecRefusal::ContainerGone),
                    None => {
                        return Err(WorkerError::Docker {
                            step: "container inspect",
                            fault: PortFault::Unreadable,
                            teardown: Teardown::Untouched,
                        })
                    }
                }
            }
            _ => None,
        })
    }

    fn declares(&self, command: &WorkspaceCommand) -> bool {
        self.commands.iter().any(|declared| {
            declared.program == command.program && command.args.starts_with(&declared.args)
        })
    }
}

impl Drop for DockerWorker<'_> {
    fn drop(&mut self) {
        if let Some(container) = self.container.take() {
            self.port.abandon(&container);
        }
    }
}

async fn started(
    port: &dyn WorkerPort,
    container: &ContainerId,
    plan: &ContainerPlan,
    spec: &ConfinedSpec,
    cancel: &CancellationToken,
) -> Result<Inspected, WorkerError> {
    port.start(container, cancel)
        .await
        .map_err(|fault| unstarted("start", fault))?;
    let seen = port
        .inspect(container, cancel)
        .await
        .map_err(|fault| unstarted("container inspect", fault))?;
    match diverged(plan, spec, &seen) {
        Some(field) => Err(WorkerError::Diverged {
            field,
            teardown: Teardown::Untouched,
        }),
        None => Ok(seen),
    }
}

fn diverged(plan: &ContainerPlan, spec: &ConfinedSpec, seen: &Inspected) -> Option<&'static str> {
    let bounds = spec.bounds();
    let host = &seen.host;
    let memory = bounds.memory_bytes.get();
    let planned: BTreeSet<(&Path, &str, bool)> = plan
        .mounts
        .iter()
        .map(|mount| {
            (
                mount.source.as_path(),
                mount.target.as_str(),
                !mount.read_only,
            )
        })
        .collect();
    let mounted: BTreeSet<(&Path, &str, bool)> = seen
        .mounts
        .iter()
        .map(|mount| {
            (
                mount.source.as_path(),
                mount.destination.as_str(),
                mount.writable,
            )
        })
        .collect();
    let size = format!("size={}", bounds.tmp_bytes);
    [
        ("image", seen.image == spec.image().id()),
        ("user", seen.config.user == plan.user),
        ("network", host.network_mode == NETWORK),
        ("read-only root", host.read_only_root),
        ("unprivileged mode", !host.privileged),
        (
            "capabilities",
            host.cap_drop.as_deref() == Some(&[DROPPED.to_string()][..])
                && host.cap_add.as_deref().unwrap_or_default().is_empty(),
        ),
        (
            "no-new-privileges option",
            host.security_options.as_deref().is_some_and(|options| {
                options
                    .iter()
                    .any(|option| option == NO_NEW_PRIVILEGES || option == "no-new-privileges:true")
            }),
        ),
        (
            "CPU bound",
            bounds.cpus.get().checked_mul(NANOS_PER_CPU) == Some(host.nano_cpus),
        ),
        ("memory bound", host.memory == memory),
        (
            "swap bound",
            i64::try_from(memory).is_ok_and(|memory| host.memory_swap == memory),
        ),
        (
            "process bound",
            i64::try_from(bounds.pids.get()).ok() == host.pids_limit,
        ),
        (
            "scratch bound",
            host.tmpfs
                .as_ref()
                .and_then(|tmpfs| tmpfs.get(SCRATCH_TARGET))
                .is_some_and(|options| options.split(',').any(|option| option == size)),
        ),
        ("mounts", planned == mounted),
    ]
    .into_iter()
    .find_map(|(field, held)| (!held).then_some(field))
}

fn unstarted(step: &'static str, fault: PortFault) -> WorkerError {
    match fault {
        PortFault::Cancelled => WorkerError::Cancelled {
            teardown: Teardown::Untouched,
        },
        fault => WorkerError::Docker {
            step,
            fault,
            teardown: Teardown::Untouched,
        },
    }
}

fn mounted(
    mount: String,
    source: &Path,
    target: String,
    read_only: bool,
    home: &Path,
) -> Result<Mount, WorkerError> {
    let source = source
        .canonicalize()
        .ok()
        .filter(|source| source.is_dir())
        .ok_or_else(|| WorkerError::UnsafeMount {
            mount: mount.clone(),
        })?;
    let spelled = source
        .to_str()
        .ok_or_else(|| WorkerError::UnmountablePath {
            mount: mount.clone(),
        })?;
    if spelled
        .chars()
        .any(|c| c == ',' || c == '"' || c.is_control())
    {
        return Err(WorkerError::UnmountablePath { mount });
    }
    if exposes_host(&source, home) {
        return Err(WorkerError::UnsafeMount { mount });
    }
    Ok(Mount {
        source,
        target,
        read_only,
    })
}

fn label(workspace: &Workspace) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let digest = Digest::of_fields(
        LABEL_DOMAIN,
        &[
            &std::process::id().to_le_bytes(),
            &nanos.to_le_bytes(),
            workspace.root().as_os_str().as_encoded_bytes(),
        ],
    );
    format!("{LABEL_KEY}={digest}")
}

pub fn unprivileged(uid: u32, gid: u32) -> String {
    match (uid, gid) {
        (0, _) => format!("{NOBODY}:{NOBODY}"),
        (uid, 0) => format!("{uid}:{NOBODY}"),
        (uid, gid) => format!("{uid}:{gid}"),
    }
}

fn removal(error: &WorkspaceError) -> &'static str {
    match error {
        WorkspaceError::Escape { .. } => "a path escapes the workspace",
        WorkspaceError::NotProject { .. } => "a path is not part of the project",
        WorkspaceError::Io { .. } => "a file operation failed",
        WorkspaceError::Git { .. } => "git could not remove the worktree",
        WorkspaceError::Timeout { .. } => "a command timed out",
        WorkspaceError::Unstartable { .. } => "a program cannot be started",
        WorkspaceError::Cancelled => "the removal was cancelled",
    }
}
