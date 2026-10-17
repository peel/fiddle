use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use fiddle_core::{Digest, WorkKey};

use super::artifact::{ArtifactError, ArtifactKind, ObjectId, ObjectReader};
use super::record::{CompareResult, OutputBinding, RecordError, RecordHead, WorkRecord};
use crate::git::publish::{rejected_reason, validate_branch};
use crate::git::repository_command;

const RECORD_FILE: &str = "record.json";
const ARTIFACT_DIRECTORY: &str = "artifacts";
const OBSERVED_PREFIX: &str = "refs/fiddle/observed";
const IDENTITY: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "fiddle"),
    ("GIT_AUTHOR_EMAIL", "fiddle@localhost"),
    ("GIT_AUTHOR_DATE", "@0 +0000"),
    ("GIT_COMMITTER_NAME", "fiddle"),
    ("GIT_COMMITTER_EMAIL", "fiddle@localhost"),
    ("GIT_COMMITTER_DATE", "@0 +0000"),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Redirect {
    GitDir,
    CommonDir,
    Alternates,
}

impl std::fmt::Display for Redirect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Redirect::GitDir => "git directory",
            Redirect::CommonDir => "common directory",
            Redirect::Alternates => "object alternates",
        })
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum StoreError {
    #[error("the record repository {repository} cannot be opened: {reason}")]
    RepositoryUnavailable { repository: PathBuf, reason: String },

    #[error(
        "the record repository {repository} takes its {through} from another repository, \
         so the store cannot prove that it holds what it records"
    )]
    Redirected {
        repository: PathBuf,
        through: Redirect,
    },

    #[error("the record namespace `{namespace}` was refused: {reason}")]
    InvalidNamespace { namespace: String, reason: String },

    #[error("the remote `{0}` was refused: name a remote or a URL that does not begin with `-`")]
    InvalidRemote(String),

    #[error(
        "a record of work {} cannot be read or stored as work {}",
        .found.as_str(),
        .expected.as_str()
    )]
    ForeignRecord { expected: WorkKey, found: WorkKey },

    #[error("the expected revision {revision} is not a record of this work: {reason}")]
    Predecessor { revision: String, reason: String },

    #[error(transparent)]
    Record(#[from] RecordError),

    #[error(transparent)]
    Artifact(#[from] ArtifactError),

    #[error("the {collection} entry {id} differs between the stored record and this update")]
    EntryConflict {
        collection: &'static str,
        id: Digest,
    },

    #[error(
        "the remote refused {record_ref} for a reason other than a stale expectation: {reason}"
    )]
    Rejected { record_ref: String, reason: String },

    #[error("git {operation} failed in {repository}: {reason}")]
    Unavailable {
        operation: &'static str,
        repository: PathBuf,
        reason: String,
    },
}

#[derive(Debug)]
pub struct RecordStore {
    repository: PathBuf,
    remote: String,
    namespace: String,
    work: WorkKey,
    reader: ObjectReader,
}

impl RecordStore {
    pub fn open(
        repository: &Path,
        remote: &str,
        namespace: &str,
        work: WorkKey,
    ) -> Result<RecordStore, StoreError> {
        validate_branch(namespace).map_err(|error| StoreError::InvalidNamespace {
            namespace: namespace.to_string(),
            reason: error.to_string(),
        })?;
        if remote.is_empty() || remote.starts_with('-') || remote.contains(['\0', '\n']) {
            return Err(StoreError::InvalidRemote(remote.to_string()));
        }
        let unavailable = |reason: String| StoreError::RepositoryUnavailable {
            repository: repository.to_path_buf(),
            reason,
        };
        let canonical = repository
            .canonicalize()
            .map_err(|error| unavailable(error.to_string()))?;
        refuse_redirects(&canonical)?;
        let reader =
            ObjectReader::new(&canonical).map_err(|error| unavailable(error.reason.clone()))?;
        Ok(RecordStore {
            repository: canonical,
            remote: remote.to_string(),
            namespace: namespace.to_string(),
            work,
            reader,
        })
    }

