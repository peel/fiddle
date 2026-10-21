use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use fiddle_core::Digest;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::artifact::{ArtifactRef, FileMode, ObjectId, ObjectWriter, TreeFile};
use super::evaluation::{install, unchanged, AcceptanceError, OracleFile};
use super::worker::{
    current_gid, current_uid, exposes_host, Bounds, ConfinedSpec, PortFault, Stat, WorkerGrant,
    WorkerPort,
};
use crate::workspace::command::{relativised, tool_path};
use crate::workspace::path::{Mounted, Opening};
use crate::workspace::{
    removed_even_if_read_only, CommandResult, Workspace, WorkspaceCommand, WorkspaceError,
    WorkspacePath,
};

pub const WORKSPACE_TARGET: &str = "/workspace";
pub const GIT_TARGET: &str = "/workspace/.git";
pub const TREE_SUFFIX: &str = ".worker";
pub const CACHE_TARGETS: &str = "/caches";
pub const SCRATCH_TARGET: &str = "/tmp";
pub const BUILD_SCRATCH_TARGET: &str = "/scratch";
pub const BUILD_SCRATCH_SUFFIX: &str = ".scratch";
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const PATH_PREFIX: &str = "PATH=";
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
const GIT_DIR: &str = ".git";
const WRITE_BITS: u32 = 0o222;
const PERMISSION_BITS: u32 = 0o777;
const HARDENED_GIT: [&str; 6] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.logAllRefUpdates=false",
];
const UNREADABLE: &str = "fiddle cannot read a project file of the workspace";
const UNDER_LINK: &str =
    "a project file lies under a link, and fiddle copies no file through a link";
const UNMADE: &str = "fiddle cannot make the worker tree beside the workspace";
const UNCOPIED: &str = "fiddle cannot copy a project file into the worker tree";
const UNCOMMITTED: &str = "git could not give the worker tree the commit the workspace is on";
const WRITABLE: &str = "fiddle cannot make the history of the worker tree read-only";
const UNSEALED: &str = "fiddle cannot make the evaluation tree read-only";
const UNSCRATCHED: &str = "fiddle cannot make the build scratch beside the evaluation tree";
const EVALUATED: &str = "an evaluation worker holds a retained candidate and makes no new one";
const UNBASED: &str = "the workspace was not cut from a commit fiddle can name";
const UNHARVESTED: &str = "fiddle cannot read a project file of the worker tree";
const UNKNOWN_KIND: &str = "a project file of the worker tree is neither a regular file nor a link";
const UNWRITTEN: &str = "git could not write the candidate commit into the repository";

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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Writable {
    EphemeralTmpfs,
    BuildScratch,
    Workspace,
    Bind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HarvestBounds {
    pub file_bytes: std::num::NonZeroU64,
    pub total_bytes: std::num::NonZeroU64,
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

    pub fn writable(&self) -> Vec<(String, Writable)> {
        std::iter::once((SCRATCH_TARGET.to_string(), Writable::EphemeralTmpfs))
            .chain(
                self.mounts
                    .iter()
                    .filter(|mount| !mount.read_only)
                    .map(|mount| {
                        let kind = match mount.target.as_str() {
                            BUILD_SCRATCH_TARGET => Writable::BuildScratch,
                            WORKSPACE_TARGET => Writable::Workspace,
                            _ => Writable::Bind,
                        };
                        (mount.target.clone(), kind)
                    }),
            )
            .collect()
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
    #[serde(rename = "Env", default)]
    pub env: Option<Vec<String>>,
}

impl InspectedConfig {
    fn path(&self) -> Vec<String> {
        let path = self
            .env
            .iter()
            .flatten()
            .find_map(|entry| entry.strip_prefix(PATH_PREFIX))
            .unwrap_or(DEFAULT_PATH);
        path.split(':')
            .filter(|dir| dir.starts_with('/'))
            .map(str::to_string)
            .collect()
    }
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

    #[error("the confined worker has no sanitized tree to mount: {0}")]
    Unmaterialized(&'static str),

    #[error("{source}")]
    PathRefused {
        #[source]
        source: WorkspaceError,
    },

    #[error(
        "the evaluation worker holds the retained candidate read-only, so `{path}` is not \
         written"
    )]
    ReadOnly { path: String },

    #[error("the worker tree did not become a candidate commit: {0}")]
    Unharvested(&'static str),

    #[error("{0}")]
    Fixed(AcceptanceError),

    #[error(
        "the worker tree did not become a candidate commit: `{path}` passes the declared {bound} \
         bound of {limit} bytes"
    )]
    Oversize {
        path: String,
        bound: &'static str,
        limit: u64,
    },
}

