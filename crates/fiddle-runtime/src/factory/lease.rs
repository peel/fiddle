use fiddle_core::{Digest, GenerationId};

use super::claim::ClaimPhase;
use super::record::{ClaimEntry, CompareResult, LeaseEntry, RecordHead, WorkRecord};
use super::record_authority::{Proceeded, RecordAuthority, RecordScope, RecordUpdateError};

pub trait Clock {
    fn now_ms(&self) -> u64;
}

#[derive(Debug, thiserror::Error)]
pub enum LeaseError {
    #[error(
        "generation {generation} is admitted to `{owner}` at epoch {epoch} until \
         {expires_at_ms} ms, and the clock reads {now_ms} ms"
    )]
    Held {
        generation: Digest,
        owner: String,
        epoch: u64,
        expires_at_ms: u64,
        now_ms: u64,
    },

    #[error(
        "the lease at epoch {held} for generation {generation} is superseded; \
         the record holds {}",
        spelled(.current)
    )]
    Superseded {
        generation: Digest,
        held: u64,
        current: Option<u64>,
    },

    #[error(
        "the lease at epoch {epoch} for generation {generation} expired at \
         {expires_at_ms} ms, and the clock reads {now_ms} ms"
    )]
    Expired {
        generation: Digest,
        epoch: u64,
        expires_at_ms: u64,
        now_ms: u64,
    },

    #[error("generation {generation} reached epoch {epoch}, and no later epoch exists")]
    EpochExhausted { generation: Digest, epoch: u64 },

    #[error(
        "a lease term of {term_ms} ms from {now_ms} ms passes the last instant a lease can name"
    )]
    TermOverflow { now_ms: u64, term_ms: u64 },

    #[error("the record already holds the claim {id}; a claim identity is never reused")]
    ClaimTaken { id: Digest },

    #[error(transparent)]
    Update(#[from] RecordUpdateError),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdmissionLease {
    generation: GenerationId,
    owner: String,
    epoch: u64,
    expires_at_ms: u64,
}

impl AdmissionLease {
    pub fn generation(&self) -> GenerationId {
        self.generation
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn expires_at_ms(&self) -> u64 {
        self.expires_at_ms
    }

    pub fn held_by(
        record: &WorkRecord,
        generation: GenerationId,
        owner: &str,
    ) -> Option<AdmissionLease> {
        held(record, generation)
            .filter(|entry| entry.owner == owner)
            .map(|entry| AdmissionLease {
                generation,
                owner: entry.owner.clone(),
                epoch: entry.epoch,
                expires_at_ms: entry.expires_at_ms,
            })
    }

    pub fn current(&self, record: &WorkRecord, clock: &dyn Clock) -> Result<(), LeaseError> {
        let now_ms = clock.now_ms();
        match held(record, self.generation) {
            Some(entry) if entry.epoch == self.epoch && entry.owner == self.owner => {
                match now_ms < entry.expires_at_ms {
                    true => Ok(()),
                    false => Err(LeaseError::Expired {
                        generation: self.generation.0,
                        epoch: entry.epoch,
                        expires_at_ms: entry.expires_at_ms,
                        now_ms,
                    }),
                }
            }
            other => Err(LeaseError::Superseded {
                generation: self.generation.0,
                held: self.epoch,
                current: other.map(|entry| entry.epoch),
            }),
        }
    }

    fn entry(&self) -> LeaseEntry {
        LeaseEntry {
            generation: self.generation,
            owner: self.owner.clone(),
            epoch: self.epoch,
            expires_at_ms: self.expires_at_ms,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Admitted {
    pub lease: AdmissionLease,
    pub head: RecordHead,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaimRequest {
    pub id: Digest,
    pub operation: String,
    pub resource: String,
    pub payload: Digest,
    pub approval: Option<Digest>,
}

pub async fn acquire(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    observed: Option<&RecordHead>,
    generation: GenerationId,
    owner: &str,
    term_ms: u64,
) -> Result<Proceeded<Admitted>, LeaseError> {
    let now_ms = clock.now_ms();
    let base = observed.map_or_else(
        || WorkRecord::empty(authority.work().clone()),
        |head| head.record().clone(),
    );
    let epoch = match held(&base, generation) {
        Some(entry) if now_ms < entry.expires_at_ms => {
            return Err(LeaseError::Held {
                generation: generation.0,
                owner: entry.owner.clone(),
                epoch: entry.epoch,
                expires_at_ms: entry.expires_at_ms,
                now_ms,
            })
        }
        Some(entry) => entry
            .epoch
            .checked_add(1)
            .ok_or(LeaseError::EpochExhausted {
                generation: generation.0,
                epoch: entry.epoch,
            })?,
        None => 1,
    };
    let lease = AdmissionLease {
        generation,
        owner: owner.to_string(),
        epoch,
        expires_at_ms: expiry(now_ms, term_ms)?,
    };
    admit(authority, scope, observed, base, lease).await
}

pub async fn renew(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    observed: &RecordHead,
    lease: &AdmissionLease,
    term_ms: u64,
) -> Result<Proceeded<Admitted>, LeaseError> {
    lease.current(observed.record(), clock)?;
    let renewed = AdmissionLease {
        expires_at_ms: expiry(clock.now_ms(), term_ms)?,
        ..lease.clone()
    };
    admit(
        authority,
        scope,
        Some(observed),
        observed.record().clone(),
        renewed,
    )
    .await
}

pub async fn claim(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    observed: &RecordHead,
    lease: &AdmissionLease,
    request: ClaimRequest,
) -> Result<Proceeded<RecordHead>, LeaseError> {
    lease.current(observed.record(), clock)?;
    if observed
        .record()
        .claims
        .iter()
        .any(|entry| entry.id == request.id)
    {
        return Err(LeaseError::ClaimTaken { id: request.id });
    }
    let mut record = observed.record().clone();
    record.claims.push(ClaimEntry {
        id: request.id,
        operation: request.operation,
        resource: request.resource,
        payload: request.payload,
        approval: request.approval,
        epoch: lease.epoch,
        phase: ClaimPhase::Prepared,
        receipt: None,
        bar: None,
    });
    match authority
        .update(scope, Some(observed.revision()), &record)
        .await?
    {
        CompareResult::Stored(head) => Ok(Proceeded::Ran(head)),
        CompareResult::Conflict { current } => Ok(Proceeded::Conflict { current }),
    }
}

async fn admit(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    observed: Option<&RecordHead>,
    mut record: WorkRecord,
    lease: AdmissionLease,
) -> Result<Proceeded<Admitted>, LeaseError> {
    record
        .leases
        .retain(|entry| entry.generation != lease.generation);
    record.leases.push(lease.entry());
    let expected = observed.map(|head| head.revision());
    match authority.update(scope, expected, &record).await? {
        CompareResult::Stored(head) => Ok(Proceeded::Ran(Admitted { lease, head })),
        CompareResult::Conflict { current } => Ok(Proceeded::Conflict { current }),
    }
}

fn held(record: &WorkRecord, generation: GenerationId) -> Option<&LeaseEntry> {
    record
        .leases
        .iter()
        .find(|entry| entry.generation == generation)
}

fn expiry(now_ms: u64, term_ms: u64) -> Result<u64, LeaseError> {
    now_ms
        .checked_add(term_ms)
        .ok_or(LeaseError::TermOverflow { now_ms, term_ms })
}

fn spelled(current: &Option<u64>) -> String {
    match current {
        Some(epoch) => format!("epoch {epoch}"),
        None => "no lease".to_string(),
    }
}