    pub fn record_ref(&self) -> String {
        format!("refs/heads/{}/{}", self.namespace, self.work.as_str())
    }

    fn observed_ref(&self) -> String {
        format!(
            "{OBSERVED_PREFIX}/{}/{}",
            self.namespace,
            self.work.as_str()
        )
    }

    pub fn read(&self) -> Result<Option<RecordHead>, StoreError> {
        if self.remote_head()?.is_none() {
            return Ok(None);
        }
        let refspec = format!("+{}:{}", self.record_ref(), self.observed_ref());
        self.succeed(
            "fetch",
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--refmap=",
                &self.remote,
                &refspec,
            ],
            None,
        )?;
        let observed = format!("{}^{{commit}}", self.observed_ref());
        let revision = self.text(
            "rev-parse",
            &["rev-parse", "--verify", "--end-of-options", &observed],
            None,
        )?;
        let record = self.record_at(&revision)?;
        Ok(Some(RecordHead { revision, record }))
    }

    pub fn compare_store(
        &self,
        expected: Option<&str>,
        record: &WorkRecord,
    ) -> Result<CompareResult, StoreError> {
        self.own(record)?;
        let encoded = record.encode()?;
        let predecessor = expected
            .map(|revision| self.predecessor(revision))
            .transpose()?;
        for output in &record.outputs {
            self.reader.accept(output)?;
        }
        let has_candidates = record
            .outputs
            .iter()
            .flat_map(|output| &output.artifacts)
            .any(|artifact| artifact.kind == ArtifactKind::Candidate);
        let first_parent = match (predecessor, has_candidates) {
            (None, true) => Some(self.genesis()?),
            (predecessor, _) => predecessor,
        };
        let commit = self.record_commit(first_parent.as_ref(), &record.outputs, &encoded)?;
        self.publish(expected, &commit, record)
    }

    fn genesis(&self) -> Result<ObjectId, StoreError> {
        let empty = WorkRecord {
            schema: super::record::RECORD_SCHEMA.to_string(),
            work: self.work.clone(),
            generations: vec![],
            outputs: vec![],
            leases: vec![],
            reservations: vec![],
            claims: vec![],
        };
        let commit = self.record_commit(None, &[], &empty.encode()?)?;
        ObjectId::parse(&commit).map_err(|error| self.failed("commit-tree", error.to_string()))
    }

    fn own(&self, record: &WorkRecord) -> Result<(), StoreError> {
        match record.work == self.work {
            true => Ok(()),
            false => Err(StoreError::ForeignRecord {
                expected: self.work.clone(),
                found: record.work.clone(),
            }),
        }
    }

    fn predecessor(&self, revision: &str) -> Result<ObjectId, StoreError> {
        let refuse = |reason: String| StoreError::Predecessor {
            revision: revision.to_string(),
            reason,
        };
        let object = ObjectId::parse(revision).map_err(|error| refuse(error.to_string()))?;
        self.record_at(object.as_str())
            .map_err(|error| refuse(error.to_string()))?;
        Ok(object)
    }

    fn record_at(&self, revision: &str) -> Result<WorkRecord, StoreError> {
        let path = format!("{revision}:{RECORD_FILE}");
        let bytes = self.succeed("cat-file", &["cat-file", "blob", &path], None)?;
        let record = WorkRecord::decode(&bytes)?;
        self.own(&record)?;
        Ok(record)
    }

    fn record_commit(
        &self,
        predecessor: Option<&ObjectId>,
        outputs: &[OutputBinding],
        encoded: &[u8],
    ) -> Result<String, StoreError> {
        let artifacts = outputs.iter().flat_map(|output| &output.artifacts);
        let blobs: BTreeSet<&ObjectId> = artifacts
            .clone()
            .filter(|artifact| artifact.kind != ArtifactKind::Candidate)
            .map(|artifact| &artifact.object)
            .collect();
        let candidates: BTreeSet<&ObjectId> = artifacts
            .filter(|artifact| artifact.kind == ArtifactKind::Candidate)
            .map(|artifact| &artifact.object)
            .collect();

        let record_blob = self.text(
            "hash-object",
            &["hash-object", "-w", "--stdin"],
            Some(encoded),
        )?;
        let mut root = format!("100644 blob {record_blob}\t{RECORD_FILE}\n");
        if !blobs.is_empty() {
            let listing: String = blobs
                .iter()
                .map(|object| format!("100644 blob {object}\t{object}\n"))
                .collect();
            let subtree = self.text("mktree", &["mktree"], Some(listing.as_bytes()))?;
            root.push_str(&format!("040000 tree {subtree}\t{ARTIFACT_DIRECTORY}\n"));
        }
        let tree = self.text("mktree", &["mktree"], Some(root.as_bytes()))?;

        let message = format!("fiddle record {}", self.work.as_str());
        let mut args = vec![
            "commit-tree",
            "--no-gpg-sign",
            tree.as_str(),
            "-m",
            &message,
        ];
        for parent in predecessor.into_iter().chain(candidates) {
            args.extend(["-p", parent.as_str()]);
        }
        self.text("commit-tree", &args, None)
    }

    fn publish(
        &self,
        expected: Option<&str>,
        commit: &str,
        record: &WorkRecord,
    ) -> Result<CompareResult, StoreError> {
        let record_ref = self.record_ref();
        let lease = format!("--force-with-lease={record_ref}:{}", expected.unwrap_or(""));
        let refspec = format!("{commit}:{record_ref}");
        let output = self.git(
            "push",
            &[
                "push",
                "--porcelain",
                "--no-verify",
                &lease,
                &self.remote,
                &refspec,
            ],
            None,
        )?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let updated = stdout.lines().any(|line| {
            let mut fields = line.split('\t');
            matches!(fields.next(), Some(" " | "*" | "+")) && fields.next() == Some(&refspec)
        });
        if output.status.success() && updated {
            return Ok(CompareResult::Stored(RecordHead {
                revision: commit.to_string(),
                record: record.clone(),
            }));
        }
        let rejected = rejected_reason(&stdout);
        if !output.status.success() && rejected.is_none() {
            return Err(self.unavailable("push", &output));
        }
        let current = self.remote_head()?;
        if current.as_deref() != expected {
            return Ok(CompareResult::Conflict { current });
        }
        match rejected {
            Some(reason) => Err(StoreError::Rejected { record_ref, reason }),
            None => Err(self.failed(
                "push",
                format!("git answered without updating {record_ref}: {stdout}"),
            )),
        }
    }

    fn remote_head(&self) -> Result<Option<String>, StoreError> {
        let record_ref = self.record_ref();
        let output = self.git(
            "ls-remote",
            &["ls-remote", "--exit-code", &self.remote, &record_ref],
            None,
        )?;
        match output.status.code() {
            Some(2) => return Ok(None),
            Some(0) => {}
            _ => return Err(self.unavailable("ls-remote", &output)),
        }
        let listing = String::from_utf8_lossy(&output.stdout);
        let head = listing
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, name)| *name == record_ref);
        match head {
            None => Ok(None),
            Some((object, _)) => ObjectId::parse(object)
                .map(|object| Some(object.to_string()))
                .map_err(|error| self.failed("ls-remote", error.to_string())),
        }
    }

    fn text(
        &self,
        operation: &'static str,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> Result<String, StoreError> {
        let bytes = self.succeed(operation, args, input)?;
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        match ObjectId::parse(&text) {
            Ok(object) => Ok(object.to_string()),
            Err(_) => Err(self.failed(
                operation,
                format!("git answered `{text}`, not an object name"),
            )),
        }
    }

    fn succeed(
        &self,
        operation: &'static str,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> Result<Vec<u8>, StoreError> {
        let output = self.git(operation, args, input)?;
        match output.status.success() {
            true => Ok(output.stdout),
            false => Err(self.unavailable(operation, &output)),
        }
    }

    fn git(
        &self,
        operation: &'static str,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> Result<Output, StoreError> {
        let mut command = repository_command(&self.repository);
        command
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .envs(IDENTITY)
            .stdin(match input {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| self.failed(operation, error.to_string()))?;
        if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
            stdin
                .write_all(bytes)
                .map_err(|error| self.failed(operation, error.to_string()))?;
        }
        child
            .wait_with_output()
            .map_err(|error| self.failed(operation, error.to_string()))
    }

    fn unavailable(&self, operation: &'static str, output: &Output) -> StoreError {
        let reason = match output.status.code() {
            Some(code) => format!(
                "exit {code}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            None => "git was killed before it answered".to_string(),
        };
        self.failed(operation, reason)
    }

    fn failed(&self, operation: &'static str, reason: String) -> StoreError {
        StoreError::Unavailable {
            operation,
            repository: self.repository.clone(),
            reason,
        }
    }
}

