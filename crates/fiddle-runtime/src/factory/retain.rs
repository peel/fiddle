use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use fiddle_core::Digest;
use tokio_util::sync::CancellationToken;

use super::artifact::ArtifactKind;
use super::git_record::{merge_disjoint, StoreError};
use super::lease::{AdmissionLease, Clock, LeaseError};
use super::record::{CompareResult, OutputBinding, RecordHead, WorkRecord};
use super::record_authority::{RecordAuthority, RecordScope, RecordUpdateError};
use super::reservation::{settled, EnvelopeUse, ReservationError};

#[derive(Debug, thiserror::Error)]
pub enum RetainError {
    #[error("no output was offered, so there is nothing to retain or to select")]
    NothingOffered,

    #[error("the output {output} cannot be offered for selection: {reason}")]
    Incomplete {
        output: Digest,
        reason: &'static str,
    },

    #[error(
        "the output {output} is already recorded with different content; \
         an output identity is never reused"
    )]
    ConflictingOutput { output: Digest },

    #[error(
        "the remote record {} does not retain {}",
        .revision.as_deref().unwrap_or("(absent)"),
        .missing.join(", ")
    )]
    NotRetained {
        revision: Option<String>,
        missing: Vec<String>,
    },

    #[error(
        "the output {output} cannot be superseded: the observed record does not hold it, \
         or no offered output takes its node in its generation"
    )]
    NotSuperseded { output: Digest },

    #[error(
        "the output {output} belongs to generation {generation}, which an admission lease \
         holds; only the admitted owner retains it"
    )]
    Leased { output: Digest, generation: Digest },

    #[error(
        "the output {output} belongs to generation {generation}, and the lease admits \
         generation {admitted}"
    )]
    OutsideLease {
        output: Digest,
        generation: Digest,
        admitted: Digest,
    },

    #[error(transparent)]
    Lease(#[from] LeaseError),

    #[error(transparent)]
    Update(#[from] RecordUpdateError),

    #[error(transparent)]
    Store(#[from] StoreError),

    #[error("the publishing write cannot settle the attempt envelope: {0}")]
    Settlement(Box<ReservationError>),
}

#[derive(Debug, thiserror::Error)]
pub enum ReleaseError {
    #[error("{} cannot be released, so nothing was removed: {reason}", .path.display())]
    NotRetainedWorktree { path: PathBuf, reason: &'static str },

    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug)]
pub enum Retention {
    Retained(Retained),
    Conflict { current: Option<String> },
}

#[derive(Debug)]
pub struct Retained {
    revision: String,
    outputs: Vec<OutputBinding>,
}

impl Retained {
    pub fn revision(&self) -> &str {
        &self.revision
    }

    pub fn outputs(&self) -> &[OutputBinding] {
        &self.outputs
    }

    pub async fn release<P: AsRef<Path>>(
        &self,
        authority: &RecordAuthority,
        worktrees: &[P],
        cancel: &CancellationToken,
    ) -> Result<(), ReleaseError> {
        let repository = authority.repository().canonicalize().map_err(|_| {
            ReleaseError::NotRetainedWorktree {
                path: authority.repository().to_path_buf(),
                reason: "the record repository cannot be resolved",
            }
        })?;
        let linked = authority.linked_worktrees(cancel).await?;
        let candidates: BTreeSet<&str> = self
            .outputs
            .iter()
            .flat_map(|output| &output.artifacts)
            .filter(|artifact| artifact.kind == ArtifactKind::Candidate)
            .map(|artifact| artifact.object.as_str())
            .collect();
        let mut released = Vec::new();
        for worktree in worktrees {
            let worktree = worktree.as_ref();
            let refuse = |reason| ReleaseError::NotRetainedWorktree {
                path: worktree.to_path_buf(),
                reason,
            };
            let canonical = worktree
                .canonicalize()
                .map_err(|_| refuse("the path does not exist"))?;
            if canonical == repository {
                return Err(refuse("it is the record repository"));
            }
            let Some((listed, head)) = linked
                .iter()
                .find(|(listed, _)| listed.canonicalize().ok().as_ref() == Some(&canonical))
            else {
                return Err(refuse(
                    "it is not a linked worktree of the record repository",
                ));
            };
            if !head
                .as_deref()
                .is_some_and(|head| candidates.contains(head))
            {
                return Err(refuse(
                    "its HEAD is not a candidate commit that this retention holds",
                ));
            }
            released.push(listed);
        }
        for worktree in released {
            authority.remove_worktree(worktree, cancel).await?;
        }
        authority.prune_worktrees(cancel).await?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Admission<'a> {
    Unleased,
    Leased(&'a AdmissionLease, &'a dyn Clock),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settling {
    pub envelope: Digest,
    pub used: EnvelopeUse,
}

pub async fn retain(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    observed: Option<&RecordHead>,
    outputs: &[OutputBinding],
) -> Result<Retention, RetainError> {
    retained(
        authority,
        scope,
        observed,
        outputs,
        Admission::Unleased,
        None,
    )
    .await
}

pub async fn retain_under(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    lease: &AdmissionLease,
    observed: &RecordHead,
    outputs: &[OutputBinding],
) -> Result<Retention, RetainError> {
    retained(
        authority,
        scope,
        Some(observed),
        outputs,
        Admission::Leased(lease, clock),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn retain_settling(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    lease: &AdmissionLease,
    observed: &RecordHead,
    superseded: &[OutputBinding],
    outputs: &[OutputBinding],
    settling: Settling,
) -> Result<Retention, RetainError> {
    superseding(
        authority,
        scope,
        observed,
        superseded,
        outputs,
        Admission::Leased(lease, clock),
        Some(settling),
    )
    .await
}

async fn retained(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    observed: Option<&RecordHead>,
    outputs: &[OutputBinding],
    admission: Admission<'_>,
    settling: Option<Settling>,
) -> Result<Retention, RetainError> {
    if outputs.is_empty() {
        return Err(RetainError::NothingOffered);
    }
    for output in outputs {
        selectable(output)?;
    }
    let empty = WorkRecord::empty(authority.work().clone());
    let offered = WorkRecord {
        outputs: outputs.to_vec(),
        ..empty.clone()
    };
    let base = observed.map_or(&empty, RecordHead::record);
    admissible(base, outputs, admission)?;
    let merged = merge_disjoint(base, &offered).map_err(|error| match error {
        StoreError::EntryConflict { id, .. } => RetainError::ConflictingOutput { output: id },
        other => RetainError::Store(other),
    })?;
    let merged = match (settling, admission) {
        (None, _) => merged,
        (Some(settling), Admission::Leased(lease, clock)) => {
            settled(&merged, clock, lease, settling.envelope, settling.used)
                .map_err(|refused| RetainError::Settlement(Box::new(refused)))?
                .unwrap_or(merged)
        }
        (Some(settling), Admission::Unleased) => {
            return Err(RetainError::Settlement(Box::new(
                ReservationError::NotReserved {
                    id: settling.envelope,
                },
            )))
        }
    };
    let unchanged = observed.map(RecordHead::record) == Some(&merged);
    if !unchanged || matches!(admission, Admission::Leased(..)) {
        let expected = observed.map(RecordHead::revision);
        if let CompareResult::Conflict { current } =
            authority.update(scope, expected, &merged).await?
        {
            return Ok(Retention::Conflict { current });
        }
    }
    verified(authority, outputs, scope.cancel)
        .await
        .map(Retention::Retained)
}

pub async fn supersede(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    observed: &RecordHead,
    superseded: &[OutputBinding],
    outputs: &[OutputBinding],
) -> Result<Retention, RetainError> {
    superseding(
        authority,
        scope,
        observed,
        superseded,
        outputs,
        Admission::Unleased,
        None,
    )
    .await
}

pub async fn supersede_under(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    lease: &AdmissionLease,
    observed: &RecordHead,
    superseded: &[OutputBinding],
    outputs: &[OutputBinding],
) -> Result<Retention, RetainError> {
    superseding(
        authority,
        scope,
        observed,
        superseded,
        outputs,
        Admission::Leased(lease, clock),
        None,
    )
    .await
}

async fn superseding(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    observed: &RecordHead,
    superseded: &[OutputBinding],
    outputs: &[OutputBinding],
    admission: Admission<'_>,
    settling: Option<Settling>,
) -> Result<Retention, RetainError> {
    for old in superseded {
        let held = observed.record().outputs.contains(old);
        let replaced = outputs.iter().any(|output| {
            output.key.generation == old.key.generation && output.key.node == old.key.node
        });
        if !held || !replaced {
            return Err(RetainError::NotSuperseded { output: old.id() });
        }
    }
    let kept = RecordHead::new(
        observed.revision().to_string(),
        WorkRecord {
            outputs: observed
                .record()
                .outputs
                .iter()
                .filter(|output| !superseded.contains(output))
                .cloned()
                .collect(),
            ..observed.record().clone()
        },
    );
    retained(authority, scope, Some(&kept), outputs, admission, settling).await
}

fn admissible(
    base: &WorkRecord,
    outputs: &[OutputBinding],
    admission: Admission<'_>,
) -> Result<(), RetainError> {
    match admission {
        Admission::Leased(lease, clock) => {
            lease.current(base, clock)?;
            match outputs
                .iter()
                .find(|output| output.key.generation != lease.generation())
            {
                Some(output) => Err(RetainError::OutsideLease {
                    output: output.id(),
                    generation: output.key.generation.0,
                    admitted: lease.generation().0,
                }),
                None => Ok(()),
            }
        }
        Admission::Unleased => match outputs.iter().find(|output| {
            base.leases
                .iter()
                .any(|lease| lease.generation == output.key.generation)
        }) {
            Some(output) => Err(RetainError::Leased {
                output: output.id(),
                generation: output.key.generation.0,
            }),
            None => Ok(()),
        },
    }
}

fn selectable(output: &OutputBinding) -> Result<(), RetainError> {
    let count = |kind| {
        output
            .artifacts
            .iter()
            .filter(|artifact| artifact.kind == kind)
            .count()
    };
    let reason = match (
        count(ArtifactKind::Candidate),
        count(ArtifactKind::Evidence),
    ) {
        (0, _) => "it names no candidate commit",
        (2.., _) => "it names more than one candidate commit",
        (_, 0) => "it names no evidence of its evaluation",
        _ => return Ok(()),
    };
    Err(RetainError::Incomplete {
        output: output.id(),
        reason,
    })
}

async fn verified(
    authority: &RecordAuthority,
    outputs: &[OutputBinding],
    cancel: &CancellationToken,
) -> Result<Retained, RetainError> {
    let Some(head) = authority.read(cancel).await? else {
        return Err(RetainError::NotRetained {
            revision: None,
            missing: outputs
                .iter()
                .map(|output| format!("output {}", output.id()))
                .collect(),
        });
    };
    let mut missing: Vec<String> = outputs
        .iter()
        .filter(|output| !head.record().outputs.contains(output))
        .map(|output| format!("output {}", output.id()))
        .collect();
    let artifacts: Vec<_> = outputs
        .iter()
        .flat_map(|output| output.artifacts.iter().cloned())
        .collect();
    missing.extend(
        authority
            .unretained(head.revision(), &artifacts, cancel)
            .await?
            .iter()
            .map(|artifact| format!("{} {}", artifact.kind.as_str(), artifact.object)),
    );
    match missing.is_empty() {
        true => Ok(Retained {
            revision: head.revision().to_string(),
            outputs: outputs.to_vec(),
        }),
        false => Err(RetainError::NotRetained {
            revision: Some(head.revision().to_string()),
            missing,
        }),
    }
}
