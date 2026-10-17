use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use fiddle_core::Digest;
use serde_json::Value;

use super::record::OutputBinding;
use crate::git::publish::is_object_name;

pub const ARTIFACT_DOMAIN: &str = "artifact";
pub const MAX_JSON_BYTES: usize = 1024 * 1024;
pub const MAX_EVIDENCE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CANDIDATE_BYTES: usize = 64 * 1024;

const SCRUBBED_ENVIRONMENT: [&str; 4] = [
    "GIT_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
];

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

    #[error("the artifact {object} cannot be read from {repository}: {reason}")]
    Unreadable {
        object: ObjectId,
        repository: PathBuf,
        reason: String,
    },
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
#[error("the repository {repository} cannot be named for artifact reads: {reason}")]
pub struct RepositoryUnavailable {
    pub repository: PathBuf,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct ObjectReader {
    repository: PathBuf,
}

impl ObjectReader {
    pub fn new(repository: &Path) -> Result<ObjectReader, RepositoryUnavailable> {
        let canonical = repository
            .canonicalize()
            .map_err(|error| RepositoryUnavailable {
                repository: repository.to_path_buf(),
                reason: error.to_string(),
            })?;
        Ok(ObjectReader {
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
            _ => Err(self.unreadable(object, &String::from_utf8_lossy(&output.stderr))),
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
            false => Err(self.unreadable(object, &String::from_utf8_lossy(&output.stderr))),
        }
    }

    fn git(&self, object: &ObjectId, args: &[&str]) -> Result<Output, ArtifactError> {
        let mut command = Command::new("git");
        command
            .arg("--no-replace-objects")
            .args(args)
            .arg(object.as_str())
            .current_dir(&self.repository);
        for variable in SCRUBBED_ENVIRONMENT {
            command.env_remove(variable);
        }
        command.env("GIT_NO_LAZY_FETCH", "1");
        if let Some(parent) = self.repository.parent() {
            command.env("GIT_CEILING_DIRECTORIES", parent);
        }
        command
            .output()
            .map_err(|error| self.unreadable(object, &error.to_string()))
    }

    fn unreadable(&self, object: &ObjectId, reason: &str) -> ArtifactError {
        ArtifactError::Unreadable {
            object: object.clone(),
            repository: self.repository.clone(),
            reason: reason.trim().to_string(),
        }
    }
}