fn refuse_redirects(repository: &Path) -> Result<(), StoreError> {
    let unavailable = |reason: String| StoreError::RepositoryUnavailable {
        repository: repository.to_path_buf(),
        reason,
    };
    let redirected = |through| StoreError::Redirected {
        repository: repository.to_path_buf(),
        through,
    };
    let output = repository_command(repository)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ])
        .output()
        .map_err(|error| unavailable(error.to_string()))?;
    if !output.status.success() {
        return Err(unavailable(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    let directories: Vec<PathBuf> = listing
        .lines()
        .map(|line| Path::new(line).canonicalize())
        .collect::<Result<_, _>>()
        .map_err(|error| unavailable(error.to_string()))?;
    let [git_dir, common_dir] = directories.as_slice() else {
        return Err(unavailable(format!("git rev-parse answered `{listing}`")));
    };
    let own = repository.join(".git");
    if *git_dir != own && git_dir != repository {
        return Err(redirected(Redirect::GitDir));
    }
    if common_dir != git_dir {
        return Err(redirected(Redirect::CommonDir));
    }
    match std::fs::read_to_string(git_dir.join("objects/info/alternates")) {
        Ok(text) if !text.trim().is_empty() => Err(redirected(Redirect::Alternates)),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(unavailable(error.to_string())),
    }
}

pub fn merge_disjoint(current: &WorkRecord, ours: &WorkRecord) -> Result<WorkRecord, StoreError> {
    if current.work != ours.work {
        return Err(StoreError::ForeignRecord {
            expected: current.work.clone(),
            found: ours.work.clone(),
        });
    }
    let mut merged = current.clone();
    union(
        &mut merged.generations,
        &ours.generations,
        "generation",
        |entry| entry.id.0,
    )?;
    union(
        &mut merged.outputs,
        &ours.outputs,
        "output",
        OutputBinding::id,
    )?;
    union(&mut merged.leases, &ours.leases, "lease", |entry| {
        entry.generation.0
    })?;
    union(
        &mut merged.reservations,
        &ours.reservations,
        "reservation",
        |entry| entry.id,
    )?;
    union(&mut merged.claims, &ours.claims, "claim", |entry| entry.id)?;
    Ok(merged)
}

fn union<T: Clone + PartialEq>(
    into: &mut Vec<T>,
    from: &[T],
    collection: &'static str,
    id: impl Fn(&T) -> Digest,
) -> Result<(), StoreError> {
    for entry in from {
        let key = id(entry);
        match into.iter().find(|existing| id(existing) == key) {
            Some(existing) if existing == entry => {}
            Some(_) => {
                return Err(StoreError::EntryConflict {
                    collection,
                    id: key,
                })
            }
            None => into.push(entry.clone()),
        }
    }
    Ok(())
}
