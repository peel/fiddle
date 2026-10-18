use std::future::Future;

use fiddle_core::Digest;

use super::lease::{claim, AdmissionLease, ClaimRequest, Clock, LeaseError};
use super::record::{ClaimEntry, CompareResult, RecordHead, WorkRecord};
use super::record_authority::{Proceeded, RecordAuthority, RecordScope, RecordUpdateError};

pub const UNRESOLVED_EFFECT: &str = "unresolved_effect";

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimPhase {
    Prepared,
    Applying,
    Committed,
    ProvenNotSent,
    Unknown,
}

impl ClaimPhase {
    fn precedes(self, next: ClaimPhase) -> bool {
        matches!(
            (self, next),
            (
                ClaimPhase::Prepared | ClaimPhase::ProvenNotSent,
                ClaimPhase::Applying
            ) | (
                ClaimPhase::Applying,
                ClaimPhase::Committed | ClaimPhase::ProvenNotSent | ClaimPhase::Unknown
            ) | (
                ClaimPhase::Unknown,
                ClaimPhase::Committed | ClaimPhase::ProvenNotSent
            )
        )
    }
}

pub enum Delivery {
    Delivered { receipt: String },
    NotSent { proof: String },
    Unknown { reason: String },
}

pub enum Inspection {
    Committed { receipt: String },
    NotSent { proof: String },
    Unresolved { reason: String },
}

pub trait ClaimedEffect {
    fn dispatch(&self) -> impl Future<Output = Delivery>;

    fn inspect(&self) -> impl Future<Output = Inspection>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClaimOutcome {
    Dispatched {
        receipt: String,
    },
    Observed {
        receipt: Option<String>,
    },
    NotSent {
        proof: String,
    },
    Suspended {
        reason: &'static str,
        detail: String,
        inspection: Vec<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Claimed {
    pub outcome: ClaimOutcome,
    pub head: RecordHead,
}

#[derive(Debug, thiserror::Error)]
pub enum ClaimError {
    #[error(
        "the claim {id} binds a different {part}; one operation key never names a second effect"
    )]
    IdentityConflict { id: Digest, part: &'static str },

    #[error("the claim {id} is already {recorded:?}, so the {settling:?} result is not written")]
    Contested {
        id: Digest,
        recorded: ClaimPhase,
        settling: ClaimPhase,
    },

    #[error(
        "the record no longer holds the claim {id}, so the {settling:?} result is not written"
    )]
    Vanished { id: Digest, settling: ClaimPhase },

