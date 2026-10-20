use std::cmp::Ordering;

use fiddle_core::{BudgetError, BudgetLimits, Digest, GenerationId, Limit, Spent};

use super::budget::{admit_money, overrun, AccountingError, Pricing, Reservation};
use super::lease::{AdmissionLease, Clock, LeaseError};
use super::record::{
    AccountEntry, Amendment, Basis, CompareResult, Purpose, RecordHead, ReservationEntry,
    Settlement, WorkRecord,
};
use super::record_authority::{Proceeded, RecordAuthority, RecordScope, RecordUpdateError};

const ENVELOPE: &str = "record.reservation";

#[derive(Debug, thiserror::Error)]
pub enum ReservationError {
    #[error("generation {generation} has no budget account; open one before reserving")]
    NoAccount { generation: Digest },

    #[error(
        "generation {generation} already has a budget account with other terms; \
         only an operator amendment changes its limits"
    )]
    AccountExists { generation: Digest },

    #[error(
        "{limit} is {max}, and with the verification allowance of {withheld} withheld this \
         implementation envelope would bring the total to {wanted}"
    )]
    VerificationWithheld {
        limit: Limit,
        wanted: u64,
        max: u64,
        withheld: u64,
    },

    #[error(
        "{limit} leaves the verification envelopes {allowance} after an implementation \
         overrun, and this verification envelope would bring their total to {wanted}"
    )]
    VerificationAllowance {
        limit: Limit,
        wanted: u64,
        allowance: u64,
    },

    #[error(transparent)]
    Accounting(#[from] AccountingError),

    #[error("the record already holds the envelope {id}; an envelope identity is never reused")]
    Taken { id: Digest },

    #[error(
        "epoch {epoch} holds the open envelope {id}; an admitted attempt reserves one \
         envelope at a time and settles it before it reserves another"
    )]
    EnvelopeOpen { id: Digest, epoch: u64 },

    #[error("the record holds no envelope {id} for this generation")]
    NotReserved { id: Digest },

    #[error("the envelope {id} is already settled with another charge; an envelope settles once")]
    SettledDifferently { id: Digest },

    #[error(
        "the envelope {id} was reserved at epoch {reserved}; epoch {settling} cannot know its \
         use and settles it only as unknown"
    )]
    ForeignMeasure {
        id: Digest,
        reserved: u64,
        settling: u64,
    },

    #[error("an amendment must raise at least one limit and lower none")]
    NotAnIncrease,

    #[error("an amendment needs a non-empty {0}")]
    EmptyField(&'static str),

    #[error(transparent)]
    Lease(#[from] LeaseError),

    #[error(transparent)]
    Update(#[from] RecordUpdateError),
}

impl From<BudgetError> for ReservationError {
    fn from(error: BudgetError) -> ReservationError {
        ReservationError::Accounting(AccountingError::Budget(error))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvelopeRequest {
    pub label: String,
    pub purpose: Purpose,
    pub allowance: Reservation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvelopeUse {
    Measured(Spent),
    Unknown,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Settled {
    Stored(Box<RecordHead>),
    Replayed,
}

pub fn envelope_id(generation: GenerationId, epoch: u64, label: &str) -> Digest {
    Digest::of_fields(
        ENVELOPE,
        &[&generation.0 .0, &epoch.to_be_bytes(), label.as_bytes()],
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn open_account(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    observed: Option<&RecordHead>,
    generation: GenerationId,
    limits: BudgetLimits,
    verification: Spent,
    pricing: Option<&Pricing>,
) -> Result<Proceeded<RecordHead>, ReservationError> {
    admit_money(&limits, pricing)?;
    limits.admit(&Spent::default(), &verification, clock.now_ms())?;
    let mut record = observed.map_or_else(
        || WorkRecord::empty(authority.work().clone()),
        |head| head.record().clone(),
    );
    if let Some(existing) = account(&record, generation) {
        return match (
            existing.limits == limits && existing.verification == verification,
            observed,
        ) {
            (true, Some(head)) => Ok(Proceeded::Ran(head.clone())),
            _ => Err(ReservationError::AccountExists {
                generation: generation.0,
            }),
        };
    }
    record.accounts.push(AccountEntry {
        generation,
        limits,
        verification,
        amendments: vec![],
    });
    written(
        authority
            .update(scope, observed.map(RecordHead::revision), &record)
            .await?,
    )
}

pub async fn reserve(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    lease: &AdmissionLease,
    observed: &RecordHead,
    request: EnvelopeRequest,
) -> Result<Proceeded<RecordHead>, ReservationError> {
    let record = observed.record();
    lease.current(record, clock)?;
    let generation = lease.generation();
    let account = account(record, generation).ok_or(ReservationError::NoAccount {
        generation: generation.0,
    })?;
    let id = envelope_id(generation, lease.epoch(), &request.label);
    if record.reservations.iter().any(|entry| entry.id == id) {
        return Err(ReservationError::Taken { id });
    }
    if let Some(open) = record.reservations.iter().find(|entry| {
        entry.generation == generation && entry.epoch == lease.epoch() && entry.settlement.is_none()
    }) {
        return Err(ReservationError::EnvelopeOpen {
            id: open.id,
            epoch: open.epoch,
        });
    }
    let limits = account.effective();
    if limits.max_cost_micros.is_some() && request.allowance.cost.is_none() {
        return Err(AccountingError::MoneyWithoutPrice.into());
    }
    let (implementation, verification) = totals(record, generation)?;
    let wanted = request.allowance.spent();
    let now_ms = clock.now_ms();
    let committed = implementation.checked_add(&verification)?;
    match request.purpose {
        Purpose::Verification => {
            let room = withheld_room(limits, &account.verification);
            let implementation_within = floor(&implementation, &room);
            let counted = implementation_within.checked_add(&verification)?;
            limits
                .admit(&counted, &wanted, now_ms)
                .map_err(|refused| match refused {
                    BudgetError::Exhausted { limit, wanted, max }
                        if quantity(&implementation_within, limit)
                            != quantity(&implementation, limit) =>
                    {
                        let taken = quantity(&implementation_within, limit);
                        ReservationError::VerificationAllowance {
                            limit,
                            wanted: wanted.saturating_sub(taken),
                            allowance: max.saturating_sub(taken),
                        }
                    }
                    refused => refused.into(),
                })?;
        }
        Purpose::Implementation => {
            let withheld =
                implementation.checked_add(&ceiling(&account.verification, &verification))?;
            if let Err(refused) = limits.admit(&withheld, &wanted, now_ms) {
                return Err(match (refused, limits.admit(&committed, &wanted, now_ms)) {
                    (BudgetError::Exhausted { limit, wanted, max }, Ok(_)) => {
                        ReservationError::VerificationWithheld {
                            limit,
                            wanted,
                            max,
                            withheld: quantity(&account.verification, limit),
                        }
                    }
                    (refused, _) => refused.into(),
                });
            }
        }
    }
    let mut next = record.clone();
    next.reservations.push(ReservationEntry {
        id,
        generation,
        epoch: lease.epoch(),
        purpose: request.purpose,
        allowance: request.allowance,
        settlement: None,
    });
    written(
        authority
            .update(scope, Some(observed.revision()), &next)
            .await?,
    )
}

pub async fn settle(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    lease: &AdmissionLease,
    observed: &RecordHead,
    id: Digest,
    used: EnvelopeUse,
) -> Result<Proceeded<Settled>, ReservationError> {
    let Some(next) = settled(observed.record(), clock, lease, id, used)? else {
        return Ok(Proceeded::Ran(Settled::Replayed));
    };
    Ok(
        match authority
            .update(scope, Some(observed.revision()), &next)
            .await?
        {
            CompareResult::Stored(head) => Proceeded::Ran(Settled::Stored(Box::new(head))),
            CompareResult::Conflict { current } => Proceeded::Conflict { current },
        },
    )
}

pub(crate) fn settled(
    record: &WorkRecord,
    clock: &dyn Clock,
    lease: &AdmissionLease,
    id: Digest,
    used: EnvelopeUse,
) -> Result<Option<WorkRecord>, ReservationError> {
    let position = record
        .reservations
        .iter()
        .position(|entry| entry.id == id && entry.generation == lease.generation())
        .ok_or(ReservationError::NotReserved { id })?;
    let entry = &record.reservations[position];
    if entry.epoch != lease.epoch() {
        lease.current(record, clock)?;
        if let EnvelopeUse::Measured(_) = used {
            return Err(ReservationError::ForeignMeasure {
                id,
                reserved: entry.epoch,
                settling: lease.epoch(),
            });
        }
    }
    let allowed = entry.allowance.spent();
    let settlement = match used {
        EnvelopeUse::Measured(charged) => Settlement {
            basis: Basis::Measured,
            charged,
            overrun: overrun(&charged, &allowed),
        },
        EnvelopeUse::Unknown => Settlement {
            basis: Basis::Unknown,
            charged: allowed,
            overrun: None,
        },
    };
    match &entry.settlement {
        Some(existing) if *existing == settlement => return Ok(None),
        Some(_) => return Err(ReservationError::SettledDifferently { id }),
        None => {}
    }
    let mut next = record.clone();
    next.reservations[position].settlement = Some(settlement);
    Ok(Some(next))
}

pub async fn amend(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    observed: &RecordHead,
    generation: GenerationId,
    amendment: Amendment,
) -> Result<Proceeded<RecordHead>, ReservationError> {
    if amendment.operator.is_empty() {
        return Err(ReservationError::EmptyField("operator"));
    }
    if amendment.reason.is_empty() {
        return Err(ReservationError::EmptyField("reason"));
    }
    amendment.limits.validate()?;
    let mut record = observed.record().clone();
    let account = record
        .accounts
        .iter_mut()
        .find(|account| account.generation == generation)
        .ok_or(ReservationError::NoAccount {
            generation: generation.0,
        })?;
    if !raises(account.effective(), &amendment.limits) {
        return Err(ReservationError::NotAnIncrease);
    }
    account.amendments.push(amendment);
    written(
        authority
            .update(scope, Some(observed.revision()), &record)
            .await?,
    )
}

pub fn implementation_room(
    record: &WorkRecord,
    generation: GenerationId,
) -> Result<Option<Spent>, BudgetError> {
    let Some(account) = account(record, generation) else {
        return Ok(None);
    };
    let (implementation, verification) = totals(record, generation)?;
    let withheld = implementation.checked_add(&ceiling(&account.verification, &verification))?;
    let limits = account.effective();
    Ok(Some(Spent {
        calls: limits.max_calls.saturating_sub(withheld.calls),
        processed_tokens: limits
            .max_processed_tokens
            .saturating_sub(withheld.processed_tokens),
        cost_micros: limits
            .max_cost_micros
            .map_or(u64::MAX, |max| max.saturating_sub(withheld.cost_micros)),
    }))
}

fn account(record: &WorkRecord, generation: GenerationId) -> Option<&AccountEntry> {
    record
        .accounts
        .iter()
        .find(|account| account.generation == generation)
}

fn totals(record: &WorkRecord, generation: GenerationId) -> Result<(Spent, Spent), BudgetError> {
    let sum = |purpose: Purpose| {
        record
            .reservations
            .iter()
            .filter(|entry| entry.generation == generation && entry.purpose == purpose)
            .try_fold(Spent::default(), |total, entry| {
                total.checked_add(&entry.charged())
            })
    };
    Ok((sum(Purpose::Implementation)?, sum(Purpose::Verification)?))
}

fn ceiling(left: &Spent, right: &Spent) -> Spent {
    Spent {
        calls: left.calls.max(right.calls),
        processed_tokens: left.processed_tokens.max(right.processed_tokens),
        cost_micros: left.cost_micros.max(right.cost_micros),
    }
}

fn withheld_room(limits: &BudgetLimits, verification: &Spent) -> Spent {
    Spent {
        calls: limits.max_calls.saturating_sub(verification.calls),
        processed_tokens: limits
            .max_processed_tokens
            .saturating_sub(verification.processed_tokens),
        cost_micros: limits
            .max_cost_micros
            .map_or(u64::MAX, |max| max.saturating_sub(verification.cost_micros)),
    }
}

fn floor(left: &Spent, right: &Spent) -> Spent {
    Spent {
        calls: left.calls.min(right.calls),
        processed_tokens: left.processed_tokens.min(right.processed_tokens),
        cost_micros: left.cost_micros.min(right.cost_micros),
    }
}

fn quantity(spent: &Spent, limit: Limit) -> u64 {
    match limit {
        Limit::Calls => spent.calls,
        Limit::ProcessedTokens => spent.processed_tokens,
        Limit::CostMicros => spent.cost_micros,
    }
}

fn raises(before: &BudgetLimits, after: &BudgetLimits) -> bool {
    let money = match (before.max_cost_micros, after.max_cost_micros) {
        (None, None) => Some(Ordering::Equal),
        (Some(_), None) => Some(Ordering::Greater),
        (None, Some(_)) => None,
        (Some(before), Some(after)) => Some(after.cmp(&before)),
    };
    let orders = [
        Some(after.max_calls.cmp(&before.max_calls)),
        Some(after.max_processed_tokens.cmp(&before.max_processed_tokens)),
        money,
        Some(after.expires_at_unix_ms.cmp(&before.expires_at_unix_ms)),
    ];
    orders
        .iter()
        .all(|order| matches!(order, Some(Ordering::Equal | Ordering::Greater)))
        && orders.contains(&Some(Ordering::Greater))
}

fn written(result: CompareResult) -> Result<Proceeded<RecordHead>, ReservationError> {
    Ok(match result {
        CompareResult::Stored(head) => Proceeded::Ran(head),
        CompareResult::Conflict { current } => Proceeded::Conflict { current },
    })
}
