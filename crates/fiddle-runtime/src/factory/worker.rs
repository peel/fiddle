use std::ffi::OsStr;
use std::num::NonZeroU64;
use std::path::{Component, Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::docker_worker::{ContainerId, ContainerPlan, Exec, Executed, Inspected};
use crate::process::{run_bounded, run_capped, Bounded, Capped};

const DOCKER: &str = "docker";
const SHA256: &str = "sha256:";
const SHA256_HEX: usize = 64;
const SECCOMP: &str = "name=seccomp";
const NO_SUCH_IMAGE: &str = "no such image";
const HOME: &str = "HOME";
const SOCKET_DIRECTORIES: [&str; 4] = ["/var/run", "/run", "/run/docker", "/run/containerd"];
const USER_SOCKETS: &str = "/run/user";
const DESKTOP_SOCKETS: &str = ".docker/run";
const STAT_BYTES: usize = 64 * 1024;
const TAR_BLOCK: usize = 512;
const ABSENT_PATH: [&str; 2] = ["could not find the file", "no such container:path"];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum IsolationProfile {
    TrustedHost,
    Confined,
}

impl IsolationProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            IsolationProfile::TrustedHost => "trusted-host",
            IsolationProfile::Confined => "confined",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkerGrant {
    Implementation,
    Evaluation { build_scratch: bool },
}

impl WorkerGrant {
    pub fn edits_workspace(self) -> bool {
        match self {
            WorkerGrant::Implementation => true,
            WorkerGrant::Evaluation { .. } => false,
        }
    }

    pub fn build_scratch(self) -> bool {
        match self {
            WorkerGrant::Implementation => false,
            WorkerGrant::Evaluation { build_scratch } => build_scratch,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Bounds {
    pub cpus: NonZeroU64,
    pub memory_bytes: NonZeroU64,
    pub pids: NonZeroU64,
    pub tmp_bytes: NonZeroU64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageCommand {
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Clone, Eq, PartialEq)]
pub struct Cache {
    pub name: String,
    pub source: PathBuf,
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache").field("name", &self.name).finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfinedDeclaration {
    pub image: String,
    pub bounds: Bounds,
    pub commands: Vec<ImageCommand>,
    pub caches: Vec<Cache>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Declaration {
    TrustedHost,
    Confined(ConfinedDeclaration),
}

impl Declaration {
    pub fn profile(&self) -> IsolationProfile {
        match self {
            Declaration::TrustedHost => IsolationProfile::TrustedHost,
            Declaration::Confined(_) => IsolationProfile::Confined,
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct PinnedImage {
    reference: String,
    digest: String,
    id: String,
}

impl PinnedImage {
    pub fn reference(&self) -> &str {
        &self.reference
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

impl std::fmt::Debug for PinnedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedImage")
            .field("digest", &self.digest)
            .field("id", &self.id)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfinedSpec {
    image: PinnedImage,
    bounds: Bounds,
    commands: Vec<ImageCommand>,
    caches: Vec<Cache>,
}

impl ConfinedSpec {
    pub fn image(&self) -> &PinnedImage {
        &self.image
    }

    pub fn bounds(&self) -> Bounds {
        self.bounds
    }

    pub fn commands(&self) -> &[ImageCommand] {
        &self.commands
    }

    pub fn caches(&self) -> &[Cache] {
        &self.caches
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerSpec {
    TrustedHost,
    Confined(ConfinedSpec),
}

impl WorkerSpec {
    pub fn profile(&self) -> IsolationProfile {
        match self {
            WorkerSpec::TrustedHost => IsolationProfile::TrustedHost,
            WorkerSpec::Confined(_) => IsolationProfile::Confined,
        }
    }

    pub fn confinement(&self) -> Option<&ConfinedSpec> {
        match self {
            WorkerSpec::TrustedHost => None,
            WorkerSpec::Confined(spec) => Some(spec),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Support {
    pub memory_limit: bool,
    pub pids_limit: bool,
    pub cpu_quota: bool,
    pub security_options: Vec<String>,
}

impl Support {
    fn unsupported(&self) -> Option<&'static str> {
        [
            (self.memory_limit, "a memory limit"),
            (self.pids_limit, "a process limit"),
            (self.cpu_quota, "a CPU quota"),
            (
                self.security_options
                    .iter()
                    .any(|option| option.split(',').any(|field| field == SECCOMP)),
                "a seccomp profile",
            ),
        ]
        .into_iter()
        .find_map(|(supported, setting)| (!supported).then_some(setting))
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct LocalImage {
    pub id: String,
    pub repo_digests: Vec<String>,
}

impl std::fmt::Debug for LocalImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalImage")
            .field("id", &self.id)
            .field("repo_digests", &self.repo_digests.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortFault {
    Unstartable,
    TimedOut,
    Cancelled,
    Failed(Option<i32>),
    NoSuchImage,
    Unreadable,
}

impl std::fmt::Display for PortFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PortFault::Unstartable => f.write_str("the Docker CLI could not start"),
            PortFault::TimedOut => f.write_str("the Docker CLI did not answer in time"),
            PortFault::Cancelled => f.write_str("the run was cancelled"),
            PortFault::Failed(Some(code)) => write!(f, "the Docker CLI exited with status {code}"),
            PortFault::Failed(None) => f.write_str("the Docker CLI was ended by a signal"),
            PortFault::NoSuchImage => f.write_str("Docker has no image by that reference"),
            PortFault::Unreadable => {
                f.write_str("the Docker CLI answered in a form fiddle cannot read")
            }
        }
    }
}

#[async_trait]
pub trait WorkerPort: Send + Sync {
    async fn support(&self) -> Result<Support, PortFault>;

    async fn image(&self, reference: &str) -> Result<LocalImage, PortFault>;

    async fn create(
        &self,
        plan: &ContainerPlan,
        cancel: &CancellationToken,
    ) -> Result<ContainerId, PortFault>;

    async fn start(
        &self,
        container: &ContainerId,
        cancel: &CancellationToken,
    ) -> Result<(), PortFault>;

    async fn inspect(
        &self,
        container: &ContainerId,
        cancel: &CancellationToken,
    ) -> Result<Inspected, PortFault>;

    async fn exec(
        &self,
        container: &ContainerId,
        exec: &Exec,
        timeout: Duration,
        cancel: &CancellationToken,
        output_bytes: usize,
    ) -> Result<Executed, PortFault>;

    async fn kill(&self, container: &ContainerId) -> Result<(), PortFault>;

    async fn remove(&self, container: &ContainerId) -> Result<(), PortFault>;

    async fn remove_labelled(&self, label: &str) -> Result<usize, PortFault>;

    async fn stat(
        &self,
        container: &ContainerId,
        path: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Stat>, PortFault>;

    fn abandon(&self, container: &ContainerId);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stat {
    Executable,
    NotExecutable,
    Link,
}

pub struct DockerCli {
    program: PathBuf,
    timeout: Duration,
    cancel: CancellationToken,
}

impl DockerCli {
    pub fn locate(path: &OsStr, timeout: Duration, cancel: CancellationToken) -> Option<DockerCli> {
        std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(DOCKER))
            .find(|candidate| executable(candidate))
            .map(|program| DockerCli {
                program,
                timeout,
                cancel,
            })
    }

    async fn answer(&self, args: &[&str]) -> Result<Output, PortFault> {
        self.answer_under(args, &self.cancel).await
    }

    async fn answer_uncancelled(&self, args: &[&str]) -> Result<Output, PortFault> {
        self.answer_under(args, &CancellationToken::new()).await
    }

    async fn answer_under(
        &self,
        args: &[&str],
        cancel: &CancellationToken,
    ) -> Result<Output, PortFault> {
        let mut command = Command::new(&self.program);
        command.args(args);
        match run_bounded(&mut command, None, self.timeout, cancel).await {
            Err(_) => Err(PortFault::Unstartable),
            Ok(Bounded::TimedOut) => Err(PortFault::TimedOut),
            Ok(Bounded::CancelledAfterSpawn) => Err(PortFault::Cancelled),
            Ok(Bounded::Finished(output)) => Ok(output),
        }
    }
}

fn archived_stat(archive: &[u8]) -> Option<Stat> {
    let mut at = 0;
    loop {
        let header = archive.get(at..at + TAR_BLOCK)?;
        if header.iter().all(|byte| *byte == 0) {
            return None;
        }
        let size = octal(&header[124..136])?;
        match header[156] {
            b'x' | b'g' | b'L' | b'K' => {
                let blocks = size.div_ceil(TAR_BLOCK as u64);
                at += TAR_BLOCK + usize::try_from(blocks).ok()? * TAR_BLOCK;
            }
            b'2' => return Some(Stat::Link),
            b'0' | 0 => {
                return Some(match octal(&header[100..108])? & 0o111 {
                    0 => Stat::NotExecutable,
                    _ => Stat::Executable,
                })
            }
            _ => return Some(Stat::NotExecutable),
        }
    }
}

fn octal(field: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(field).ok()?;
    let digits = text.trim_matches(|c: char| c == '\0' || c == ' ');
    u64::from_str_radix(digits, 8).ok()
}

fn succeeded(output: Output) -> Result<Vec<u8>, PortFault> {
    match output.status.success() {
        true => Ok(output.stdout),
        false => Err(PortFault::Failed(output.status.code())),
    }
}

fn names_no_such_image(output: &Output) -> bool {
    !output.status.success()
        && String::from_utf8_lossy(&output.stderr)
            .to_ascii_lowercase()
            .contains(NO_SUCH_IMAGE)
}

fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[derive(Deserialize)]
struct DockerInfo {
    #[serde(rename = "MemoryLimit", default)]
    memory_limit: bool,
    #[serde(rename = "PidsLimit", default)]
    pids_limit: bool,
    #[serde(rename = "CpuCfsQuota", default)]
    cpu_quota: bool,
    #[serde(rename = "SecurityOptions", default)]
    security_options: Vec<String>,
}

#[derive(Deserialize)]
struct DockerImage {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "RepoDigests", default)]
    repo_digests: Vec<String>,
}

#[async_trait]
impl WorkerPort for DockerCli {
    async fn support(&self) -> Result<Support, PortFault> {
        let stdout = succeeded(self.answer(&["info", "--format", "{{json .}}"]).await?)?;
        let info: DockerInfo =
            serde_json::from_slice(&stdout).map_err(|_| PortFault::Unreadable)?;
        Ok(Support {
            memory_limit: info.memory_limit,
            pids_limit: info.pids_limit,
            cpu_quota: info.cpu_quota,
            security_options: info.security_options,
        })
    }

    async fn image(&self, reference: &str) -> Result<LocalImage, PortFault> {
        let output = self
            .answer(&["image", "inspect", "--format", "{{json .}}", reference])
            .await?;
        if names_no_such_image(&output) {
            return Err(PortFault::NoSuchImage);
        }
        let stdout = succeeded(output)?;
        let image: DockerImage =
            serde_json::from_slice(&stdout).map_err(|_| PortFault::Unreadable)?;
        Ok(LocalImage {
            id: image.id,
            repo_digests: image.repo_digests,
        })
    }

    async fn create(
        &self,
        plan: &ContainerPlan,
        cancel: &CancellationToken,
    ) -> Result<ContainerId, PortFault> {
        let args = plan.args();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let stdout = succeeded(self.answer_under(&args, cancel).await?)?;
        std::str::from_utf8(&stdout)
            .ok()
            .and_then(|text| ContainerId::parse(text.trim()))
            .ok_or(PortFault::Unreadable)
    }

    async fn start(
        &self,
        container: &ContainerId,
        cancel: &CancellationToken,
    ) -> Result<(), PortFault> {
        succeeded(
            self.answer_under(&["start", container.as_str()], cancel)
                .await?,
        )
        .map(|_| ())
    }

    async fn inspect(
        &self,
        container: &ContainerId,
        cancel: &CancellationToken,
    ) -> Result<Inspected, PortFault> {
        let stdout = succeeded(
            self.answer_under(
                &[
                    "container",
                    "inspect",
                    "--format",
                    "{{json .}}",
                    container.as_str(),
                ],
                cancel,
            )
            .await?,
        )?;
        serde_json::from_slice(&stdout).map_err(|_| PortFault::Unreadable)
    }

    async fn exec(
        &self,
        container: &ContainerId,
        exec: &Exec,
        timeout: Duration,
        cancel: &CancellationToken,
        output_bytes: usize,
    ) -> Result<Executed, PortFault> {
        let mut command = Command::new(&self.program);
        command.args(exec.args(container));
        match run_capped(&mut command, timeout, cancel, output_bytes).await {
            Err(_) => Err(PortFault::Unstartable),
            Ok(Capped::TimedOut) => Err(PortFault::TimedOut),
            Ok(Capped::CancelledAfterSpawn) => Err(PortFault::Cancelled),
            Ok(Capped::Finished(captured)) => Ok(Executed {
                status: captured.status.code(),
                stdout: captured.stdout,
                stderr: captured.stderr,
                truncated: captured.truncated,
            }),
        }
    }

    async fn kill(&self, container: &ContainerId) -> Result<(), PortFault> {
        succeeded(
            self.answer_uncancelled(&["kill", container.as_str()])
                .await?,
        )
        .map(|_| ())
    }

    async fn remove(&self, container: &ContainerId) -> Result<(), PortFault> {
        succeeded(
            self.answer_uncancelled(&["rm", "-f", container.as_str()])
                .await?,
        )
        .map(|_| ())
    }

    async fn remove_labelled(&self, label: &str) -> Result<usize, PortFault> {
        let filter = format!("label={label}");
        let stdout = succeeded(
            self.answer_uncancelled(&["ps", "-aq", "--no-trunc", "--filter", &filter])
                .await?,
        )?;
        let listed = String::from_utf8(stdout).map_err(|_| PortFault::Unreadable)?;
        let containers = listed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| ContainerId::parse(line).ok_or(PortFault::Unreadable))
            .collect::<Result<Vec<_>, _>>()?;
        for container in &containers {
            self.remove(container).await?;
        }
        Ok(containers.len())
    }

    async fn stat(
        &self,
        container: &ContainerId,
        path: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Stat>, PortFault> {
        let source = format!("{}:{path}", container.as_str());
        let mut command = Command::new(&self.program);
        command.args(["cp", &source, "-"]);
        let captured = match run_capped(&mut command, self.timeout, cancel, STAT_BYTES).await {
            Err(_) => return Err(PortFault::Unstartable),
            Ok(Capped::TimedOut) => return Err(PortFault::TimedOut),
            Ok(Capped::CancelledAfterSpawn) => return Err(PortFault::Cancelled),
            Ok(Capped::Finished(captured)) => captured,
        };
        if !captured.status.success() {
            let said = String::from_utf8_lossy(&captured.stderr).to_ascii_lowercase();
            return match ABSENT_PATH.iter().any(|absent| said.contains(absent)) {
                true => Ok(None),
                false => Err(PortFault::Failed(captured.status.code())),
            };
        }
        archived_stat(&captured.stdout)
            .map(Some)
            .ok_or(PortFault::Unreadable)
    }

    fn abandon(&self, container: &ContainerId) {
        let _ = std::process::Command::new(&self.program)
            .args(["rm", "-f", container.as_str()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum Unavailable {
    #[error(
        "Confined preflight: the environment variable `{variable}` that names the worker image \
         is not set"
    )]
    ImageUnset { variable: String },

    #[error(
        "Confined preflight: the environment variable `{variable}` does not name an image pinned \
         by an immutable digest; write the reference as `name@sha256:<64 hex digits>`, because a \
         tag can move between preflight and the attempt"
    )]
    UnpinnedImage { variable: String },

    #[error(
        "Confined preflight: command declaration {command} names a fixed host path; name a \
         program the pinned image provides and arguments that resolve inside the worker"
    )]
    HostPath { command: usize },

    #[error(
        "Confined preflight: dependency cache {index} has no name fiddle can mount; name it with \
         lowercase ASCII letters, digits, `_` and `-`"
    )]
    CacheName { index: usize },

    #[error(
        "Confined preflight: the dependency cache `{name}` is not an absolute path to a directory \
         on this host; a Confined worker has no network and fiddle does not download it, so \
         provision the cache before the run"
    )]
    MissingCache { name: String },

    #[error(
        "Confined preflight: the dependency cache `{name}` is the host root, the home directory \
         or an ancestor of it, an ancestor of or equal to /var/run, /run, /run/user/<uid>, \
         /run/docker, /run/containerd or ~/.docker/run, or it holds a socket file, or fiddle \
         cannot list every entry under it; mount a directory that holds only the cache"
    )]
    UnsafeCache { name: String },

    #[error("Confined preflight: two dependency caches are named `{name}`; name each cache once")]
    DuplicateCache { name: String },

    #[error(
        "Confined preflight: HOME is not set to an absolute path, so fiddle cannot tell whether a \
         dependency cache exposes the home directory"
    )]
    HomeUnset,

    #[error(
        "Confined preflight: no `docker` program is on the PATH; Confined runs repository \
         commands only inside a Docker container and does not run them on the host instead"
    )]
    DockerMissing,

    #[error("Confined preflight: `docker {step}` gave no answer: {fault}")]
    Docker {
        step: &'static str,
        fault: PortFault,
    },

    #[error(
        "Confined preflight: this Docker host does not support {setting}; Confined needs it to \
         bound the worker, and does not run the worker without it"
    )]
    UnsupportedSecurity { setting: &'static str },

    #[error(
        "Confined preflight: the image that `{variable}` names is not present on this Docker \
         host; fiddle does not pull it, so load the pinned image before the run"
    )]
    ImageAbsent { variable: String },

    #[error(
        "Confined preflight: the image that `{variable}` names is present, but Docker does not \
         record its pinned digest for it"
    )]
    ImageMismatch { variable: String },
}

