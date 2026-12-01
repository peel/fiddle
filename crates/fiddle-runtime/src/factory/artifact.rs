use std::path::{Path, PathBuf};
use std::process::Output;

use fiddle_core::Digest;
use serde_json::Value;

use super::docker_worker::HarvestBounds;
use super::git_record::IDENTITY;
use super::record::OutputBinding;
use crate::git::publish::is_object_name;
use crate::git::{failure, git_directories, repository_command, LocalPaths};
use crate::workspace::{Workspace, WorkspacePath};

pub const ARTIFACT_DOMAIN: &str = "artifact";
pub const MAX_JSON_BYTES: usize = 1024 * 1024;
pub const MAX_EVIDENCE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CANDIDATE_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Json,
    Candidate,
    Evidence,
}

impl ArtifactKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ArtifactKind::Json => "json",
            ArtifactKind::Candidate => "candidate",
            ArtifactKind::Evidence => "evidence",
        }
    }

    pub fn object_type(self) -> &'static str {
        match self {
            ArtifactKind::Json | ArtifactKind::Evidence => "blob",
            ArtifactKind::Candidate => "commit",
        }
    }

    pub fn limit(self) -> usize {
        match self {
            ArtifactKind::Json => MAX_JSON_BYTES,
            ArtifactKind::Evidence => MAX_EVIDENCE_BYTES,
            ArtifactKind::Candidate => MAX_CANDIDATE_BYTES,
        }
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
#[error(
    "`{0}` is not a Git object name: write the full 40-character lowercase hexadecimal \
     name of a blob or a commit, not a path, a branch or a revision expression"
)]
pub struct NotAnObjectId(pub String);

#[derive(
    Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct ObjectId(String);

