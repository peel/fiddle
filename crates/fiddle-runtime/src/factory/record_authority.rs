use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fiddle_core::{CapabilityId, Digest, EffectId, EffectName, PayloadHash, WorkKey};
use tokio_util::sync::CancellationToken;

use super::artifact::ArtifactRef;
use super::git_record::{Peeked, RecordStore, StoreError};
use super::record::{CompareResult, RecordError, RecordHead, WorkRecord};
use crate::effect::{
    AdapterError, AuthorizedEffect, DeploymentPolicy, DynEffect, Effect, EffectContext,
    EffectError, EffectOutcome, EffectPhase, EffectTrace, ExecutionStep, Executor, FromStepParams,
    ObservedState, ReadRetry, StepParams,
};
use crate::git::GitCli;

pub const RECORD_UPDATED: &str = "factory.record_updated";

const UPDATE_DIGEST: &str = "record.update";

#[derive(Debug, thiserror::Error)]
pub enum RecordUpdateError {
    #[error("deployment policy denies the record update: {reason}")]
    Denied { reason: String },

    #[error("the record update waits for a human decision: {reason}")]
    AwaitingDecision { reason: String },

    #[error(
        "the record update grant binds the {part} `{granted}`, and the update presents `{presented}`"
    )]
    GrantDiverged {
        part: &'static str,
        granted: String,
        presented: String,
    },

    #[error("the record update was not authorized: {reason}")]
    Unauthorized { reason: String },

    #[error(transparent)]
    Record(#[from] RecordError),

    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Binding {
    work: String,
    expected: Option<String>,
    digest: String,
    namespace: String,
    repository: String,
    remote: String,
}

impl Binding {
    fn divergence(&self, presented: &Binding) -> Option<RecordUpdateError> {
        let diverged = |part, granted: &str, presented: &str| RecordUpdateError::GrantDiverged {
            part,
            granted: granted.to_string(),
            presented: presented.to_string(),
        };
        let spelled = |revision: &Option<String>| revision.clone().unwrap_or_default();
        if self.work != presented.work {
            return Some(diverged("work", &self.work, &presented.work));
        }
        if self.namespace != presented.namespace {
            return Some(diverged("namespace", &self.namespace, &presented.namespace));
        }
        if self.repository != presented.repository {
            return Some(diverged(
                "repository",
                &self.repository,
                &presented.repository,
            ));
        }
        if self.remote != presented.remote {
            return Some(diverged("remote", &self.remote, &presented.remote));
        }
        if self.expected != presented.expected {
            return Some(diverged(
                "revision",
                &spelled(&self.expected),
                &spelled(&presented.expected),
            ));
        }
        if self.digest != presented.digest {
            return Some(diverged("digest", &self.digest, &presented.digest));
        }
        None
    }
}

#[derive(Debug)]
pub struct AuthorizedRecordUpdate {
    effect_id: EffectId,
    payload_hash: PayloadHash,
    binding: Binding,
}

impl AuthorizedRecordUpdate {
    fn granted(authorized: &AuthorizedEffect<UpdateRecord>, operation: &UpdateRecord) -> Self {
        AuthorizedRecordUpdate {
            effect_id: authorized.effect_id().clone(),
            payload_hash: authorized.payload_hash().clone(),
            binding: operation.binding(),
        }
    }

    pub fn effect_id(&self) -> &EffectId {
        &self.effect_id
    }

    pub fn payload_hash(&self) -> &PayloadHash {
        &self.payload_hash
    }

    pub fn work(&self) -> &str {
        &self.binding.work
    }

    pub fn expected(&self) -> Option<&str> {
        self.binding.expected.as_deref()
    }

    pub fn digest(&self) -> &str {
        &self.binding.digest
    }

    pub fn namespace(&self) -> &str {
        &self.binding.namespace
    }

    pub fn repository(&self) -> &str {
        &self.binding.repository
    }

    pub fn remote(&self) -> &str {
        &self.binding.remote
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Granted {
    digest: String,
}

impl ObservedState for Granted {
    type Value = ();

    fn describe(&self) -> String {
        format!("the record update to digest {} is authorized", self.digest)
    }

    fn reference(&self) -> Option<String> {
        None
    }

    fn into_value(self) {}
}

#[derive(Debug)]
pub enum Ungranted {}

impl std::fmt::Display for Ungranted {
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {}
    }
}

impl std::error::Error for Ungranted {}

impl AdapterError for Ungranted {
    fn outcome(&self, _phase: EffectPhase) -> EffectOutcome {
        match *self {}
    }
}

#[derive(Effect)]
#[effect(
    name = RECORD_UPDATED,
    minimum = "automatic",
    target = "{record_ref}",
    state = Granted,
    error = Ungranted
)]
pub struct UpdateRecord {
    record_ref: String,
    #[payload]
    work: String,
    #[payload]
    expected: Option<String>,
    #[payload]
    digest: String,
    #[payload]
    namespace: String,
    #[payload]
    repository: String,
    #[payload]
    remote: String,
    grant: Arc<Mutex<Option<AuthorizedRecordUpdate>>>,
}