    #[error(transparent)]
    Lease(#[from] LeaseError),

    #[error(transparent)]
    Update(#[from] RecordUpdateError),
}

pub async fn run(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    observed: &RecordHead,
    lease: &AdmissionLease,
    request: &ClaimRequest,
    effect: &impl ClaimedEffect,
) -> Result<Proceeded<Claimed>, ClaimError> {
    let head = match entry(observed, request.id) {
        None => match claim(authority, scope, clock, observed, lease, request.clone()).await? {
            Proceeded::Ran(head) => head,
            Proceeded::Conflict { current } => return Ok(Proceeded::Conflict { current }),
        },
        Some(entry) => {
            same_identity(entry, request)?;
            match entry.phase {
                ClaimPhase::Applying | ClaimPhase::Unknown => {
                    return recover_without_redispatch(
                        authority, scope, clock, observed, lease, request, effect,
                    )
                    .await;
                }
                ClaimPhase::Committed => {
                    return Ok(Proceeded::Ran(Claimed {
                        outcome: ClaimOutcome::Observed {
                            receipt: entry.receipt.clone(),
                        },
                        head: observed.clone(),
                    }));
                }
                ClaimPhase::Prepared | ClaimPhase::ProvenNotSent => observed.clone(),
            }
        }
    };
    dispatch_once(authority, scope, clock, &head, lease, request.id, effect).await
}

async fn dispatch_once(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    head: &RecordHead,
    lease: &AdmissionLease,
    id: Digest,
    effect: &impl ClaimedEffect,
) -> Result<Proceeded<Claimed>, ClaimError> {
    lease.current(head.record(), clock)?;
    let record = advanced(head, id, ClaimPhase::Applying, None, Some(lease.epoch()))?;
    let applying = match authority
        .update(scope, Some(head.revision()), &record)
        .await?
    {
        CompareResult::Stored(head) => head,
        CompareResult::Conflict { current } => return Ok(Proceeded::Conflict { current }),
    };
    let (phase, receipt, outcome) = match effect.dispatch().await {
        Delivery::Delivered { receipt } => (
            ClaimPhase::Committed,
            Some(receipt.clone()),
            Outcome::Ready(ClaimOutcome::Dispatched { receipt }),
        ),
        Delivery::NotSent { proof } => (
            ClaimPhase::ProvenNotSent,
            None,
            Outcome::Ready(ClaimOutcome::NotSent { proof }),
        ),
        Delivery::Unknown { reason } => (ClaimPhase::Unknown, None, Outcome::Suspended(reason)),
    };
    let head = settle(authority, scope, applying, id, phase, receipt).await?;
    Ok(Proceeded::Ran(outcome.claimed(authority, id, head)))
}

async fn recover_without_redispatch(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    observed: &RecordHead,
    lease: &AdmissionLease,
    request: &ClaimRequest,
    effect: &impl ClaimedEffect,
) -> Result<Proceeded<Claimed>, ClaimError> {
    lease.current(observed.record(), clock)?;
    let id = request.id;
    match effect.inspect().await {
        Inspection::Committed { receipt } => {
            let head = settle(
                authority,
                scope,
                observed.clone(),
                id,
                ClaimPhase::Committed,
                Some(receipt.clone()),
            )
            .await?;
            Ok(Proceeded::Ran(Claimed {
                outcome: ClaimOutcome::Observed {
                    receipt: Some(receipt),
                },
                head,
            }))
        }
        Inspection::NotSent { .. } => {
            let head = settle(
                authority,
                scope,
                observed.clone(),
                id,
                ClaimPhase::ProvenNotSent,
                None,
            )
            .await?;
            dispatch_once(authority, scope, clock, &head, lease, id, effect).await
        }
        Inspection::Unresolved { reason } => {
            let head = settle(
                authority,
                scope,
                observed.clone(),
                id,
                ClaimPhase::Unknown,
                None,
            )
            .await?;
            Ok(Proceeded::Ran(
                Outcome::Suspended(reason).claimed(authority, id, head),
            ))
        }
    }
}

enum Outcome {
    Ready(ClaimOutcome),
    Suspended(String),
}

impl Outcome {
    fn claimed(self, authority: &RecordAuthority, id: Digest, head: RecordHead) -> Claimed {
        let outcome = match self {
            Outcome::Ready(outcome) => outcome,
            Outcome::Suspended(detail) => ClaimOutcome::Suspended {
                reason: UNRESOLVED_EFFECT,
                detail,
                inspection: vec![
                    format!("{}@{}", authority.record_ref(), head.revision()),
                    format!("claim:{id}"),
                ],
            },
        };
        Claimed { outcome, head }
    }
}

async fn settle(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    mut head: RecordHead,
    id: Digest,
    settling: ClaimPhase,
    receipt: Option<String>,
) -> Result<RecordHead, ClaimError> {
    loop {
        if entry(&head, id).is_some_and(|entry| entry.phase == settling && entry.receipt == receipt)
        {
            return Ok(head);
        }
        let record = advanced(&head, id, settling, receipt.clone(), None)?;
        match authority
            .update(scope, Some(head.revision()), &record)
            .await?
        {
            CompareResult::Stored(stored) => return Ok(stored),
            CompareResult::Conflict { .. } => {
                head = match authority
                    .read(scope.cancel)
                    .await
                    .map_err(RecordUpdateError::from)?
                {
                    Some(current) => current,
                    None => return Err(ClaimError::Vanished { id, settling }),
                };
            }
        }
    }
}

fn advanced(
    head: &RecordHead,
    id: Digest,
    settling: ClaimPhase,
    receipt: Option<String>,
    epoch: Option<u64>,
) -> Result<WorkRecord, ClaimError> {
    let mut record = head.record().clone();
    let Some(entry) = record.claims.iter_mut().find(|entry| entry.id == id) else {
        return Err(ClaimError::Vanished { id, settling });
    };
    if !entry.phase.precedes(settling) {
        return Err(ClaimError::Contested {
            id,
            recorded: entry.phase,
            settling,
        });
    }
    entry.phase = settling;
    entry.receipt = receipt;
    if let Some(epoch) = epoch {
        entry.epoch = epoch;
    }
    Ok(record)
}

fn entry(head: &RecordHead, id: Digest) -> Option<&ClaimEntry> {
    head.record().claims.iter().find(|entry| entry.id == id)
}

fn same_identity(entry: &ClaimEntry, request: &ClaimRequest) -> Result<(), ClaimError> {
    let part = if entry.operation != request.operation {
        "operation"
    } else if entry.resource != request.resource {
        "resource"
    } else if entry.payload != request.payload {
        "payload"
    } else if entry.approval != request.approval {
        "approval"
    } else {
        return Ok(());
    };
    Err(ClaimError::IdentityConflict {
        id: request.id,
        part,
    })
}
