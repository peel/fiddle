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
            ) | (ClaimPhase::Prepared, ClaimPhase::Committed)
                | (
                    ClaimPhase::Applying,
                    ClaimPhase::Committed | ClaimPhase::ProvenNotSent | ClaimPhase::Unknown
                )
                | (
                    ClaimPhase::Unknown,
                    ClaimPhase::Committed | ClaimPhase::ProvenNotSent
                )
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum DispatchBar {
    Deadline { at_ms: u64 },
    Precondition { revision: String },
    Fence { token: u64 },
}

impl DispatchBar {
    pub fn kind(&self) -> &'static str {
        match self {
            DispatchBar::Deadline { .. } => "deadline",
            DispatchBar::Precondition { .. } => "precondition",
            DispatchBar::Fence { .. } => "fence",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ArrivalBarred {
    DispatchDeadline,
    FailedPrecondition { current: String },
    DestinationFence { token: u64 },
    Unindexed { claimed_at_ms: u64, bound_ms: u64 },
}

impl ArrivalBarred {
    pub fn kind(&self) -> &'static str {
        match self {
            ArrivalBarred::DispatchDeadline => "deadline",
            ArrivalBarred::FailedPrecondition { .. } => "precondition",
            ArrivalBarred::DestinationFence { .. } => "fence",
            ArrivalBarred::Unindexed { .. } => "absence",
        }
    }

    fn holds(&self, carried: Option<&DispatchBar>, now_ms: u64) -> bool {
        match (carried, self) {
            (
                _,
                ArrivalBarred::Unindexed {
                    claimed_at_ms,
                    bound_ms,
                },
            ) => now_ms >= claimed_at_ms.saturating_add(*bound_ms),
            (Some(DispatchBar::Deadline { at_ms }), ArrivalBarred::DispatchDeadline) => {
                now_ms > *at_ms
            }
            (
                Some(DispatchBar::Precondition { revision }),
                ArrivalBarred::FailedPrecondition { current },
            ) => current != revision,
            (
                Some(DispatchBar::Fence { token }),
                ArrivalBarred::DestinationFence { token: held },
            ) => held > token,
            _ => false,
        }
    }
}

pub enum Delivery {
    Delivered { receipt: String },
    NotSent { proof: String },
    Unknown { reason: String },
}

pub enum Inspection {
    Committed {
        receipt: String,
    },
    NotSent {
        barred: ArrivalBarred,
        proof: String,
    },
    Unresolved {
        reason: String,
    },
}

pub trait ClaimedEffect {
    fn bar(&self) -> Option<DispatchBar>;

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
        "the claim {id} was claimed again at epoch {current}, so the {settling:?} result \
         from epoch {held} is not written"
    )]
    Reclaimed {
        id: Digest,
        held: u64,
        current: u64,
        settling: ClaimPhase,
    },

    #[error(
        "the record no longer holds the claim {id}, so the {settling:?} result is not written"
    )]
    Vanished { id: Digest, settling: ClaimPhase },

    #[error("the claim {id} would dispatch behind a {bar} bar that does not bind this dispatch")]
    Unbound { id: Digest, bar: &'static str },

    #[error(transparent)]
    Lease(#[from] LeaseError),

    #[error(transparent)]
    Update(#[from] RecordUpdateError),

    #[error("the admission lease cannot be renewed while the claim runs: {0}")]
    Renewal(String),
}

pub trait Renewer {
    fn refresh(
        &mut self,
        head: RecordHead,
    ) -> impl Future<Output = Result<Proceeded<RecordHead>, ClaimError>>;

    fn kept<F: Future>(
        &mut self,
        head: RecordHead,
        deadline_ms: Option<u64>,
        work: F,
    ) -> impl Future<Output = Result<Proceeded<(F::Output, RecordHead)>, ClaimError>>;
}

pub struct Unrenewed;

impl Renewer for Unrenewed {
    async fn refresh(&mut self, head: RecordHead) -> Result<Proceeded<RecordHead>, ClaimError> {
        Ok(Proceeded::Ran(head))
    }

    async fn kept<F: Future>(
        &mut self,
        head: RecordHead,
        _deadline_ms: Option<u64>,
        work: F,
    ) -> Result<Proceeded<(F::Output, RecordHead)>, ClaimError> {
        Ok(Proceeded::Ran((work.await, head)))
    }
}

macro_rules! proceed {
    ($outcome:expr) => {
        match $outcome {
            Proceeded::Ran(value) => value,
            Proceeded::Conflict { current } => return Ok(Proceeded::Conflict { current }),
        }
    };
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
    run_renewing(
        authority,
        scope,
        clock,
        observed,
        lease,
        request,
        effect,
        &mut Unrenewed,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_renewing(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    observed: &RecordHead,
    lease: &AdmissionLease,
    request: &ClaimRequest,
    effect: &impl ClaimedEffect,
    renewer: &mut impl Renewer,
) -> Result<Proceeded<Claimed>, ClaimError> {
    let observed = proceed!(renewer.refresh(observed.clone()).await?);
    let head = match entry(&observed, request.id) {
        None => proceed!(claim(authority, scope, clock, &observed, lease, request.clone()).await?),
        Some(entry) => {
            same_identity(entry, request)?;
            match entry.phase {
                ClaimPhase::Applying | ClaimPhase::Unknown => {
                    return recover_without_redispatch(
                        authority, scope, clock, &observed, lease, request, effect, renewer,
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
                ClaimPhase::Prepared => observed.clone(),
                ClaimPhase::ProvenNotSent => {
                    return dispatch_once(
                        authority,
                        scope,
                        clock,
                        observed.clone(),
                        lease,
                        request.id,
                        effect,
                        renewer,
                    )
                    .await;
                }
            }
        }
    };
    inspect_before_dispatch(
        authority, scope, clock, head, lease, request.id, effect, renewer,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn inspect_before_dispatch(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    head: RecordHead,
    lease: &AdmissionLease,
    id: Digest,
    effect: &impl ClaimedEffect,
    renewer: &mut impl Renewer,
) -> Result<Proceeded<Claimed>, ClaimError> {
    lease.current(head.record(), clock)?;
    let (inspected, head) = proceed!(renewer.kept(head, None, effect.inspect()).await?);
    let head = proceed!(renewer.refresh(head).await?);
    match inspected {
        Inspection::Committed { receipt } => {
            let head = proceed!(
                record_once(
                    authority,
                    scope,
                    &head,
                    id,
                    ClaimPhase::Committed,
                    Some(receipt.clone()),
                )
                .await?
            );
            let observed = ClaimOutcome::Observed {
                receipt: Some(receipt),
            };
            Ok(Proceeded::Ran(
                Outcome::Ready(observed).claimed(authority, id, head),
            ))
        }
        Inspection::NotSent {
            barred:
                barred @ ArrivalBarred::Unindexed {
                    claimed_at_ms,
                    bound_ms,
                },
            proof,
        } if !barred.holds(None, clock.now_ms()) => Ok(Proceeded::Ran(
            Outcome::Suspended(unindexed(&proof, claimed_at_ms, bound_ms))
                .claimed(authority, id, head),
        )),
        Inspection::NotSent { .. } | Inspection::Unresolved { .. } => {
            dispatch_once(authority, scope, clock, head, lease, id, effect, renewer).await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_once(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    head: RecordHead,
    lease: &AdmissionLease,
    id: Digest,
    effect: &impl ClaimedEffect,
    renewer: &mut impl Renewer,
) -> Result<Proceeded<Claimed>, ClaimError> {
    let head = &proceed!(renewer.refresh(head).await?);
    lease.current(head.record(), clock)?;
    let bar = effect.bar();
    let unbound = match &bar {
        Some(DispatchBar::Fence { token }) => *token != lease.epoch(),
        Some(DispatchBar::Deadline { at_ms }) => *at_ms <= clock.now_ms(),
        Some(DispatchBar::Precondition { .. }) | None => false,
    };
    if let Some(bar) = bar.as_ref().filter(|_| unbound) {
        return Err(ClaimError::Unbound {
            id,
            bar: bar.kind(),
        });
    }
    let deadline_ms = match &bar {
        Some(DispatchBar::Deadline { at_ms }) => Some(*at_ms),
        _ => None,
    };
    let record = advanced(
        head,
        id,
        None,
        ClaimPhase::Applying,
        None,
        Some((lease.epoch(), bar)),
    )?;
    let applying = match authority
        .update(scope, Some(head.revision()), &record)
        .await?
    {
        CompareResult::Stored(head) => head,
        CompareResult::Conflict { current } => return Ok(Proceeded::Conflict { current }),
    };
    let (delivered, applying) = proceed!(
        renewer
            .kept(applying, deadline_ms, effect.dispatch())
            .await?
    );
    let (phase, receipt, outcome) = match delivered {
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
    let (applying, unrenewed) = match renewer.refresh(applying.clone()).await {
        Ok(Proceeded::Ran(renewed)) => (renewed, None),
        Ok(Proceeded::Conflict { current }) => {
            (applying, Some(Ok(Proceeded::Conflict { current })))
        }
        Err(error) => (applying, Some(Err(error))),
    };
    let head = settle(
        authority,
        scope,
        applying,
        id,
        lease.epoch(),
        phase,
        receipt,
    )
    .await?;
    if let Some(unrenewed) = unrenewed {
        return unrenewed;
    }
    Ok(Proceeded::Ran(outcome.claimed(authority, id, head)))
}

#[allow(clippy::too_many_arguments)]
async fn recover_without_redispatch(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    observed: &RecordHead,
    lease: &AdmissionLease,
    request: &ClaimRequest,
    effect: &impl ClaimedEffect,
    renewer: &mut impl Renewer,
) -> Result<Proceeded<Claimed>, ClaimError> {
    lease.current(observed.record(), clock)?;
    let id = request.id;
    let carried = entry(observed, id).and_then(|entry| entry.bar.clone());
    let (inspected, observed) = proceed!(
        renewer
            .kept(observed.clone(), None, effect.inspect())
            .await?
    );
    let observed = &proceed!(renewer.refresh(observed).await?);
    let (settling, receipt, outcome) = match inspected {
        Inspection::Committed { receipt } => (
            ClaimPhase::Committed,
            Some(receipt.clone()),
            Some(Outcome::Ready(ClaimOutcome::Observed {
                receipt: Some(receipt),
            })),
        ),
        Inspection::NotSent { barred, .. } if barred.holds(carried.as_ref(), clock.now_ms()) => {
            (ClaimPhase::ProvenNotSent, None, None)
        }
        Inspection::NotSent {
            barred:
                ArrivalBarred::Unindexed {
                    claimed_at_ms,
                    bound_ms,
                },
            proof,
        } => (
            ClaimPhase::Unknown,
            None,
            Some(Outcome::Suspended(unindexed(
                &proof,
                claimed_at_ms,
                bound_ms,
            ))),
        ),
        Inspection::NotSent { barred, .. } => (
            ClaimPhase::Unknown,
            None,
            Some(Outcome::Suspended(format!(
                "the inspection names a {} bar, and the claimed dispatch carried {}",
                barred.kind(),
                carried.as_ref().map_or("no bar", DispatchBar::kind)
            ))),
        ),
        Inspection::Unresolved { reason } => {
            (ClaimPhase::Unknown, None, Some(Outcome::Suspended(reason)))
        }
    };
    let head = match record_once(authority, scope, observed, id, settling, receipt).await? {
        Proceeded::Ran(head) => head,
        Proceeded::Conflict { current } => return Ok(Proceeded::Conflict { current }),
    };
    match outcome {
        None => dispatch_once(authority, scope, clock, head, lease, id, effect, renewer).await,
        Some(outcome) => Ok(Proceeded::Ran(outcome.claimed(authority, id, head))),
    }
}

fn unindexed(proof: &str, claimed_at_ms: u64, bound_ms: u64) -> String {
    format!(
        "{proof}; the claim was taken at {}, and its absence settles it as not sent from {}",
        instant(claimed_at_ms),
        instant(claimed_at_ms.saturating_add(bound_ms))
    )
}

fn instant(at_ms: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(at_ms) * 1_000_000)
        .ok()
        .and_then(|moment| {
            moment
                .format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| format!("{at_ms} ms after the epoch"))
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

async fn record_once(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    observed: &RecordHead,
    id: Digest,
    settling: ClaimPhase,
    receipt: Option<String>,
) -> Result<Proceeded<RecordHead>, ClaimError> {
    if settled(observed, id, settling, &receipt) {
        return Ok(Proceeded::Ran(observed.clone()));
    }
    let record = advanced(observed, id, None, settling, receipt, None)?;
    match authority
        .update(scope, Some(observed.revision()), &record)
        .await?
    {
        CompareResult::Stored(head) => Ok(Proceeded::Ran(head)),
        CompareResult::Conflict { current } => Ok(Proceeded::Conflict { current }),
    }
}

async fn settle(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    mut head: RecordHead,
    id: Digest,
    held: u64,
    settling: ClaimPhase,
    receipt: Option<String>,
) -> Result<RecordHead, ClaimError> {
    loop {
        if settled(&head, id, settling, &receipt) {
            return Ok(head);
        }
        let record = advanced(&head, id, Some(held), settling, receipt.clone(), None)?;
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

fn settled(head: &RecordHead, id: Digest, settling: ClaimPhase, receipt: &Option<String>) -> bool {
    entry(head, id).is_some_and(|entry| entry.phase == settling && &entry.receipt == receipt)
}

fn advanced(
    head: &RecordHead,
    id: Digest,
    held: Option<u64>,
    settling: ClaimPhase,
    receipt: Option<String>,
    claimed: Option<(u64, Option<DispatchBar>)>,
) -> Result<WorkRecord, ClaimError> {
    let mut record = head.record().clone();
    let Some(entry) = record.claims.iter_mut().find(|entry| entry.id == id) else {
        return Err(ClaimError::Vanished { id, settling });
    };
    if let Some(held) = held.filter(|held| *held != entry.epoch) {
        return Err(ClaimError::Reclaimed {
            id,
            held,
            current: entry.epoch,
            settling,
        });
    }
    if !entry.phase.precedes(settling) {
        return Err(ClaimError::Contested {
            id,
            recorded: entry.phase,
            settling,
        });
    }
    entry.phase = settling;
    entry.receipt = receipt;
    if let Some((epoch, bar)) = claimed {
        entry.epoch = epoch;
        entry.bar = bar;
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