impl FromStepParams for UpdateRecord {
    fn from_params(_executor: &Executor<'_>, _params: &StepParams) -> Result<Self, EffectError> {
        Err(EffectError::Unbuildable {
            kind: EffectName::shipped(RECORD_UPDATED),
            reason: "the runtime's record authority builds a record update from a stored \
                     record, and a workflow step never names one"
                .to_string(),
        })
    }
}

impl UpdateRecord {
    pub(crate) fn bound(
        record_ref: String,
        work: &WorkKey,
        expected: Option<&str>,
        digest: String,
        namespace: &str,
        repository: &Path,
        remote: String,
    ) -> Self {
        UpdateRecord {
            record_ref,
            work: work.as_str().to_string(),
            expected: expected.map(str::to_string),
            digest,
            namespace: namespace.to_string(),
            repository: repository.display().to_string(),
            remote,
            grant: Arc::new(Mutex::new(None)),
        }
    }

    fn binding(&self) -> Binding {
        Binding {
            work: self.work.clone(),
            expected: self.expected.clone(),
            digest: self.digest.clone(),
            namespace: self.namespace.clone(),
            repository: self.repository.clone(),
            remote: self.remote.clone(),
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Option<AuthorizedRecordUpdate>> {
        self.grant
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn inspect(&self, _ctx: &EffectContext) -> Result<Option<Granted>, Ungranted> {
        Ok(self.held().as_ref().map(|grant| Granted {
            digest: grant.binding.digest.clone(),
        }))
    }

    async fn apply(
        &self,
        _ctx: &EffectContext,
        authorized: &AuthorizedEffect<Self>,
    ) -> Result<(), Ungranted> {
        *self.held() = Some(AuthorizedRecordUpdate::granted(authorized, self));
        Ok(())
    }
}

pub struct RecordScope<'a> {
    pub capability: CapabilityId,
    pub project: &'a str,
    pub invocation_ref: &'a str,
    pub deployment: &'a dyn DeploymentPolicy,
    pub cancel: &'a CancellationToken,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Proceeded<T> {
    Ran(T),
    Conflict { current: Option<String> },
}

struct Unjournaled;

impl EffectTrace for Unjournaled {
    fn step(&self, _kind: &EffectName, _step: ExecutionStep) {}
}

#[derive(Clone)]
pub struct RecordAuthority {
    namespace: String,
    work: WorkKey,
    store: RecordStore,
}

impl std::fmt::Debug for RecordAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordAuthority")
            .field("namespace", &self.namespace)
            .field("work", &self.work.as_str())
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

impl RecordAuthority {
    pub async fn open(
        repository: &Path,
        remote: &str,
        namespace: &str,
        work: WorkKey,
        git: GitCli,
        cancel: &CancellationToken,
    ) -> Result<RecordAuthority, StoreError> {
        let store =
            RecordStore::open(repository, remote, namespace, work.clone(), git, cancel).await?;
        Ok(RecordAuthority {
            namespace: namespace.to_string(),
            work,
            store,
        })
    }

    pub fn record_ref(&self) -> String {
        self.store.record_ref()
    }

    pub fn work(&self) -> &WorkKey {
        &self.work
    }

    pub(crate) fn repository(&self) -> &Path {
        self.store.repository()
    }

    pub async fn unretained(
        &self,
        revision: &str,
        artifacts: &[ArtifactRef],
        cancel: &CancellationToken,
    ) -> Result<Vec<ArtifactRef>, StoreError> {
        self.store.unretained(revision, artifacts, cancel).await
    }

    pub(crate) async fn linked_worktrees(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<(PathBuf, Option<String>)>, StoreError> {
        self.store.linked_worktrees(cancel).await
    }

    pub(crate) async fn remove_worktree(
        &self,
        worktree: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), StoreError> {
        self.store.remove_worktree(worktree, cancel).await
    }

    pub(crate) async fn prune_worktrees(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(), StoreError> {
        self.store.prune_worktrees(cancel).await
    }

    pub async fn read(&self, cancel: &CancellationToken) -> Result<Option<RecordHead>, StoreError> {
        self.store.read(cancel).await
    }

    pub async fn peek(&self, cancel: &CancellationToken) -> Result<Option<Peeked>, StoreError> {
        self.store.peek(cancel).await
    }

    pub async fn reach(
        repository: &Path,
        remote: &str,
        namespace: &str,
        git: GitCli,
        cancel: &CancellationToken,
    ) -> Result<usize, StoreError> {
        RecordStore::reach(repository, remote, namespace, git, cancel).await
    }

    pub async fn authorize(
        &self,
        scope: &RecordScope<'_>,
        expected: Option<&str>,
        record: &WorkRecord,
    ) -> Result<AuthorizedRecordUpdate, RecordUpdateError> {
        let operation = UpdateRecord::bound(
            self.store.record_ref(),
            &self.work,
            expected,
            digest_of(record)?,
            &self.namespace,
            self.store.repository(),
            self.store.spelled_remote(),
        );
        let grant = Arc::clone(&operation.grant);
        let ctx = EffectContext {
            gh: None,
            git: None,
            jira: None,
            work: self.store.repository().to_path_buf(),
            cancel: scope.cancel.clone(),
        };
        let executor = Executor::new(
            scope.capability,
            scope.project.to_string(),
            scope.invocation_ref.to_string(),
            scope.deployment,
            &ctx,
            &Unjournaled,
            ReadRetry::none(),
        );
        let ran = Box::new(operation)
            .run(&executor, &StepParams::for_capability(scope.capability))
            .await;
        match ran {
            Ok(_) => grant
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
                .ok_or_else(|| RecordUpdateError::Unauthorized {
                    reason: "the executor answered without minting a grant".to_string(),
                }),
            Err(EffectError::PolicyDenied { reason, .. }) => {
                Err(RecordUpdateError::Denied { reason })
            }
            Err(EffectError::HumanDecisionRequired { reason, .. }) => {
                Err(RecordUpdateError::AwaitingDecision { reason })
            }
            Err(other) => Err(RecordUpdateError::Unauthorized {
                reason: other.to_string(),
            }),
        }
    }

    pub async fn store(
        &self,
        grant: AuthorizedRecordUpdate,
        expected: Option<&str>,
        record: &WorkRecord,
        cancel: &CancellationToken,
    ) -> Result<CompareResult, RecordUpdateError> {
        let presented = Binding {
            work: self.work.as_str().to_string(),
            expected: expected.map(str::to_string),
            digest: digest_of(record)?,
            namespace: self.namespace.clone(),
            repository: self.store.repository().display().to_string(),
            remote: self.store.spelled_remote(),
        };
        if let Some(diverged) = grant.binding.divergence(&presented) {
            return Err(diverged);
        }
        Ok(self.store.compare_store(expected, record, cancel).await?)
    }

    pub async fn update(
        &self,
        scope: &RecordScope<'_>,
        expected: Option<&str>,
        record: &WorkRecord,
    ) -> Result<CompareResult, RecordUpdateError> {
        let grant = self.authorize(scope, expected, record).await?;
        self.store(grant, expected, record, scope.cancel).await
    }

    pub async fn update_then<T, F, Fut>(
        &self,
        scope: &RecordScope<'_>,
        expected: Option<&str>,
        record: &WorkRecord,
        then: F,
    ) -> Result<Proceeded<T>, RecordUpdateError>
    where
        F: FnOnce(RecordHead) -> Fut,
        Fut: Future<Output = T>,
    {
        match self.update(scope, expected, record).await? {
            CompareResult::Stored(head) => Ok(Proceeded::Ran(then(head).await)),
            CompareResult::Conflict { current } => Ok(Proceeded::Conflict { current }),
        }
    }
}

fn digest_of(record: &WorkRecord) -> Result<String, RecordError> {
    let encoded = record.encode()?;
    Ok(Digest::of_fields(UPDATE_DIGEST, &[&encoded]).to_string())
}
