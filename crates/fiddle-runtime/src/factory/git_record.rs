use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Output;

use fiddle_core::{Digest, WorkKey};
use tokio_util::sync::CancellationToken;

use super::artifact::{
    ArtifactError, ArtifactKind, ArtifactRef, ObjectId, ObjectReader, ResolvedArtifact,
};
use super::record::{CompareResult, OutputBinding, RecordError, RecordHead, SlotEntry, WorkRecord};
use crate::git::publish::{rejected_reason, validate_branch};
use crate::git::{failure, spellings, GitCli, LocalPaths};

const RECORD_FILE: &str = "record.json";
const ARTIFACT_DIRECTORY: &str = "artifacts";
const RECORD_PREFIX: &str = "refs/fiddle/records";
const OBSERVED_PREFIX: &str = "refs/fiddle/observed";
const REDACTED: &str = "[redacted]";
const REACH_PROBE: &str = "record.reach";
const GLOBAL_OPTIONS: [&str; 7] = [
    "--no-replace-objects",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "maintenance.auto=false",
    "-c",
    "gc.auto=0",
];
const PEEKED_REF: &str = "refs/fiddle/peeked";
pub(crate) const IDENTITY: [(&str, &str); 6] = [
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteRule {
    Malformed,
    RemoteHelper,
    Scheme,
    MissingPath,
    FileAuthority,
    HttpsUserInfo,
    PercentEncoding,
    UserName,
    Host,
    RelativePath,
    NetworkPath,
    ScpPath,
    ScpPathWithoutSlash,
    QueryOrFragment,
    UrlRewrite,
    ConfiguredRemote,
}

impl std::fmt::Display for RemoteRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RemoteRule::Malformed => "a remote is not empty, does not begin with `-` and holds no control character",
            RemoteRule::RemoteHelper => "`::` selects a git remote helper, which the store does not run",
            RemoteRule::Scheme => "only https, ssh and file URLs are accepted",
            RemoteRule::MissingPath => "a URL names a repository path after its authority",
            RemoteRule::FileAuthority => "a file URL has an empty authority and an absolute path",
            RemoteRule::HttpsUserInfo => {
                "an https authority holds no user information; offer the credential through the configured token"
            }
            RemoteRule::PercentEncoding => "percent-encoding in the authority or the user name is refused",
            RemoteRule::UserName => "a user name holds only ASCII letters, digits, `.`, `_` and `-`",
            RemoteRule::Host => "a host holds only ASCII letters, digits, `.` and `-`, with an optional numeric port in a URL",
            RemoteRule::RelativePath => "a local repository path is absolute",
            RemoteRule::NetworkPath => "a network-path reference is ambiguous; use an explicit supported URL",
            RemoteRule::ScpPath => "an scp-like path is not empty and holds no `@`",
            RemoteRule::ScpPathWithoutSlash => {
                "an scp-like path holds a `/`, so the remote cannot also be read as a remote name"
            }
            RemoteRule::QueryOrFragment => {
                "an https or ssh path holds no `?` or `#`, which could carry a credential"
            }
            RemoteRule::UrlRewrite => {
                "the repository configures url.*.insteadOf or url.*.pushInsteadOf, which can rewrite the remote"
            }
            RemoteRule::ConfiguredRemote => {
                "the repository configures a remote of this name, whose settings would replace the remote"
            }
        })
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum StoreError {
    #[error("the record repository cannot be opened: {reason}")]
    RepositoryUnavailable { reason: String },

    #[error(
        "the record repository takes its {through} from another repository, \
         so the store cannot prove that it holds what it records"
    )]
    Redirected { through: Redirect },

    #[error("the record namespace `{namespace}` was refused: {reason}")]
    InvalidNamespace { namespace: String, reason: String },

    #[error("the remote `{remote}` was refused by rule {rule:?}: {rule}")]
    InvalidRemote { remote: String, rule: RemoteRule },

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

    #[error("git {operation} failed: {reason}")]
    Unavailable {
        operation: &'static str,
        reason: String,
    },

    #[error(
        "the record repository is a shallow clone, so the store cannot keep a record whose \
         parents are older than its history; check it out with fetch-depth: 0"
    )]
    Shallow,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckedOutput {
    pub binding: OutputBinding,
    pub invalid: Option<String>,
    pub output: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Peeked {
    pub head: RecordHead,
    pub outputs: Vec<CheckedOutput>,
}

#[derive(Clone)]
pub(crate) struct RecordStore {
    repository: PathBuf,
    local: LocalPaths,
    remote: String,
    namespace: String,
    work: WorkKey,
    reader: ObjectReader,
    git: GitCli,
}

impl std::fmt::Debug for RecordStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordStore")
            .field("repository", &self.repository)
            .field("remote", &redacted_remote(&self.remote))
            .field("namespace", &self.namespace)
            .field("work", &self.work.as_str())
            .field("git", &self.git)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
enum Network {
    Local,
    Remote,
}

impl RecordStore {
    pub async fn open(
        repository: &Path,
        remote: &str,
        namespace: &str,
        work: WorkKey,
        git: GitCli,
        cancel: &CancellationToken,
    ) -> Result<RecordStore, StoreError> {
        validate_branch(namespace).map_err(|error| StoreError::InvalidNamespace {
            namespace: namespace.to_string(),
            reason: error.to_string(),
        })?;
        allowed_remote(remote).map_err(|rule| StoreError::InvalidRemote {
            remote: redacted_remote(remote),
            rule,
        })?;
        let unavailable = |reason: String| StoreError::RepositoryUnavailable { reason };
        let canonical = repository
            .canonicalize()
            .map_err(|error| unavailable(error.to_string()))?;
        let reader =
            ObjectReader::new(&canonical).map_err(|error| unavailable(error.reason.clone()))?;
        let mut store = RecordStore {
            local: LocalPaths::of(&[repository, &canonical]),
            repository: canonical,
            remote: remote.to_string(),
            namespace: namespace.to_string(),
            work,
            reader,
            git,
        };
        let directories = store.refuse_redirects(cancel).await?;
        let named: Vec<&Path> = directories.iter().map(PathBuf::as_path).collect();
        store.local = store.local.with(&named);
        store.refuse_rewrites(cancel).await?;
        store.refuse_shallow(cancel).await?;
        Ok(store)
    }

    pub(crate) fn repository(&self) -> &Path {
        &self.repository
    }

    pub(crate) fn spelled_remote(&self) -> String {
        redacted_remote(&self.remote)
    }

    pub fn record_ref(&self) -> String {
        format!("{RECORD_PREFIX}/{}/{}", self.namespace, self.work.as_str())
    }

    fn observed_ref(&self) -> String {
        format!(
            "{OBSERVED_PREFIX}/{}/{}",
            self.namespace,
            self.work.as_str()
        )
    }

    pub async fn read(&self, cancel: &CancellationToken) -> Result<Option<RecordHead>, StoreError> {
        if self.remote_head(cancel).await?.is_none() {
            return Ok(None);
        }
        let refspec = format!("+{}:{}", self.record_ref(), self.observed_ref());
        let fetch = [
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--refmap=",
            &self.remote,
            &refspec,
        ];
        self.succeed("fetch", &fetch, None, Network::Remote, cancel)
            .await?;
        let observed = format!("{}^{{commit}}", self.observed_ref());
        let rev_parse = ["rev-parse", "--verify", "--end-of-options", &observed];
        let revision = self.object("rev-parse", &rev_parse, None, cancel).await?;
        let record = self.record_at(&revision, cancel).await?;
        Ok(Some(RecordHead::new(revision, record)))
    }

    pub(crate) async fn peek(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<Peeked>, StoreError> {
        if self.remote_head(cancel).await?.is_none() {
            return Ok(None);
        }
        let scratch = tempfile::Builder::new()
            .prefix("fiddle-record-peek-")
            .tempdir()
            .map_err(|error| {
                self.failed(
                    "init",
                    format!("cannot create a scratch directory: {}", error.kind()),
                )
            })?;
        let peek = self.scratch(scratch.path())?;
        peek.succeed(
            "init",
            &["init", "--bare", "-q"],
            None,
            Network::Local,
            cancel,
        )
        .await?;
        let refspec = format!("+{}:{PEEKED_REF}", self.record_ref());
        let fetch = [
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--refmap=",
            &self.remote,
            &refspec,
        ];
        peek.succeed("fetch", &fetch, None, Network::Remote, cancel)
            .await?;
        let fetched = format!("{PEEKED_REF}^{{commit}}");
        let rev_parse = ["rev-parse", "--verify", "--end-of-options", &fetched];
        let revision = peek.object("rev-parse", &rev_parse, None, cancel).await?;
        let record = peek.record_at(&revision, cancel).await?;
        let mut outputs = Vec::new();
        for binding in &record.outputs {
            let missing = peek
                .unretained(&revision, &binding.artifacts, cancel)
                .await?;
            let invalid = match missing.is_empty() {
                false => Some(format!(
                    "the record {revision} does not retain {}",
                    missing
                        .iter()
                        .map(|artifact| format!("{} {}", artifact.kind.as_str(), artifact.object))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
                true => peek
                    .reader
                    .accept(binding)
                    .err()
                    .map(|error| error.to_string()),
            };
            outputs.push(CheckedOutput {
                output: if invalid.is_none() {
                    binding.artifacts.iter().find_map(|artifact| {
                        if artifact.kind != ArtifactKind::Json {
                            return None;
                        }
                        match peek.reader.resolve(artifact) {
                            Ok(ResolvedArtifact::Json(value)) => Some(value),
                            _ => None,
                        }
                    })
                } else {
                    None
                },
                binding: binding.clone(),
                invalid,
            });
        }
        Ok(Some(Peeked {
            head: RecordHead::new(revision, record),
            outputs,
        }))
    }

    fn scratch(&self, directory: &Path) -> Result<RecordStore, StoreError> {
        let unavailable = |reason: String| StoreError::RepositoryUnavailable { reason };
        let canonical = directory
            .canonicalize()
            .map_err(|error| unavailable(error.to_string()))?;
        let reader =
            ObjectReader::new(&canonical).map_err(|error| unavailable(error.reason.clone()))?;
        Ok(RecordStore {
            local: LocalPaths::of(&[directory, &canonical]),
            repository: canonical,
            remote: self.remote.clone(),
            namespace: self.namespace.clone(),
            work: self.work.clone(),
            reader,
            git: self.git.clone(),
        })
    }

    pub(crate) async fn reach(
        repository: &Path,
        remote: &str,
        namespace: &str,
        git: GitCli,
        cancel: &CancellationToken,
    ) -> Result<usize, StoreError> {
        let probe = Digest::of_fields(REACH_PROBE, &[namespace.as_bytes()]).to_string();
        let work = WorkKey::parse(&probe).map_err(|error| StoreError::InvalidNamespace {
            namespace: namespace.to_string(),
            reason: error.to_string(),
        })?;
        let store = RecordStore::open(repository, remote, namespace, work, git, cancel).await?;
        let pattern = format!("{RECORD_PREFIX}/{namespace}/*");
        let ls_remote = ["ls-remote", &store.remote, &pattern];
        let listing = store
            .succeed("ls-remote", &ls_remote, None, Network::Remote, cancel)
            .await?;
        Ok(String::from_utf8_lossy(&listing).lines().count())
    }

    pub async fn compare_store(
        &self,
        expected: Option<&str>,
        record: &WorkRecord,
        cancel: &CancellationToken,
    ) -> Result<CompareResult, StoreError> {
        self.own(record)?;
        let encoded = record.encode()?;
        let predecessor = match expected {
            Some(revision) => Some(self.predecessor(revision, cancel).await?),
            None => None,
        };
        for output in &record.outputs {
            self.reader.accept(output)?;
        }
        let has_candidates = record
            .outputs
            .iter()
            .flat_map(|output| &output.artifacts)
            .any(|artifact| artifact.kind == ArtifactKind::Candidate);
        let first_parent = match (predecessor, has_candidates) {
            (None, true) => Some(self.genesis(cancel).await?),
            (predecessor, _) => predecessor,
        };
        let commit = self
            .record_commit(first_parent.as_ref(), &record.outputs, &encoded, cancel)
            .await?;
        self.publish(expected, &commit, record, cancel).await
    }

    pub(crate) async fn unretained(
        &self,
        revision: &str,
        artifacts: &[ArtifactRef],
        cancel: &CancellationToken,
    ) -> Result<Vec<ArtifactRef>, StoreError> {
        let record = ObjectId::parse(revision)
            .map_err(|error| self.failed("cat-file", error.to_string()))?;
        let commit = self
            .succeed(
                "cat-file",
                &["cat-file", "commit", record.as_str()],
                None,
                Network::Local,
                cancel,
            )
            .await?;
        let commit = String::from_utf8_lossy(&commit);
        let parents: BTreeSet<&str> = commit
            .lines()
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.strip_prefix("parent "))
            .collect();
        let directory = format!("{ARTIFACT_DIRECTORY}/");
        let listing = self
            .succeed(
                "ls-tree",
                &["ls-tree", record.as_str(), &directory],
                None,
                Network::Local,
                cancel,
            )
            .await?;
        let listing = String::from_utf8_lossy(&listing);
        let blobs: BTreeSet<&str> = listing
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter_map(
                |(entry, name)| match entry.split(' ').collect::<Vec<_>>()[..] {
                    [_, "blob", object] if name.strip_prefix(&directory) == Some(object) => {
                        Some(object)
                    }
                    _ => None,
                },
            )
            .collect();
        Ok(artifacts
            .iter()
            .filter(|artifact| match artifact.kind {
                ArtifactKind::Candidate => !parents.contains(artifact.object.as_str()),
                ArtifactKind::Json | ArtifactKind::Evidence => {
                    !blobs.contains(artifact.object.as_str())
                }
            })
            .cloned()
            .collect())
    }

    pub(crate) async fn linked_worktrees(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<(PathBuf, Option<String>)>, StoreError> {
        let listing = self
            .succeed(
                "worktree",
                &["worktree", "list", "--porcelain"],
                None,
                Network::Local,
                cancel,
            )
            .await?;
        let listing = String::from_utf8_lossy(&listing);
        Ok(listing
            .split("\n\n")
            .skip(1)
            .filter_map(|entry| {
                let field = |name: &str| {
                    entry
                        .lines()
                        .find_map(|line| line.strip_prefix(name))
                        .map(str::to_string)
                };
                let worktree = field("worktree ")?;
                Some((PathBuf::from(worktree), field("HEAD ")))
            })
            .collect())
    }

    pub(crate) async fn remove_worktree(
        &self,
        worktree: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), StoreError> {
        let spelled = worktree
            .to_str()
            .ok_or_else(|| self.failed("worktree", "the worktree path is not UTF-8".to_string()))?;
        let remove = ["worktree", "remove", "--", spelled];
        let canonical = worktree
            .canonicalize()
            .unwrap_or_else(|_| worktree.to_path_buf());
        let local = self.local.with(&[worktree, &canonical]);
        let output = self
            .git("worktree", &remove, None, Network::Local, cancel)
            .await?;
        match output.status.success() {
            true => Ok(()),
            false => Err(self.refused("worktree", &failure(&output), &local)),
        }
    }

    pub(crate) async fn prune_worktrees(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(), StoreError> {
        let prune = ["worktree", "prune"];
        self.succeed("worktree", &prune, None, Network::Local, cancel)
            .await
            .map(drop)
    }

    async fn genesis(&self, cancel: &CancellationToken) -> Result<ObjectId, StoreError> {
        let empty = WorkRecord::empty(self.work.clone());
        let commit = self
            .record_commit(None, &[], &empty.encode()?, cancel)
            .await?;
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

    async fn predecessor(
        &self,
        revision: &str,
        cancel: &CancellationToken,
    ) -> Result<ObjectId, StoreError> {
        let refuse = |reason: String| StoreError::Predecessor {
            revision: revision.to_string(),
            reason,
        };
        let object = ObjectId::parse(revision).map_err(|error| refuse(error.to_string()))?;
        match self.record_at(object.as_str(), cancel).await {
            Ok(_) => Ok(object),
            Err(error @ StoreError::Unavailable { .. }) => Err(error),
            Err(error) => Err(refuse(error.to_string())),
        }
    }

    async fn record_at(
        &self,
        revision: &str,
        cancel: &CancellationToken,
    ) -> Result<WorkRecord, StoreError> {
        let not_a_record = |reason: String| {
            StoreError::Record(RecordError::Malformed(format!("{revision} {reason}")))
        };
        let exists = self
            .git(
                "cat-file",
                &["cat-file", "-e", revision],
                None,
                Network::Local,
                cancel,
            )
            .await?;
        match exists.status.code() {
            Some(0) => {}
            Some(1) if exists.stderr.is_empty() => {
                return Err(not_a_record("is not in the repository".to_string()))
            }
            _ => return Err(self.unavailable("cat-file", &exists)),
        }
        let kind = self
            .succeed(
                "cat-file",
                &["cat-file", "-t", revision],
                None,
                Network::Local,
                cancel,
            )
            .await?;
        let kind = String::from_utf8_lossy(&kind).trim().to_string();
        if kind != "commit" {
            return Err(not_a_record(format!(
                "is a Git {kind}, not a record commit"
            )));
        }
        let listing = self
            .succeed(
                "ls-tree",
                &["ls-tree", revision, RECORD_FILE],
                None,
                Network::Local,
                cancel,
            )
            .await?;
        let listing = String::from_utf8_lossy(&listing);
        let blob = listing
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(_, name)| *name == RECORD_FILE)
            .find_map(
                |(entry, _)| match entry.split(' ').collect::<Vec<_>>()[..] {
                    [_, "blob", object] => Some(object.to_string()),
                    _ => None,
                },
            )
            .ok_or_else(|| not_a_record(format!("holds no {RECORD_FILE} blob")))?;
        let bytes = self
            .succeed(
                "cat-file",
                &["cat-file", "blob", &blob],
                None,
                Network::Local,
                cancel,
            )
            .await?;
        let record = WorkRecord::decode(&bytes)?;
        self.own(&record)?;
        Ok(record)
    }

    async fn record_commit(
        &self,
        predecessor: Option<&ObjectId>,
        outputs: &[OutputBinding],
        encoded: &[u8],
        cancel: &CancellationToken,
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

        let hash = ["hash-object", "-w", "--stdin"];
        let record_blob = self
            .object("hash-object", &hash, Some(encoded.to_vec()), cancel)
            .await?;
        let mut root = format!("100644 blob {record_blob}\t{RECORD_FILE}\n");
        if !blobs.is_empty() {
            let listing: String = blobs
                .iter()
                .map(|object| format!("100644 blob {object}\t{object}\n"))
                .collect();
            let subtree = self
                .object("mktree", &["mktree"], Some(listing.into_bytes()), cancel)
                .await?;
            root.push_str(&format!("040000 tree {subtree}\t{ARTIFACT_DIRECTORY}\n"));
        }
        let tree = self
            .object("mktree", &["mktree"], Some(root.into_bytes()), cancel)
            .await?;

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
        self.object("commit-tree", &args, None, cancel).await
    }

    async fn publish(
        &self,
        expected: Option<&str>,
        commit: &str,
        record: &WorkRecord,
        cancel: &CancellationToken,
    ) -> Result<CompareResult, StoreError> {
        let record_ref = self.record_ref();
        let lease = format!("--force-with-lease={record_ref}:{}", expected.unwrap_or(""));
        let refspec = format!("{commit}:{record_ref}");
        let push = [
            "push",
            "--porcelain",
            "--no-verify",
            &lease,
            &self.remote,
            &refspec,
        ];
        let output = self
            .git("push", &push, None, Network::Remote, cancel)
            .await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let updated = stdout.lines().any(|line| {
            let mut fields = line.split('\t');
            matches!(fields.next(), Some(" " | "*" | "+")) && fields.next() == Some(&refspec)
        });
        if output.status.success() && updated {
            return Ok(CompareResult::Stored(RecordHead::new(
                commit.to_string(),
                record.clone(),
            )));
        }
        let rejected = rejected_reason(&stdout);
        if !output.status.success() && rejected.is_none() {
            return Err(self.unavailable("push", &output));
        }
        let current = self.remote_head(cancel).await?;
        if current.as_deref() != expected {
            return Ok(CompareResult::Conflict { current });
        }
        match rejected {
            Some(reason) if lost_a_lock(&reason) => Err(self.failed(
                "push",
                format!("the remote could not lock {record_ref} and did not move it: {reason}"),
            )),
            Some(reason) => Err(StoreError::Rejected {
                record_ref,
                reason: self.redact(&reason),
            }),
            None => Err(self.failed(
                "push",
                format!("git answered without updating {record_ref}: {stdout}"),
            )),
        }
    }

    async fn remote_head(&self, cancel: &CancellationToken) -> Result<Option<String>, StoreError> {
        let record_ref = self.record_ref();
        let ls_remote = ["ls-remote", "--exit-code", &self.remote, &record_ref];
        let output = self
            .git("ls-remote", &ls_remote, None, Network::Remote, cancel)
            .await?;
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

    async fn refuse_redirects(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<PathBuf>, StoreError> {
        let repository = &self.repository;
        let unavailable = |reason: String| StoreError::RepositoryUnavailable { reason };
        let redirected = |through| StoreError::Redirected { through };
        let rev_parse = [
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ];
        let output = match self
            .git("rev-parse", &rev_parse, None, Network::Local, cancel)
            .await
        {
            Ok(output) if output.status.success() => output,
            Ok(output) => {
                let status = match output.status.code() {
                    Some(code) => format!("exit {code}"),
                    None => "git was killed before it answered".to_string(),
                };
                return Err(unavailable(format!(
                    "git rev-parse failed: {status}: the repository is not a git repository \
                     or its git directory is missing"
                )));
            }
            Err(error) => return Err(unavailable(error.to_string())),
        };
        let listing = String::from_utf8_lossy(&output.stdout);
        let directories: Vec<PathBuf> = listing
            .lines()
            .map(|line| Path::new(line).canonicalize())
            .collect::<Result<_, _>>()
            .map_err(|error| unavailable(error.to_string()))?;
        let [git_dir, common_dir] = directories.as_slice() else {
            return Err(unavailable(format!(
                "git rev-parse answered {} lines, not 2",
                listing.lines().count()
            )));
        };
        let own = repository.join(".git");
        if !linked_worktree(&own, git_dir, common_dir) {
            if *git_dir != own && git_dir != repository {
                return Err(redirected(Redirect::GitDir));
            }
            if common_dir != git_dir {
                return Err(redirected(Redirect::CommonDir));
            }
        }
        let printed: Vec<PathBuf> = listing.lines().map(PathBuf::from).collect();
        match std::fs::read_to_string(common_dir.join("objects/info/alternates")) {
            Ok(text) if !text.trim().is_empty() => Err(redirected(Redirect::Alternates)),
            Ok(_) => Ok(spellings(&printed)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(spellings(&printed)),
            Err(error) => Err(unavailable(error.to_string())),
        }
    }

    async fn refuse_rewrites(&self, cancel: &CancellationToken) -> Result<(), StoreError> {
        let pattern = r"^(url\..*\.(push)?insteadof|remote\..*)$";
        let output = self
            .git(
                "config",
                &["config", "--name-only", "--get-regexp", pattern],
                None,
                Network::Local,
                cancel,
            )
            .await?;
        match output.status.code() {
            Some(1) if output.stderr.is_empty() => return Ok(()),
            Some(0) => {}
            _ => return Err(self.unavailable("config", &output)),
        }
        let refuse = |rule| StoreError::InvalidRemote {
            remote: redacted_remote(&self.remote),
            rule,
        };
        let names = String::from_utf8_lossy(&output.stdout);
        for name in names.lines() {
            if name.starts_with("url.") {
                return Err(refuse(RemoteRule::UrlRewrite));
            }
            let configured = name
                .strip_prefix("remote.")
                .and_then(|rest| rest.rsplit_once('.'))
                .map(|(section, _)| section);
            if configured == Some(self.remote.as_str()) {
                return Err(refuse(RemoteRule::ConfiguredRemote));
            }
        }
        Ok(())
    }

    async fn refuse_shallow(&self, cancel: &CancellationToken) -> Result<(), StoreError> {
        let answer = self
            .succeed(
                "rev-parse",
                &["rev-parse", "--is-shallow-repository"],
                None,
                Network::Local,
                cancel,
            )
            .await?;
        match String::from_utf8_lossy(&answer).trim() {
            "false" => Ok(()),
            "true" => Err(StoreError::Shallow),
            other => Err(self.failed(
                "rev-parse",
                format!("git answered `{other}`, not true or false"),
            )),
        }
    }

    async fn object(
        &self,
        operation: &'static str,
        args: &[&str],
        input: Option<Vec<u8>>,
        cancel: &CancellationToken,
    ) -> Result<String, StoreError> {
        let bytes = self
            .succeed(operation, args, input, Network::Local, cancel)
            .await?;
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        match ObjectId::parse(&text) {
            Ok(object) => Ok(object.to_string()),
            Err(_) => Err(self.failed(
                operation,
                format!("git answered `{text}`, not an object name"),
            )),
        }
    }

    async fn succeed(
        &self,
        operation: &'static str,
        args: &[&str],
        input: Option<Vec<u8>>,
        network: Network,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, StoreError> {
        let output = self.git(operation, args, input, network, cancel).await?;
        match output.status.success() {
            true => Ok(output.stdout),
            false => Err(self.unavailable(operation, &output)),
        }
    }

    async fn git(
        &self,
        operation: &'static str,
        args: &[&str],
        input: Option<Vec<u8>>,
        network: Network,
        cancel: &CancellationToken,
    ) -> Result<Output, StoreError> {
        let credential = matches!(network, Network::Remote);
        let mut command = self.git.repository_command(&self.repository, credential);
        command.args(GLOBAL_OPTIONS).args(args).envs(IDENTITY);
        self.git
            .bounded(&mut command, input, cancel)
            .await
            .map_err(|interrupted| self.failed(operation, interrupted.to_string()))
    }

    fn unavailable(&self, operation: &'static str, output: &Output) -> StoreError {
        self.failed(operation, failure(output))
    }

    fn failed(&self, operation: &'static str, reason: String) -> StoreError {
        self.refused(operation, &reason, &self.local)
    }

    fn refused(&self, operation: &'static str, reason: &str, local: &LocalPaths) -> StoreError {
        StoreError::Unavailable {
            operation,
            reason: self.scrubbed(reason, local),
        }
    }

    fn scrubbed(&self, text: &str, local: &LocalPaths) -> String {
        local.redact(&self.redact(text))
    }

    fn redact(&self, text: &str) -> String {
        redact_userinfo(&self.remote, &self.git.redact(text))
    }
}

fn linked_worktree(own: &Path, git_dir: &Path, common_dir: &Path) -> bool {
    let back_link = std::fs::read_to_string(git_dir.join("gitdir"))
        .ok()
        .and_then(|text| git_dir.join(text.trim()).canonicalize().ok());
    git_dir.parent() == Some(common_dir.join("worktrees").as_path())
        && back_link.as_deref() == Some(own)
}

fn lost_a_lock(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    [
        "failed to lock",
        "cannot lock ref",
        "unable to lock",
        "failed to update ref",
        "incorrect old value",
        "reference already exists",
    ]
    .iter()
    .any(|spelling| reason.contains(spelling))
}

fn userinfo(remote: &str) -> Option<&str> {
    let userinfo = match remote.split_once("://") {
        Some((_, rest)) => rest.split(['/', '?', '#']).next()?.rsplit_once('@')?.0,
        None if remote.starts_with("//") => {
            remote
                .trim_start_matches('/')
                .split(['/', '?', '#'])
                .next()?
                .rsplit_once('@')?
                .0
        }
        None if remote.starts_with(['/', '.']) => return None,
        None => remote.split('/').next()?.split_once('@')?.0,
    };
    Some(userinfo).filter(|userinfo| !userinfo.is_empty())
}

pub fn allowed_remote(remote: &str) -> Result<(), RemoteRule> {
    if remote.is_empty() || remote.starts_with('-') || remote.chars().any(char::is_control) {
        return Err(RemoteRule::Malformed);
    }
    if remote_helper(remote) {
        return Err(RemoteRule::RemoteHelper);
    }
    if remote.starts_with("//") {
        return Err(RemoteRule::NetworkPath);
    }
    if remote.starts_with('/') {
        return Ok(());
    }
    if let Some((scheme, rest)) = remote.split_once("://") {
        let Some(slash) = rest.find('/') else {
            return Err(RemoteRule::MissingPath);
        };
        let (authority, path) = rest.split_at(slash);
        if path.len() < 2 {
            return Err(RemoteRule::MissingPath);
        }
        return match scheme {
            "https" | "ssh" if path.contains(['?', '#']) => Err(RemoteRule::QueryOrFragment),
            "file" if authority.is_empty() => Ok(()),
            "file" => Err(RemoteRule::FileAuthority),
            "https" if authority.contains('%') => Err(RemoteRule::PercentEncoding),
            "https" if authority.contains('@') => Err(RemoteRule::HttpsUserInfo),
            "https" => host_and_port(authority),
            "ssh" if authority.contains('%') => Err(RemoteRule::PercentEncoding),
            "ssh" => match authority.rsplit_once('@') {
                Some((user, host)) => user_name(user).and_then(|()| host_and_port(host)),
                None => host_and_port(authority),
            },
            _ => Err(RemoteRule::Scheme),
        };
    }
    let Some(colon) = remote.find(':') else {
        return Err(RemoteRule::RelativePath);
    };
    if remote.find('/').is_some_and(|slash| slash < colon) {
        return Err(RemoteRule::RelativePath);
    }
    let (address, path) = (&remote[..colon], &remote[colon + 1..]);
    if address.contains('%') {
        return Err(RemoteRule::PercentEncoding);
    }
    match address.split_once('@') {
        Some((user, host)) => user_name(user).and_then(|()| host_name(host))?,
        None => host_name(address)?,
    }
    if path.is_empty() || path.contains('@') {
        return Err(RemoteRule::ScpPath);
    }
    if path.contains(['?', '#']) {
        return Err(RemoteRule::QueryOrFragment);
    }
    match path.contains('/') {
        true => Ok(()),
        false => Err(RemoteRule::ScpPathWithoutSlash),
    }
}

fn remote_helper(remote: &str) -> bool {
    let scheme_character = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    let end = remote
        .find(|c: char| !scheme_character(c))
        .unwrap_or(remote.len());
    remote.starts_with(|c: char| c.is_ascii_alphabetic()) && remote[end..].starts_with("::")
}

fn user_name(user: &str) -> Result<(), RemoteRule> {
    let legal = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    match !user.is_empty() && user.bytes().all(legal) {
        true => Ok(()),
        false => Err(RemoteRule::UserName),
    }
}

fn host_name(host: &str) -> Result<(), RemoteRule> {
    let legal = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-');
    match !host.is_empty() && !host.starts_with('-') && host.bytes().all(legal) {
        true => Ok(()),
        false => Err(RemoteRule::Host),
    }
}

fn host_and_port(authority: &str) -> Result<(), RemoteRule> {
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    host_name(host)?;
    match port.is_some_and(|port| port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit())) {
        true => Err(RemoteRule::Host),
        false => Ok(()),
    }
}

fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let pair = bytes.get(index + 1..index + 3).and_then(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        });
        match (bytes[index], pair) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                index += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn redact_userinfo(remote: &str, text: &str) -> String {
    match userinfo(remote) {
        None => text.to_string(),
        Some(userinfo) => [userinfo.to_string(), percent_decoded(userinfo)]
            .iter()
            .fold(text.to_string(), |text, userinfo| {
                text.replace(&format!("{userinfo}@"), &format!("{REDACTED}@"))
            }),
    }
}

fn redacted_remote(remote: &str) -> String {
    let redacted = redact_userinfo(remote, remote);
    match redacted.find(['?', '#']) {
        Some(index) => format!("{}{REDACTED}", &redacted[..=index]),
        None => redacted,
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
    union(&mut merged.accounts, &ours.accounts, "account", |entry| {
        entry.generation.0
    })?;
    union(&mut merged.slots, &ours.slots, "slot", SlotEntry::id)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_removes_the_encoded_and_the_decoded_user_information() {
        let remote = "ssh://user%3ASECRET@example.invalid/record.git";
        let text = "ssh: connect to user:SECRET@example.invalid refused; \
                    the remote user%3ASECRET@example.invalid is unknown";
        let redacted = redact_userinfo(remote, text);
        assert!(!redacted.contains("SECRET"), "{redacted}");
        assert_eq!(
            redacted.matches("[redacted]@example.invalid").count(),
            2,
            "{redacted}"
        );
    }

    #[test]
    fn a_query_or_fragment_never_reaches_the_spelling_of_the_remote() {
        assert_eq!(
            redacted_remote("https://host/record.git?access_token=SECRET#more"),
            "https://host/record.git?[redacted]"
        );
        assert_eq!(
            redacted_remote("https://host/record.git#SECRET"),
            "https://host/record.git#[redacted]"
        );
        assert_eq!(
            redacted_remote("https://host/record.git"),
            "https://host/record.git"
        );
    }

    #[test]
    fn percent_decoding_leaves_a_broken_escape_as_it_is() {
        assert_eq!(percent_decoded("user%3Apass%zz%4"), "user:pass%zz%4");
    }
}