impl ObjectId {
    pub fn parse(text: &str) -> Result<ObjectId, NotAnObjectId> {
        match is_object_name(text) && !text.bytes().any(|b| b.is_ascii_uppercase()) {
            true => Ok(ObjectId(text.to_string())),
            false => Err(NotAnObjectId(text.to_string())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ObjectId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ObjectId {
    type Error = NotAnObjectId;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        ObjectId::parse(&text)
    }
}

impl From<ObjectId> for String {
    fn from(object: ObjectId) -> String {
        object.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    pub object: ObjectId,
    pub digest: Digest,
    pub kind: ArtifactKind,
}

pub fn artifact_digest(kind: ArtifactKind, content: &[u8]) -> Digest {
    Digest::of_fields(ARTIFACT_DOMAIN, &[kind.as_str().as_bytes(), content])
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResolvedArtifact {
    Json(Value),
    Candidate { commit: ObjectId },
    Evidence(Vec<u8>),
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum ArtifactError {
    #[error("the {kind} artifact {object} is not in the repository")]
    Missing {
        object: ObjectId,
        kind: &'static str,
    },

    #[error(
        "the {kind} artifact {object} is a Git {found}; a {kind} artifact is a Git {expected}"
    )]
    WrongType {
        object: ObjectId,
        kind: &'static str,
        expected: &'static str,
        found: String,
    },

    #[error("the {kind} artifact {object} holds {size} bytes; the limit is {limit} bytes")]
    Oversize {
        object: ObjectId,
        kind: &'static str,
        size: u64,
        limit: usize,
    },

    #[error("the {kind} artifact {object} has digest {found}, not the recorded {expected}")]
    DigestMismatch {
        object: ObjectId,
        kind: &'static str,
        expected: Digest,
        found: Digest,
    },

    #[error("the json artifact {object} is not JSON: {reason}")]
    MalformedJson { object: ObjectId, reason: String },

    #[error("an output names no Git object, so nothing durable holds it")]
    NoArtifacts,

    #[error("the artifact {object} cannot be read: {reason}")]
    Unreadable { object: ObjectId, reason: String },
}

impl ArtifactError {
    pub fn state(&self) -> &'static str {
        match self {
            ArtifactError::Missing { .. } => "missing",
            ArtifactError::WrongType { .. } => "wrong_type",
            ArtifactError::Oversize { .. } => "oversize",
            ArtifactError::DigestMismatch { .. } => "digest_mismatch",
            ArtifactError::MalformedJson { .. } => "malformed_json",
            ArtifactError::NoArtifacts => "no_artifacts",
            ArtifactError::Unreadable { .. } => "unreadable",
        }
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
#[error("the repository cannot be named for artifact reads: {reason}")]
pub struct RepositoryUnavailable {
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct ObjectReader {
    repository: PathBuf,
    local: LocalPaths,
}

impl ObjectReader {
    pub fn new(repository: &Path) -> Result<ObjectReader, RepositoryUnavailable> {
        let canonical = repository
            .canonicalize()
            .map_err(|error| RepositoryUnavailable {
                reason: error.to_string(),
            })?;
        Ok(ObjectReader {
            local: LocalPaths::of(&[repository, &canonical]),
            repository: canonical,
        })
    }

    pub fn accept(&self, output: &OutputBinding) -> Result<Vec<ResolvedArtifact>, ArtifactError> {
        if output.artifacts.is_empty() {
            return Err(ArtifactError::NoArtifacts);
        }
        output
            .artifacts
            .iter()
            .map(|reference| self.resolve(reference))
            .collect()
    }

    pub fn resolve(&self, reference: &ArtifactRef) -> Result<ResolvedArtifact, ArtifactError> {
        let object = &reference.object;
        let kind = reference.kind.as_str();
        if !self.exists(object)? {
            return Err(ArtifactError::Missing {
                object: object.clone(),
                kind,
            });
        }
        let found = self.text(object, &["cat-file", "-t"])?;
        let expected = reference.kind.object_type();
        if found != expected {
            return Err(ArtifactError::WrongType {
                object: object.clone(),
                kind,
                expected,
                found,
            });
        }
        let told = self.text(object, &["cat-file", "-s"])?;
        let size = told
            .parse::<u64>()
            .map_err(|_| self.unreadable(object, &told))?;
        let limit = reference.kind.limit();
        if size > limit as u64 {
            return Err(ArtifactError::Oversize {
                object: object.clone(),
                kind,
                size,
                limit,
            });
        }
        let content = self.content(object, expected)?;
        if content.len() as u64 != size {
            return Err(self.unreadable(
                object,
                &format!("git told {size} bytes and gave {}", content.len()),
            ));
        }
        let digest = artifact_digest(reference.kind, &content);
        if digest != reference.digest {
            return Err(ArtifactError::DigestMismatch {
                object: object.clone(),
                kind,
                expected: reference.digest,
                found: digest,
            });
        }
        match reference.kind {
            ArtifactKind::Json => serde_json::from_slice(&content)
                .map(ResolvedArtifact::Json)
                .map_err(|error| ArtifactError::MalformedJson {
                    object: object.clone(),
                    reason: error.to_string(),
                }),
            ArtifactKind::Candidate => Ok(ResolvedArtifact::Candidate {
                commit: object.clone(),
            }),
            ArtifactKind::Evidence => Ok(ResolvedArtifact::Evidence(content)),
        }
    }

    fn exists(&self, object: &ObjectId) -> Result<bool, ArtifactError> {
        let output = self.git(object, &["cat-file", "-e"])?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) if output.stderr.is_empty() => Ok(false),
            _ => Err(self.unreadable(object, &failure(&output))),
        }
    }

    fn text(&self, object: &ObjectId, args: &[&str]) -> Result<String, ArtifactError> {
        let bytes = self.stdout(object, args)?;
        Ok(String::from_utf8_lossy(&bytes).trim().to_string())
    }

    fn content(&self, object: &ObjectId, object_type: &str) -> Result<Vec<u8>, ArtifactError> {
        self.stdout(object, &["cat-file", object_type])
    }

    fn stdout(&self, object: &ObjectId, args: &[&str]) -> Result<Vec<u8>, ArtifactError> {
        let output = self.git(object, args)?;
        match output.status.success() {
            true => Ok(output.stdout),
            false => Err(self.unreadable(object, &failure(&output))),
        }
    }

    fn git(&self, object: &ObjectId, args: &[&str]) -> Result<Output, ArtifactError> {
        repository_command(&self.repository)
            .args(args)
            .arg(object.as_str())
            .output()
            .map_err(|error| self.unreadable(object, &error.to_string()))
    }

    fn paths(&self) -> LocalPaths {
        let directories = git_directories(&self.repository);
        let named: Vec<&Path> = directories.iter().map(PathBuf::as_path).collect();
        self.local.with(&named)
    }

    fn unreadable(&self, object: &ObjectId, reason: &str) -> ArtifactError {
        ArtifactError::Unreadable {
            object: object.clone(),
            reason: format!(
                "git cat-file failed: {}",
                self.paths().redact(reason.trim())
            ),
        }
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum WriteError {
    #[error("a {kind} artifact is a Git commit, so it is not written as a blob")]
    NotABlob { kind: &'static str },

    #[error("the {kind} artifact holds {size} bytes; the limit is {limit} bytes")]
    Oversize {
        kind: &'static str,
        size: usize,
        limit: usize,
    },

    #[error("`{0}` cannot name a file of a candidate tree: write one non-empty path segment")]
    FileName(String),

    #[error("a candidate tree holds only blob artifacts, and `{name}` names a {kind} artifact")]
    NotAFile { name: String, kind: &'static str },

    #[error("git {operation} could not write: {reason}")]
    Unwritable {
        operation: &'static str,
        reason: String,
    },
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum HarvestError {
    #[error("the workspace was cut from {cut}, and the declared base is {base}")]
    Unbased { base: ObjectId, cut: String },

    #[error("the files of the workspace cannot be listed")]
    Unlisted,

    #[error("`{0}` lies under a link or outside the workspace, so it is not harvested")]
    UnderLink(String),

    #[error("`{0}` is neither a file nor a link, so a candidate cannot hold it")]
    UnknownKind(String),

    #[error("`{path}` exceeds the {bound} harvest limit of {limit} bytes")]
    Oversize {
        path: String,
        bound: &'static str,
        limit: u64,
    },

    #[error("`{path}` cannot be read: {kind}")]
    Unread { path: String, kind: String },

    #[error("git {0} could not write the candidate")]
    Unwritten(&'static str),

    #[error("the harvested tree cannot become a candidate: {0}")]
    Unbuilt(String),
}

impl From<WriteError> for HarvestError {
    fn from(error: WriteError) -> HarvestError {
        match error {
            WriteError::Unwritable { operation, .. } => HarvestError::Unwritten(operation),
            other => HarvestError::Unbuilt(other.to_string()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ObjectWriter {
    repository: PathBuf,
    local: LocalPaths,
}

impl ObjectWriter {
    pub fn new(repository: &Path) -> Result<ObjectWriter, RepositoryUnavailable> {
        let canonical = repository
            .canonicalize()
            .map_err(|error| RepositoryUnavailable {
                reason: error.to_string(),
            })?;
        Ok(ObjectWriter {
            local: LocalPaths::of(&[repository, &canonical]),
            repository: canonical,
        })
    }

    pub fn blob(&self, kind: ArtifactKind, content: &[u8]) -> Result<ArtifactRef, WriteError> {
        if kind == ArtifactKind::Candidate {
            return Err(WriteError::NotABlob {
                kind: kind.as_str(),
            });
        }
        bounded(kind, content.len())?;
        let object = self.object("hash-object", &["hash-object", "-w", "--stdin"], content)?;
        Ok(ArtifactRef {
            object,
            digest: artifact_digest(kind, content),
            kind,
        })
    }

    pub fn candidate(
        &self,
        files: &[(&str, &ArtifactRef)],
        message: &str,
    ) -> Result<ArtifactRef, WriteError> {
        let mut listing = String::new();
        for (name, artifact) in files {
            let legal = !name.is_empty()
                && !matches!(*name, "." | "..")
                && !name.contains('/')
                && !name.chars().any(char::is_control);
            if !legal {
                return Err(WriteError::FileName(name.to_string()));
            }
            if artifact.kind == ArtifactKind::Candidate {
                return Err(WriteError::NotAFile {
                    name: name.to_string(),
                    kind: artifact.kind.as_str(),
                });
            }
            listing.push_str(&format!("100644 blob {}\t{name}\n", artifact.object));
        }
        let tree = self.object("mktree", &["mktree"], listing.as_bytes())?;
        let commit = self.object(
            "commit-tree",
            &["commit-tree", "--no-gpg-sign", tree.as_str(), "-m", message],
            &[],
        )?;
        let raw = self.output("cat-file", &["cat-file", "commit", commit.as_str()], &[])?;
        bounded(ArtifactKind::Candidate, raw.len())?;
        Ok(ArtifactRef {
            object: commit,
            digest: artifact_digest(ArtifactKind::Candidate, &raw),
            kind: ArtifactKind::Candidate,
        })
    }

    pub fn commit(
        &self,
        parent: &ObjectId,
        files: &[TreeFile],
        message: &str,
    ) -> Result<ArtifactRef, WriteError> {
        let mut root = Directory::default();
        for file in files {
            let blob = self.object(
                "hash-object",
                &["hash-object", "-w", "--no-filters", "--stdin"],
                &file.content,
            )?;
            root.insert(&file.path, file.mode, blob)?;
        }
        let tree = self.tree(&root)?;
        let commit = self.object(
            "commit-tree",
            &[
                "commit-tree",
                "--no-gpg-sign",
                tree.as_str(),
                "-p",
                parent.as_str(),
                "-m",
                message,
            ],
            &[],
        )?;
        let raw = self.output("cat-file", &["cat-file", "commit", commit.as_str()], &[])?;
        bounded(ArtifactKind::Candidate, raw.len())?;
        Ok(ArtifactRef {
            object: commit,
            digest: artifact_digest(ArtifactKind::Candidate, &raw),
            kind: ArtifactKind::Candidate,
        })
    }

    pub fn harvest(
        &self,
        base: &ObjectId,
        workspace: &Workspace,
        bounds: HarvestBounds,
        message: &str,
    ) -> Result<ArtifactRef, HarvestError> {
        if workspace.cut_from() != base.as_str() {
            return Err(HarvestError::Unbased {
                base: base.clone(),
                cut: workspace.cut_from().to_string(),
            });
        }
        let root = workspace
            .root()
            .canonicalize()
            .map_err(|_| HarvestError::Unlisted)?;
        let mut files = Vec::new();
        let mut total: u64 = 0;
        for path in workspace.list().map_err(|_| HarvestError::Unlisted)? {
            let Some(file) = harvested(&root, &path, bounds.file_bytes.get())? else {
                continue;
            };
            total = total.saturating_add(file.content.len() as u64);
            if total > bounds.total_bytes.get() {
                return Err(HarvestError::Oversize {
                    path: path.as_str().to_string(),
                    bound: "total",
                    limit: bounds.total_bytes.get(),
                });
            }
            files.push(file);
        }
        Ok(self.commit(base, &files, message)?)
    }

    fn tree(&self, directory: &Directory) -> Result<ObjectId, WriteError> {
        let mut listing = Vec::new();
        for (name, entry) in &directory.entries {
            let (mode, kind, object) = match entry {
                Entry::File(mode, object) => (mode.as_str(), "blob", object.clone()),
                Entry::Directory(inner) => (TREE_MODE, "tree", self.tree(inner)?),
            };
            listing.extend_from_slice(format!("{mode} {kind} {object}\t{name}").as_bytes());
            listing.push(0);
        }
        self.object("mktree", &["mktree", "-z"], &listing)
    }

    fn object(
        &self,
        operation: &'static str,
        args: &[&str],
        stdin: &[u8],
    ) -> Result<ObjectId, WriteError> {
        let stdout = self.output(operation, args, stdin)?;
        let text = String::from_utf8_lossy(&stdout).trim().to_string();
        ObjectId::parse(&text)
            .map_err(|_| self.unwritable(operation, &format!("git answered `{text}`")))
    }

    fn output(
        &self,
        operation: &'static str,
        args: &[&str],
        stdin: &[u8],
    ) -> Result<Vec<u8>, WriteError> {
        use std::io::Write;
        let mut child = repository_command(&self.repository)
            .args(args)
            .envs(IDENTITY)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| self.unwritable(operation, &error.to_string()))?;
        if let Some(mut input) = child.stdin.take() {
            input
                .write_all(stdin)
                .map_err(|error| self.unwritable(operation, &error.to_string()))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|error| self.unwritable(operation, &error.to_string()))?;
        match output.status.success() {
            true => Ok(output.stdout),
            false => Err(self.unwritable(operation, &failure(&output))),
        }
    }

    fn paths(&self) -> LocalPaths {
        let directories = git_directories(&self.repository);
        let named: Vec<&Path> = directories.iter().map(PathBuf::as_path).collect();
        self.local.with(&named)
    }

    fn unwritable(&self, operation: &'static str, reason: &str) -> WriteError {
        WriteError::Unwritable {
            operation,
            reason: self.paths().redact(reason.trim()),
        }
    }
}

const TREE_MODE: &str = "040000";

pub(crate) fn harvested(
    root: &Path,
    path: &WorkspacePath,
    limit: u64,
) -> Result<Option<TreeFile>, HarvestError> {
    use std::io::Read;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let named = || path.as_str().to_string();
    let unread = |error: std::io::Error| HarvestError::Unread {
        path: named(),
        kind: error.kind().to_string(),
    };
    let oversize = || HarvestError::Oversize {
        path: named(),
        bound: "file",
        limit,
    };
    let relative = Path::new(path.as_str());
    let parent = root.join(relative.parent().unwrap_or(Path::new("")));
    match parent.canonicalize() {
        Ok(real) if real == parent => {}
        Ok(_) => return Err(HarvestError::UnderLink(named())),
        Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(other) => return Err(unread(other)),
    }
    let source = root.join(relative);
    let kind = match source.symlink_metadata() {
        Ok(kind) => kind,
        Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(other) => return Err(unread(other)),
    };
    let (mode, content) = if kind.is_symlink() {
        let link = std::fs::read_link(&source).map_err(unread)?;
        (FileMode::Link, link.into_os_string().into_vec())
    } else if kind.is_file() {
        let mut opened = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&source)
            .map_err(unread)?;
        let opened_kind = opened.metadata().map_err(unread)?;
        if !opened_kind.is_file() {
            return Err(HarvestError::UnknownKind(named()));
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
        return Err(HarvestError::UnknownKind(named()));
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileMode {
    Regular,
    Executable,
    Link,
}

impl FileMode {
    pub fn as_str(self) -> &'static str {
        match self {
            FileMode::Regular => "100644",
            FileMode::Executable => "100755",
            FileMode::Link => "120000",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeFile {
    pub path: String,
    pub mode: FileMode,
    pub content: Vec<u8>,
}

#[derive(Default)]
struct Directory {
    entries: std::collections::BTreeMap<String, Entry>,
}

enum Entry {
    File(FileMode, ObjectId),
    Directory(Directory),
}

impl Directory {
    fn insert(&mut self, path: &str, mode: FileMode, object: ObjectId) -> Result<(), WriteError> {
        let unnamed = || WriteError::FileName(path.to_string());
        let mut segments = path.split('/').peekable();
        let mut directory = self;
        while let Some(segment) = segments.next() {
            if segment.is_empty() || matches!(segment, "." | "..") {
                return Err(unnamed());
            }
            if segments.peek().is_none() {
                return match directory.entries.contains_key(segment) {
                    true => Err(unnamed()),
                    false => {
                        directory
                            .entries
                            .insert(segment.to_string(), Entry::File(mode, object));
                        Ok(())
                    }
                };
            }
            let entry = directory
                .entries
                .entry(segment.to_string())
                .or_insert_with(|| Entry::Directory(Directory::default()));
            directory = match entry {
                Entry::Directory(inner) => inner,
                Entry::File(..) => return Err(unnamed()),
            };
        }
        Err(unnamed())
    }
}

fn bounded(kind: ArtifactKind, size: usize) -> Result<(), WriteError> {
    match size > kind.limit() {
        true => Err(WriteError::Oversize {
            kind: kind.as_str(),
            size,
            limit: kind.limit(),
        }),
        false => Ok(()),
    }
}
