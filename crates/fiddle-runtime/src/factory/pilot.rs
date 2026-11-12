use std::path::{Component, Path, PathBuf};
use std::process::Command;

use fiddle_core::{InvocationRef, RequestKey, WorkKey};
use serde::Deserialize;

use super::artifact::ObjectId;
use super::comparison::Corpus;
use super::evaluation::{self, Oracle, Validator};
use crate::workspace::WorkspacePath;

pub const PROJECT: &str = "fiddle-pilot";
pub const CORPUS_SCHEMA: &str = "fiddle.profile-pilot-corpus.v1";
pub const ORACLE_ROOT: &str = "fiddle/acceptance";

const IDENTITY: &str = "fiddle pilot";
const EMAIL: &str = "pilot@fiddle.invalid";
const DATE: &str = "2026-01-01T00:00:00+00:00";
const MESSAGE: &str = "pilot fixture";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Fixture {
    pub root: PathBuf,
    pub tree: String,
    pub oracle: String,
    pub input: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pinned {
    pub base: ObjectId,
    pub request: RequestKey,
    pub input: String,
    pub corpus: Corpus,
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum PinError {
    #[error("the fixture path `{0}` is not a plain relative path inside the fixture")]
    Escapes(String),

    #[error("the fixture file `{path}` cannot be read: {reason}")]
    Unreadable { path: String, reason: String },

    #[error("git {step} failed while the fixture was built: {reason}")]
    Git { step: &'static str, reason: String },

    #[error("the case `{case}` has no work identity: {reason}")]
    Identity { case: String, reason: String },

    #[error("the acceptance oracle cannot be pinned: {0}")]
    Oracle(String),

    #[error("the corpus file is not a {CORPUS_SCHEMA} document: {0}")]
    CorpusFile(String),

    #[error("the corpus file names no case `{0}`")]
    NoCase(String),

    #[error("the corpus file pins case `{0}` without provenance")]
    NoProvenance(String),
}

pub fn pin(
    fixture: &Fixture,
    repository: &Path,
    case: &str,
    validator: &Validator,
) -> Result<Pinned, PinError> {
    let base = materialize(fixture, repository)?;
    let input = read(&fixture.root, &fixture.input)?;
    let request = request(case, &input)?;
    let oracle = Oracle {
        base: base.clone(),
        root: WorkspacePath::parse(ORACLE_ROOT)
            .map_err(|error| PinError::Oracle(error.to_string()))?,
    };
    let rules = evaluation::rules(repository, &oracle)
        .map_err(|error| PinError::Oracle(error.to_string()))?;
    let digest = validator
        .digest()
        .map_err(|error| PinError::Oracle(error.to_string()))?;
    Ok(Pinned {
        corpus: Corpus::of(&base, &request, rules, digest),
        base,
        request,
        input,
    })
}

pub fn request(case: &str, input: &str) -> Result<RequestKey, PinError> {
    let refused = |reason: String| PinError::Identity {
        case: case.to_string(),
        reason,
    };
    let invocation = format!("scheduled:pilot-{case}")
        .parse::<InvocationRef>()
        .map_err(|error| refused(error.to_string()))?;
    let work = WorkKey::derive(PROJECT, &invocation).map_err(|error| refused(error.to_string()))?;
    RequestKey::derive(&work, input, &[], &[]).map_err(|error| refused(error.to_string()))
}

pub fn materialize(fixture: &Fixture, repository: &Path) -> Result<ObjectId, PinError> {
    let tree = inside(&fixture.root, &fixture.tree)?;
    let oracle = inside(&fixture.root, &fixture.oracle)?;
    std::fs::create_dir_all(repository).map_err(|error| PinError::Git {
        step: "init",
        reason: error.kind().to_string(),
    })?;
    git(
        repository,
        "init",
        &["init", "-q", "--template=", "-b", "main"],
    )?;
    for source in [&tree, &oracle] {
        copied(source, repository)?;
    }
    git(repository, "add", &["add", "-A"])?;
    git(
        repository,
        "commit",
        &["commit", "-q", "--no-verify", "-m", MESSAGE],
    )?;
    let head = git(repository, "rev-parse", &["rev-parse", "HEAD"])?;
    ObjectId::parse(head.trim()).map_err(|error| PinError::Git {
        step: "rev-parse",
        reason: error.to_string(),
    })
}

fn git(repository: &Path, step: &'static str, args: &[&str]) -> Result<String, PinError> {
    let ran = Command::new("git")
        .args(args)
        .current_dir(repository)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", IDENTITY)
        .env("GIT_AUTHOR_EMAIL", EMAIL)
        .env("GIT_AUTHOR_DATE", DATE)
        .env("GIT_COMMITTER_NAME", IDENTITY)
        .env("GIT_COMMITTER_EMAIL", EMAIL)
        .env("GIT_COMMITTER_DATE", DATE)
        .output()
        .map_err(|error| PinError::Git {
            step,
            reason: error.kind().to_string(),
        })?;
    if !ran.status.success() {
        return Err(PinError::Git {
            step,
            reason: String::from_utf8_lossy(&ran.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&ran.stdout).into_owned())
}

fn inside(root: &Path, relative: &str) -> Result<PathBuf, PinError> {
    let path = Path::new(relative);
    let plain = !relative.is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    match plain {
        true => Ok(root.join(path)),
        false => Err(PinError::Escapes(relative.to_string())),
    }
}

fn read(root: &Path, relative: &str) -> Result<String, PinError> {
    let path = inside(root, relative)?;
    std::fs::read_to_string(&path).map_err(|error| PinError::Unreadable {
        path: relative.to_string(),
        reason: error.kind().to_string(),
    })
}

fn copied(from: &Path, to: &Path) -> Result<(), PinError> {
    let unreadable = |error: std::io::Error| PinError::Unreadable {
        path: from.display().to_string(),
        reason: error.kind().to_string(),
    };
    for entry in std::fs::read_dir(from).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let target = to.join(entry.file_name());
        match entry.file_type().map_err(unreadable)?.is_dir() {
            true => {
                std::fs::create_dir_all(&target).map_err(unreadable)?;
                copied(&entry.path(), &target)?;
            }
            false => {
                std::fs::copy(entry.path(), &target).map_err(unreadable)?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provenance {
    pub repository: String,
    pub tree: String,
    pub oracle: String,
    pub input: String,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusEntry {
    pub name: String,
    pub corpus: Option<Corpus>,
    #[serde(default)]
    pub gap: Option<String>,
    #[serde(default)]
    pub provenance: Option<Provenance>,
}

impl CorpusEntry {
    pub fn corpus(&self) -> Option<Corpus> {
        self.corpus
    }

    pub fn revision(&self) -> Option<&str> {
        self.provenance
            .as_ref()
            .map(|provenance| provenance.revision.as_str())
    }

    pub fn fixture(&self, root: &Path) -> Result<Fixture, PinError> {
        let provenance = self
            .provenance
            .as_ref()
            .ok_or_else(|| PinError::NoProvenance(self.name.clone()))?;
        Ok(Fixture {
            root: inside(root, &provenance.repository)?,
            tree: provenance.tree.clone(),
            oracle: provenance.oracle.clone(),
            input: provenance.input.clone(),
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusFile {
    pub schema: String,
    pub cases: Vec<CorpusEntry>,
}

impl CorpusFile {
    pub fn read(path: &Path) -> Result<CorpusFile, PinError> {
        let bytes = std::fs::read(path).map_err(|error| PinError::Unreadable {
            path: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            reason: error.kind().to_string(),
        })?;
        let file: CorpusFile = serde_json::from_slice(&bytes)
            .map_err(|error| PinError::CorpusFile(error.to_string()))?;
        if file.schema != CORPUS_SCHEMA {
            return Err(PinError::CorpusFile(format!(
                "its schema is `{}`",
                file.schema
            )));
        }
        Ok(file)
    }

    pub fn case(&self, name: &str) -> Result<&CorpusEntry, PinError> {
        self.cases
            .iter()
            .find(|entry| entry.name == name)
            .ok_or_else(|| PinError::NoCase(name.to_string()))
    }
}
