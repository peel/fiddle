use std::path::Path;

use fiddle_core::Digest;
use tokio_util::sync::CancellationToken;

use super::artifact::ArtifactKind;
use super::git_record::{merge_disjoint, StoreError};
use super::record::{CompareResult, OutputBinding, RecordHead, WorkRecord, RECORD_SCHEMA};
use super::record_authority::{RecordAuthority, RecordScope, RecordUpdateError};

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

    #[error(transparent)]
    Update(#[from] RecordUpdateError),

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

    pub fn release<P: AsRef<Path>>(&self, worktrees: &[P]) -> std::io::Result<()> {
        for worktree in worktrees {
            match std::fs::remove_dir_all(worktree) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }
}

pub async fn retain(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    observed: Option<&RecordHead>,
    outputs: &[OutputBinding],
) -> Result<Retention, RetainError> {
    if outputs.is_empty() {
        return Err(RetainError::NothingOffered);
    }
    for output in outputs {
        selectable(output)?;
    }
    let empty = WorkRecord {
        schema: RECORD_SCHEMA.to_string(),
        work: authority.work().clone(),
        generations: vec![],
        outputs: vec![],
        leases: vec![],
        reservations: vec![],
        claims: vec![],
    };
    let offered = WorkRecord {
        outputs: outputs.to_vec(),
        ..empty.clone()
    };
    let base = observed.map_or(&empty, |head| &head.record);
    let merged = merge_disjoint(base, &offered).map_err(|error| match error {
        StoreError::EntryConflict { id, .. } => RetainError::ConflictingOutput { output: id },
        other => RetainError::Store(other),
    })?;
    if observed.map(|head| &head.record) != Some(&merged) {
        let expected = observed.map(|head| head.revision.as_str());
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
        .filter(|output| !head.record.outputs.contains(output))
        .map(|output| format!("output {}", output.id()))
        .collect();
    let artifacts: Vec<_> = outputs
        .iter()
        .flat_map(|output| output.artifacts.iter().cloned())
        .collect();
    missing.extend(
        authority
            .unretained(&head.revision, &artifacts, cancel)
            .await?
            .iter()
            .map(|artifact| format!("{} {}", artifact.kind.as_str(), artifact.object)),
    );
    match missing.is_empty() {
        true => Ok(Retained {
            revision: head.revision,
            outputs: outputs.to_vec(),
        }),
        false => Err(RetainError::NotRetained {
            revision: Some(head.revision),
            missing,
        }),
    }
}