#[derive(Debug)]
pub enum Teardown {
    Untouched,
    NoWorker,
    Ended,
    Replaced,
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
        Teardown::Replaced => "; fiddle ended its container and kept the workspace, and the next \
                               command runs in a new container"
            .to_string(),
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
            WorkerError::Unmaterialized(_) => "unmaterialized",
            WorkerError::PathRefused { .. } => "path_refused",
            WorkerError::ReadOnly { .. } => "read_only",
            WorkerError::Unharvested(_) => "unharvested",
            WorkerError::Fixed(_) => "fixed",
            WorkerError::Oversize { .. } => "oversize",
        }
    }
}

pub struct DockerWorker {
    port: Arc<dyn WorkerPort>,
    container: Option<ContainerId>,
    tree: Option<Tree>,
    workspace: Option<Workspace>,
    spec: ConfinedSpec,
    grant: WorkerGrant,
    fixed: Vec<(PathBuf, OracleFile)>,
    path: Vec<String>,
    plan: ContainerPlan,
    environment: WorkerEnvironment,
    environments: Vec<WorkerEnvironment>,
    output_bytes: NonZeroUsize,
    cancel: CancellationToken,
}

impl DockerWorker {
    pub async fn start(
        port: Arc<dyn WorkerPort>,
        spec: &ConfinedSpec,
        workspace: Workspace,
        output_bytes: NonZeroUsize,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<DockerWorker, WorkerError> {
        let started = Started {
            port,
            spec,
            output_bytes,
            home: home_of(env)?,
        };
        started
            .launched(workspace, WorkerGrant::Implementation, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn evaluating(
        port: Arc<dyn WorkerPort>,
        spec: &ConfinedSpec,
        workspace: Workspace,
        root: &WorkspacePath,
        oracle: &[OracleFile],
        build_scratch: bool,
        output_bytes: NonZeroUsize,
        env: &(dyn Fn(&str) -> Option<String> + Sync),
    ) -> Result<DockerWorker, WorkerError> {
        let started = Started {
            port,
            spec,
            output_bytes,
            home: home_of(env)?,
        };
        started
            .launched(
                workspace,
                WorkerGrant::Evaluation { build_scratch },
                Some((root, oracle)),
            )
            .await
    }

    pub fn grant(&self) -> WorkerGrant {
        self.grant
    }

    pub fn plan(&self) -> &ContainerPlan {
        &self.plan
    }

    pub fn environment(&self) -> &WorkerEnvironment {
        &self.environment
    }

    pub fn environments(&self) -> &[WorkerEnvironment] {
        &self.environments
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
        if self.workspace.is_none() {
            return Err(WorkerError::Ended);
        }
        if self.cancel.is_cancelled() {
            let teardown = Teardown::of(self.end().await);
            return Err(WorkerError::Cancelled { teardown });
        }
        if !self.declares(command) {
            return Err(WorkerError::Undeclared);
        }
        if command.program.contains('/') {
            self.located(&command.program)?;
        }
        let container = match self.container.clone() {
            Some(container) => container,
            None => self.relaunched().await?,
        };
        let (Some(workspace), Some(tree)) = (&self.workspace, &self.tree) else {
            return Err(WorkerError::Ended);
        };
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
        let scrubbed = [
            tree.root.clone(),
            workspace.root().to_path_buf(),
            PathBuf::from(WORKSPACE_TARGET),
        ];
        let shown = |bytes: &[u8]| {
            scrubbed
                .iter()
                .fold(String::from_utf8_lossy(bytes).into_owned(), |text, root| {
                    relativised(&text, root)
                })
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
            Ok(executed) => match self
                .refusal(&container, &command.program, &executed)
                .await?
            {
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
                let teardown = match self.retire().await {
                    Ok(()) => Teardown::Replaced,
                    Err(unretired) => {
                        let _ = self.end().await;
                        Teardown::Failed(Box::new(unretired))
                    }
                };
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

    pub fn read(&self, path: &WorkspacePath) -> Result<String, WorkerError> {
        let tree = self.tree.as_ref().ok_or(WorkerError::Ended)?;
        let mut file = path
            .open_in(tree.mounted(), Opening::Read)
            .map_err(refused)?;
        if !self.list()?.contains(path) {
            return Err(refused(WorkspaceError::NotProject {
                path: path.as_str().to_string(),
                reason: "the project does not contain that file".to_string(),
            }));
        }
        let mut text = String::new();
        file.read_to_string(&mut text)
            .map_err(|source| refused(in_worker(path, source)))?;
        Ok(text)
    }

    pub fn write(&self, path: &WorkspacePath, contents: &str) -> Result<(), WorkerError> {
        let tree = self.tree.as_ref().ok_or(WorkerError::Ended)?;
        if !self.grant.edits_workspace() {
            return Err(WorkerError::ReadOnly {
                path: path.as_str().to_string(),
            });
        }
        let mut file = path
            .open_in(tree.mounted(), Opening::Write)
            .map_err(refused)?;
        file.write_all(contents.as_bytes())
            .map_err(|source| refused(in_worker(path, source)))
    }

    pub fn list(&self) -> Result<Vec<WorkspacePath>, WorkerError> {
        let (Some(tree), Some(workspace)) = (&self.tree, &self.workspace) else {
            return Err(WorkerError::Ended);
        };
        tree.list(workspace.baseline_ignore())
    }

    pub async fn harvest(
        &mut self,
        message: &str,
        bounds: HarvestBounds,
    ) -> Result<ArtifactRef, WorkerError> {
        if !self.grant.edits_workspace() {
            return Err(WorkerError::Unharvested(EVALUATED));
        }
        if self.workspace.is_none() {
            return Err(WorkerError::Ended);
        }
        self.retire().await?;
        let (Some(tree), Some(workspace)) = (&self.tree, &self.workspace) else {
            return Err(WorkerError::Ended);
        };
        let mut files: Vec<TreeFile> = Vec::new();
        let mut total: u64 = 0;
        for path in tree.list(workspace.baseline_ignore())? {
            let Some(file) = tree.harvested(&path, bounds.file_bytes.get())? else {
                continue;
            };
            total = total.saturating_add(file.content.len() as u64);
            if total > bounds.total_bytes.get() {
                return Err(WorkerError::Oversize {
                    path: path.as_str().to_string(),
                    bound: "total",
                    limit: bounds.total_bytes.get(),
                });
            }
            files.push(file);
        }
        let parent =
            ObjectId::parse(workspace.cut_from()).map_err(|_| WorkerError::Unharvested(UNBASED))?;
        ObjectWriter::new(workspace.fixture())
            .map_err(|_| WorkerError::Unharvested(UNWRITTEN))?
            .commit(&parent, &files, message)
            .map_err(|_| WorkerError::Unharvested(UNWRITTEN))
    }

    pub fn fixed_held(&self) -> Result<(), AcceptanceError> {
        let (installed, oracle): (Vec<PathBuf>, Vec<OracleFile>) =
            self.fixed.iter().cloned().unzip();
        unchanged(&installed, &oracle)
    }

    pub async fn end(&mut self) -> Result<(), WorkerError> {
        let mut failed = self.retire().await.err();
        if let Some(mut tree) = self.tree.take() {
            if let Err(error) = tree.remove() {
                failed.get_or_insert(error);
            }
        }
        if let Some(mut workspace) = self.workspace.take() {
            if let Err(error) = workspace.remove() {
                failed.get_or_insert(WorkerError::Workspace(removal(&error)));
            }
        }
        failed.map_or(Ok(()), Err)
    }

    async fn retire(&mut self) -> Result<(), WorkerError> {
        let Some(container) = self.container.take() else {
            return Ok(());
        };
        let _ = self.port.kill(&container).await;
        self.port.remove(&container).await.map_err(|fault| {
            self.port.abandon(&container);
            WorkerError::Docker {
                step: "rm",
                fault,
                teardown: Teardown::Untouched,
            }
        })
    }

    async fn relaunched(&mut self) -> Result<ContainerId, WorkerError> {
        let Some(workspace) = &self.workspace else {
            return Err(WorkerError::Ended);
        };
        self.plan.label = label(workspace);
        let (container, seen) =
            launch(self.port.as_ref(), &self.plan, &self.spec, &self.cancel).await?;
        self.environment = WorkerEnvironment::observed(&self.spec, &seen);
        self.environments.push(self.environment.clone());
        self.path = seen.config.path();
        self.container = Some(container.clone());
        Ok(container)
    }

    fn located(&self, program: &str) -> Result<(), WorkerError> {
        let tree = self.tree.as_ref().ok_or(WorkerError::Ended)?;
        WorkspacePath::parse(program)
            .and_then(|path| path.open_in(tree.mounted(), Opening::Read))
            .map(drop)
            .map_err(refused)
    }

    async fn refusal(
        &self,
        container: &ContainerId,
        program: &str,
        executed: &Executed,
    ) -> Result<Option<ExecRefusal>, WorkerError> {
        let said = String::from_utf8_lossy(&executed.stderr);
        let docker_said = said.starts_with(DAEMON_REFUSED) || said.contains(RUNTIME_REFUSED);
        let runtime_printed = String::from_utf8_lossy(&executed.stdout).contains(RUNTIME_REFUSED);
        Ok(match executed.status {
            Some(125) if docker_said => Some(ExecRefusal::Daemon),
            Some(126 | 127) if docker_said || runtime_printed => {
                match self.presence(container, program).await? {
                    None => Some(ExecRefusal::NotFound),
                    Some(Stat::NotExecutable) => Some(ExecRefusal::NotInvocable),
                    Some(Stat::Executable | Stat::Link) => None,
                }
            }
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

    async fn presence(
        &self,
        container: &ContainerId,
        program: &str,
    ) -> Result<Option<Stat>, WorkerError> {
        if program.contains('/') {
            use std::os::unix::fs::PermissionsExt;
            let tree = self.tree.as_ref().ok_or(WorkerError::Ended)?;
            let opened = WorkspacePath::parse(program)
                .and_then(|path| path.open_in(tree.mounted(), Opening::Read));
            return Ok(opened
                .ok()
                .and_then(|file| file.metadata().ok())
                .map(
                    |meta| match meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                        true => Stat::Executable,
                        false => Stat::NotExecutable,
                    },
                ));
        }
        for directory in &self.path {
            let candidate = format!("{}/{program}", directory.trim_end_matches('/'));
            let found = self
                .port
                .stat(container, &candidate, &self.cancel)
                .await
                .map_err(|fault| unstarted("cp", fault))?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    fn declares(&self, command: &WorkspaceCommand) -> bool {
        self.spec.commands().iter().any(|declared| {
            declared.program == command.program && command.args.starts_with(&declared.args)
        })
    }
}

struct Started<'a> {
    port: Arc<dyn WorkerPort>,
    spec: &'a ConfinedSpec,
    output_bytes: NonZeroUsize,
    home: PathBuf,
}

impl Started<'_> {
    async fn launched(
        self,
        workspace: Workspace,
        grant: WorkerGrant,
        oracle: Option<(&WorkspacePath, &[OracleFile])>,
    ) -> Result<DockerWorker, WorkerError> {
        let Started {
            port,
            spec,
            output_bytes,
            home,
        } = self;
        let cancel = workspace.cancel().clone();
        if cancel.is_cancelled() {
            return Err(WorkerError::Cancelled {
                teardown: Teardown::NoWorker,
            });
        }
        let mut tree = Tree::materialize(&workspace)?;
        let fixed = match oracle {
            None => Vec::new(),
            Some((root, oracle)) => install(&tree.root, root, oracle)
                .map_err(WorkerError::Fixed)?
                .into_iter()
                .zip(oracle.iter().cloned())
                .collect(),
        };
        if !grant.edits_workspace() {
            read_only(&tree.root).map_err(|_| WorkerError::Unmaterialized(UNSEALED))?;
        }
        if grant.build_scratch() {
            tree.scratched()?;
        }
        let mut mounts = vec![
            mounted(
                "workspace".to_string(),
                &tree.root,
                WORKSPACE_TARGET.to_string(),
                !grant.edits_workspace(),
                &home,
            )?,
            mounted(
                "workspace history".to_string(),
                &tree.git(),
                GIT_TARGET.to_string(),
                true,
                &home,
            )?,
        ];
        for cache in spec.caches() {
            mounts.push(mounted(
                format!("dependency cache `{}`", cache.name),
                &cache.source,
                format!("{CACHE_TARGETS}/{}", cache.name),
                true,
                &home,
            )?);
        }
        if let Some(scratch) = &tree.scratch {
            mounts.push(mounted(
                "build scratch".to_string(),
                scratch,
                BUILD_SCRATCH_TARGET.to_string(),
                false,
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
        let (container, seen) = launch(port.as_ref(), &plan, spec, &cancel).await?;
        Ok(DockerWorker {
            port,
            container: Some(container),
            tree: Some(tree),
            workspace: Some(workspace),
            spec: spec.clone(),
            grant,
            fixed,
            path: seen.config.path(),
            plan,
            environment: WorkerEnvironment::observed(spec, &seen),
            environments: vec![WorkerEnvironment::observed(spec, &seen)],
            output_bytes,
            cancel,
        })
    }
}

impl Drop for DockerWorker {
    fn drop(&mut self) {
        if let Some(container) = self.container.take() {
            self.port.abandon(&container);
        }
    }
}

async fn launch(
    port: &dyn WorkerPort,
    plan: &ContainerPlan,
    spec: &ConfinedSpec,
    cancel: &CancellationToken,
) -> Result<(ContainerId, Inspected), WorkerError> {
    let container = match port.create(plan, cancel).await {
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
    match started(port, &container, plan, spec, cancel).await {
        Ok(seen) => Ok((container, seen)),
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

struct Tree {
    root: PathBuf,
    scratch: Option<PathBuf>,
    removed: bool,
}

impl Tree {
    fn materialize(workspace: &Workspace) -> Result<Tree, WorkerError> {
        let unmade = || WorkerError::Unmaterialized(UNMADE);
        let host = workspace.root().canonicalize().map_err(|_| unmade())?;
        let mut name = host.file_name().ok_or_else(unmade)?.to_os_string();
        name.push(TREE_SUFFIX);
        let root = host.with_file_name(name);
        std::fs::create_dir(&root).map_err(|_| unmade())?;
        let tree = Tree {
            root,
            scratch: None,
            removed: false,
        };
        let listed = workspace
            .list()
            .map_err(|_| WorkerError::Unmaterialized(UNREADABLE))?;
        for path in &listed {
            tree.copied(&host, path)?;
        }
        tree.committed(&host)?;
        read_only(&tree.git()).map_err(|_| WorkerError::Unmaterialized(WRITABLE))?;
        Ok(tree)
    }

    fn git(&self) -> PathBuf {
        self.root.join(GIT_DIR)
    }

    fn mounted(&self) -> Mounted<'_> {
        Mounted {
            source: &self.root,
            target: WORKSPACE_TARGET,
        }
    }

    fn copied(&self, host: &Path, path: &WorkspacePath) -> Result<(), WorkerError> {
        let relative = Path::new(path.as_str());
        let parent = host.join(relative.parent().unwrap_or(Path::new("")));
        match parent.canonicalize() {
            Ok(real) if real == parent => {}
            Ok(_) => return Err(WorkerError::Unmaterialized(UNDER_LINK)),
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(WorkerError::Unmaterialized(UNREADABLE)),
        }
        let source = host.join(relative);
        let kind = match source.symlink_metadata() {
            Ok(meta) => meta,
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(WorkerError::Unmaterialized(UNREADABLE)),
        };
        let target = self.root.join(relative);
        let uncopied = |_| WorkerError::Unmaterialized(UNCOPIED);
        if kind.is_file() || kind.is_symlink() {
            if let Some(directory) = target.parent() {
                std::fs::create_dir_all(directory).map_err(uncopied)?;
            }
        }
        if kind.is_file() {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut opened = unfollowed(&source).map_err(uncopied)?;
            let opened_kind = opened.metadata().map_err(uncopied)?;
            if !opened_kind.is_file() {
                return Err(WorkerError::Unmaterialized(UNDER_LINK));
            }
            let mode = opened_kind.permissions().mode() & PERMISSION_BITS;
            let mut copy = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&target)
                .map_err(uncopied)?;
            std::io::copy(&mut opened, &mut copy).map_err(uncopied)?;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))
                .map_err(uncopied)?;
        } else if kind.is_symlink() {
            let link = std::fs::read_link(&source).map_err(uncopied)?;
            std::os::unix::fs::symlink(link, &target).map_err(uncopied)?;
        }
        Ok(())
    }

    fn scratched(&mut self) -> Result<(), WorkerError> {
        let mut name = self
            .root
            .file_name()
            .ok_or(WorkerError::Unmaterialized(UNSCRATCHED))?
            .to_os_string();
        name.push(BUILD_SCRATCH_SUFFIX);
        let scratch = self.root.with_file_name(name);
        std::fs::create_dir(&scratch).map_err(|_| WorkerError::Unmaterialized(UNSCRATCHED))?;
        self.scratch = Some(scratch);
        Ok(())
    }

    fn harvested(&self, path: &WorkspacePath, limit: u64) -> Result<Option<TreeFile>, WorkerError> {
        let oversize = || WorkerError::Oversize {
            path: path.as_str().to_string(),
            bound: "file",
            limit,
        };
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::PermissionsExt;
        let unread = |_| WorkerError::Unharvested(UNHARVESTED);
        let relative = Path::new(path.as_str());
        let parent = self.root.join(relative.parent().unwrap_or(Path::new("")));
        match parent.canonicalize() {
            Ok(real) if real == parent => {}
            Ok(_) => return Err(WorkerError::Unharvested(UNDER_LINK)),
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(other) => return Err(unread(other)),
        }
        let source = self.root.join(relative);
        let kind = match source.symlink_metadata() {
            Ok(kind) => kind,
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(other) => return Err(unread(other)),
        };
        let (mode, content) = if kind.is_symlink() {
            let link = std::fs::read_link(&source).map_err(unread)?;
            (FileMode::Link, link.into_os_string().into_vec())
        } else if kind.is_file() {
            let mut opened = unfollowed(&source).map_err(unread)?;
            let opened_kind = opened.metadata().map_err(unread)?;
            if !opened_kind.is_file() {
                return Err(WorkerError::Unharvested(UNKNOWN_KIND));
            }
            if opened_kind.len() > limit {
                return Err(oversize());
            }
            let mut content = Vec::new();
            (&mut opened)
                .take(limit.saturating_add(1))
                .read_to_end(&mut content)
                .map_err(unread)?;
            let mode = match opened_kind.permissions().mode() & 0o100 {
                0 => FileMode::Regular,
                _ => FileMode::Executable,
            };
            (mode, content)
        } else {
            return Err(WorkerError::Unharvested(UNKNOWN_KIND));
        };
        if content.len() as u64 > limit {
            return Err(oversize());
        }
        Ok(Some(TreeFile {
            path: path.as_str().to_string(),
            mode,
            content,
        }))
    }

    fn committed(&self, host: &Path) -> Result<(), WorkerError> {
        let uncommitted = |_| WorkerError::Unmaterialized(UNCOMMITTED);
        let source = host
            .to_str()
            .ok_or(WorkerError::Unmaterialized(UNCOMMITTED))?;
        let head =
            hardened_git(host, &["rev-parse", "--verify", "HEAD^{commit}"]).map_err(uncommitted)?;
        let head = String::from_utf8(head).map_err(|_| WorkerError::Unmaterialized(UNCOMMITTED))?;
        let head = head.trim();
        for step in [
            &["init", "-q", "--template=", "."][..],
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--no-write-fetch-head",
                "--depth=1",
                source,
                "HEAD",
            ][..],
            &["update-ref", "--no-deref", "HEAD", head][..],
            &["read-tree", head][..],
        ] {
            hardened_git(&self.root, step).map_err(uncommitted)?;
        }
        Ok(())
    }

    fn list(&self, baseline: &Path) -> Result<Vec<WorkspacePath>, WorkerError> {
        let unlisted = || {
            refused(WorkspaceError::Git {
                command: "ls-files".to_string(),
                stderr: "git could not list the files of the worker tree".to_string(),
            })
        };
        let git = self.git();
        let (Some(git), Some(root), Some(baseline)) =
            (git.to_str(), self.root.to_str(), baseline.to_str())
        else {
            return Err(unlisted());
        };
        let listed = hardened_git(
            &self.root,
            &[
                "--git-dir",
                git,
                "--work-tree",
                root,
                "ls-files",
                "-z",
                "--exclude-from",
                baseline,
                "--cached",
                "--others",
            ],
        )
        .map_err(|_| unlisted())?;
        let mut paths = Vec::new();
        for record in listed.split(|byte| *byte == 0).filter(|r| !r.is_empty()) {
            let named = std::str::from_utf8(record).map_err(|_| unlisted())?;
            paths.push(WorkspacePath::parse(named).map_err(refused)?);
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    fn remove(&mut self) -> Result<(), WorkerError> {
        if self.removed {
            return Ok(());
        }
        self.removed = true;
        let tree = removed_even_if_read_only(&self.root);
        let scratch = self
            .scratch
            .as_deref()
            .map_or(Ok(()), removed_even_if_read_only);
        match [tree, scratch].into_iter().any(|removed| {
            removed.is_err_and(|failed| failed.kind() != std::io::ErrorKind::NotFound)
        }) {
            true => Err(WorkerError::Workspace(
                "fiddle could not remove the worker tree",
            )),
            false => Ok(()),
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

fn home_of(env: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, WorkerError> {
    env(HOME)
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .ok_or(WorkerError::HomeUnset)
}

fn unfollowed(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn hardened_git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, std::io::Error> {
    let output = Command::new("git")
        .args(HARDENED_GIT)
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", tool_path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::null())
        .output()?;
    match output.status.success() {
        true => Ok(output.stdout),
        false => Err(std::io::Error::other("git refused")),
    }
}

fn read_only(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = path.symlink_metadata()?;
    if meta.is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            read_only(&entry?.path())?;
        }
    }
    let mode = meta.permissions().mode() & !WRITE_BITS & PERMISSION_BITS;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

fn refused(source: WorkspaceError) -> WorkerError {
    WorkerError::PathRefused { source }
}

fn in_worker(path: &WorkspacePath, source: std::io::Error) -> WorkspaceError {
    WorkspaceError::Io {
        path: Path::new(WORKSPACE_TARGET).join(path.as_str()),
        source,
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