impl Unavailable {
    pub fn kind(&self) -> &'static str {
        match self {
            Unavailable::ImageUnset { .. } => "image_unset",
            Unavailable::UnpinnedImage { .. } => "unpinned_image",
            Unavailable::HostPath { .. } => "host_path",
            Unavailable::CacheName { .. } => "cache_name",
            Unavailable::MissingCache { .. } => "missing_cache",
            Unavailable::UnsafeCache { .. } => "unsafe_cache",
            Unavailable::DuplicateCache { .. } => "duplicate_cache",
            Unavailable::HomeUnset => "home_unset",
            Unavailable::DockerMissing => "docker_missing",
            Unavailable::Docker { .. } => "docker_unavailable",
            Unavailable::UnsupportedSecurity { .. } => "unsupported_security",
            Unavailable::ImageAbsent { .. } => "image_absent",
            Unavailable::ImageMismatch { .. } => "image_mismatch",
        }
    }
}

pub async fn preflight(
    declaration: &Declaration,
    port: Option<&dyn WorkerPort>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<WorkerSpec, Unavailable> {
    let declared = match declaration {
        Declaration::TrustedHost => return Ok(WorkerSpec::TrustedHost),
        Declaration::Confined(declared) => declared,
    };
    let variable = || declared.image.clone();
    let reference = env(&declared.image).ok_or_else(|| Unavailable::ImageUnset {
        variable: variable(),
    })?;
    let digest = pinned_digest(&reference)
        .ok_or_else(|| Unavailable::UnpinnedImage {
            variable: variable(),
        })?
        .to_string();
    if let Some(command) = declared.commands.iter().position(names_host_path) {
        return Err(Unavailable::HostPath { command });
    }
    let home = match declared.caches.is_empty() {
        true => None,
        false => Some(
            env(HOME)
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .ok_or(Unavailable::HomeUnset)?,
        ),
    };
    let mut caches: Vec<Cache> = Vec::with_capacity(declared.caches.len());
    for (index, cache) in declared.caches.iter().enumerate() {
        if !mountable_cache_name(&cache.name) {
            return Err(Unavailable::CacheName { index });
        }
        if caches.iter().any(|kept| kept.name == cache.name) {
            return Err(Unavailable::DuplicateCache {
                name: cache.name.clone(),
            });
        }
        let source = cache
            .source
            .is_absolute()
            .then(|| cache.source.canonicalize().ok())
            .flatten()
            .filter(|source| source.is_dir())
            .ok_or_else(|| Unavailable::MissingCache {
                name: cache.name.clone(),
            })?;
        if home
            .as_deref()
            .is_some_and(|home| exposes_host(&source, home))
        {
            return Err(Unavailable::UnsafeCache {
                name: cache.name.clone(),
            });
        }
        caches.push(Cache {
            name: cache.name.clone(),
            source,
        });
    }
    let port = port.ok_or(Unavailable::DockerMissing)?;
    let support = port.support().await.map_err(|fault| Unavailable::Docker {
        step: "info",
        fault,
    })?;
    if let Some(setting) = support.unsupported() {
        return Err(Unavailable::UnsupportedSecurity { setting });
    }
    let image = port.image(&reference).await.map_err(|fault| match fault {
        PortFault::NoSuchImage => Unavailable::ImageAbsent {
            variable: variable(),
        },
        fault => Unavailable::Docker {
            step: "image inspect",
            fault,
        },
    })?;
    let recorded = image
        .repo_digests
        .iter()
        .any(|entry| entry.rsplit_once('@').map(|(_, pinned)| pinned) == Some(digest.as_str()));
    if !recorded || !is_sha256(&image.id) {
        return Err(Unavailable::ImageMismatch {
            variable: variable(),
        });
    }
    Ok(WorkerSpec::Confined(ConfinedSpec {
        image: PinnedImage {
            reference,
            digest,
            id: image.id,
        },
        bounds: declared.bounds,
        commands: declared.commands.clone(),
        caches,
    }))
}

fn pinned_digest(reference: &str) -> Option<&str> {
    let (name, digest) = reference.rsplit_once('@')?;
    let legal_name = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && !name.contains("://")
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-/:".contains(c));
    (legal_name && is_sha256(digest)).then_some(digest)
}

fn is_sha256(value: &str) -> bool {
    value.strip_prefix(SHA256).is_some_and(|hex| {
        hex.len() == SHA256_HEX
            && hex
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    })
}

fn names_host_path(command: &ImageCommand) -> bool {
    Path::new(&command.program)
        .components()
        .any(|component| component == Component::ParentDir)
        || std::iter::once(&command.program)
            .chain(&command.args)
            .any(|token| roots_a_path(token))
}

fn roots_a_path(token: &str) -> bool {
    let rooted = |c: char| c == '/' || c == '~';
    let in_relative_path =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/');
    let short_flag_value = token.strip_prefix('-').and_then(|rest| {
        let mut chars = rest.chars();
        chars
            .next()
            .filter(char::is_ascii_alphabetic)
            .map(|_| chars.as_str())
    });
    token.starts_with(rooted)
        || short_flag_value.is_some_and(|value| value.starts_with(rooted))
        || token
            .chars()
            .zip(token.chars().skip(1))
            .any(|(before, c)| rooted(c) && !in_relative_path(before))
}

pub(crate) fn exposes_host(source: &Path, home: &Path) -> bool {
    let resolved = |path: PathBuf| path.canonicalize().unwrap_or(path);
    let home = resolved(home.to_path_buf());
    let mut guarded = SOCKET_DIRECTORIES
        .iter()
        .map(PathBuf::from)
        .chain([
            Path::new(USER_SOCKETS).join(current_uid().to_string()),
            home.join(DESKTOP_SOCKETS),
            home.clone(),
        ])
        .map(resolved);
    source.parent().is_none()
        || guarded.any(|guarded| guarded.starts_with(source))
        || holds_socket(source)
}

pub(crate) fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

pub(crate) fn current_gid() -> u32 {
    unsafe { libc::getgid() }
}

fn holds_socket(root: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            return true;
        };
        for entry in entries {
            let Ok(kind) =
                entry.and_then(|entry| entry.file_type().map(|kind| (kind, entry.path())))
            else {
                return true;
            };
            match kind {
                (kind, _) if kind.is_socket() => return true,
                (kind, path) if kind.is_dir() => pending.push(path),
                _ => {}
            }
        }
    }
    false
}

pub fn mountable_cache_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
}
