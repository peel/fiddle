use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use fiddle_core::{BudgetLimits, Digest, Spent};
use rig_core::completion::{
    CompletionError, CompletionModel, CompletionRequest, CompletionResponse, Usage,
};
use rig_core::streaming::StreamingCompletionResponse;
use tokio_util::sync::CancellationToken;

use crate::factory::budget::{
    self, AccountingError, Pricing, ProviderContract, RequestBound, Reservation,
};
use crate::factory::lease::{AdmissionLease, Clock, LeaseError};
use crate::factory::record::RecordHead;
use crate::factory::reservation::EnvelopeUse;
use crate::gateway::{Protocol, Transport};

static LIVE: Mutex<Vec<(Digest, Weak<Shared>)>> = Mutex::new(Vec::new());

pub const STREAMING_UNACCOUNTED: &str =
    "an accounted model does not stream, because a streamed request is not debited before \
     dispatch";

#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    #[error(transparent)]
    Lease(#[from] LeaseError),

    #[error("the record holds no envelope {id} for the admitted generation")]
    NoEnvelope { id: Digest },

    #[error("the envelope {id} is already settled, so it pays for no further request")]
    Settled { id: Digest },

    #[error(
        "the envelope {id} was reserved at epoch {reserved}, and the lease holds epoch {held}"
    )]
    ForeignEpoch {
        id: Digest,
        reserved: u64,
        held: u64,
    },

    #[error("the generation of the envelope {id} holds no budget account")]
    NoAccount { id: Digest },

    #[error(
        "the envelope {id} prices requests at revision {envelope}, and the selected price \
         profile is revision {selected}"
    )]
    Revision {
        id: Digest,
        envelope: String,
        selected: String,
    },

    #[error(
        "the envelope {id} already has a live account in this process; its clones share the \
         one allowance, and a second account would grant it twice"
    )]
    Live { id: Digest },

    #[error(
        "the account of the envelope {id} already logs its model calls elsewhere, so the run's \
         own log would miss them"
    )]
    CallsLogged { id: Digest },

    #[error(transparent)]
    Accounting(#[from] AccountingError),
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Refused {
    #[error("the attempt envelope {envelope} refuses the request before dispatch: {refusal}")]
    Bounded {
        envelope: Digest,
        refusal: AccountingError,
    },

    #[error(
        "the request names no maximum output, so the attempt envelope {envelope} cannot bound \
         it and it was not sent"
    )]
    NoOutputCeiling { envelope: Digest },

    #[error("the attempt envelope {envelope} is cancelled, so the request was not sent")]
    Cancelled { envelope: Digest },

    #[error(
        "the attempt envelope {envelope} is closed for settlement, so the request was not sent"
    )]
    Closed { envelope: Digest },

    #[error(
        "the admission lease of the attempt envelope {envelope} expired at {expires_at_ms} ms, \
         so the request was not sent"
    )]
    LeaseLapsed {
        envelope: Digest,
        expires_at_ms: u64,
    },

    #[error(
        "the attempt envelope {envelope} was cancelled while the request was in flight; its \
         allowance is kept"
    )]
    CancelledInFlight { envelope: Digest },

    #[error(
        "the deadline at {expires_at_unix_ms} ms passed while the request was in flight; the \
         attempt envelope {envelope} keeps its allowance"
    )]
    Overdue {
        envelope: Digest,
        expires_at_unix_ms: u64,
    },
}

impl Refused {
    pub fn of(error: &CompletionError) -> Option<&Refused> {
        match error {
            CompletionError::RequestError(inner) => inner.downcast_ref::<Refused>(),
            _ => None,
        }
    }

    pub fn cancelled(&self) -> bool {
        matches!(
            self,
            Refused::Cancelled { .. } | Refused::CancelledInFlight { .. }
        )
    }

    fn into_error(self) -> CompletionError {
        CompletionError::RequestError(Box::new(self))
    }
}

#[derive(Clone, Debug)]
pub enum Metering {
    Tokens(ProviderContract),
    Priced(Pricing),
}

impl Metering {
    pub fn contract(&self) -> &ProviderContract {
        match self {
            Metering::Tokens(contract) => contract,
            Metering::Priced(pricing) => pricing.contract(),
        }
    }

    pub fn pricing(&self) -> Option<&Pricing> {
        match self {
            Metering::Tokens(_) => None,
            Metering::Priced(pricing) => Some(pricing),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Charge {
    Open,
    Reported,
    Unreported,
    Retained,
    Released,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestEntry {
    pub reserved: Spent,
    pub charged: Spent,
    pub charge: Charge,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Statement {
    pub envelope: Digest,
    pub allowance: Spent,
    pub charged: Spent,
    pub held: Spent,
    pub requests: Vec<RequestEntry>,
}

impl Statement {
    pub fn used(&self) -> Spent {
        saturating_add(&self.charged, &self.held)
    }
}

struct Shared {
    envelope: Digest,
    limits: BudgetLimits,
    lease: AdmissionLease,
    lease_expires_at_ms: AtomicU64,
    allowance: Spent,
    metering: Metering,
    clock: Arc<dyn Clock + Send + Sync>,
    cancel: CancellationToken,
    ledger: Mutex<Ledger>,
    calls: std::sync::OnceLock<crate::ledger::Calls>,
}

#[derive(Default)]
struct Ledger {
    charged: Spent,
    held: Spent,
    closed: bool,
    requests: Vec<RequestEntry>,
    exhausted: Option<Refused>,
}

#[derive(Clone)]
pub struct RequestAccount {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for RequestAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestAccount")
            .field("envelope", &self.shared.envelope)
            .field("allowance", &self.shared.allowance)
            .field("expires_at_unix_ms", &self.shared.limits.expires_at_unix_ms)
            .finish()
    }
}

impl RequestAccount {
    pub fn open(
        head: &RecordHead,
        lease: &AdmissionLease,
        envelope: Digest,
        metering: Metering,
        clock: Arc<dyn Clock + Send + Sync>,
        cancel: &CancellationToken,
    ) -> Result<RequestAccount, AccountError> {
        metering.contract().bounds_requests()?;
        let record = head.record();
        lease.current(record, clock.as_ref())?;
        let entry = record
            .reservations
            .iter()
            .find(|entry| entry.id == envelope && entry.generation == lease.generation())
            .ok_or(AccountError::NoEnvelope { id: envelope })?;
        if entry.epoch != lease.epoch() {
            return Err(AccountError::ForeignEpoch {
                id: envelope,
                reserved: entry.epoch,
                held: lease.epoch(),
            });
        }
        if entry.settlement.is_some() {
            return Err(AccountError::Settled { id: envelope });
        }
        let account = record
            .accounts
            .iter()
            .find(|account| account.generation == lease.generation())
            .ok_or(AccountError::NoAccount { id: envelope })?;
        priced_alike(envelope, &entry.allowance, metering.pricing())?;
        let allowance = entry.allowance.spent();
        let limits = BudgetLimits {
            max_calls: allowance.calls,
            max_processed_tokens: allowance.processed_tokens,
            max_cost_micros: entry.allowance.cost.as_ref().map(|cost| cost.micros),
            expires_at_unix_ms: account.effective().expires_at_unix_ms,
        };
        limits.validate().map_err(AccountingError::from)?;
        let mut live = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        live.retain(|(_, account)| account.strong_count() > 0);
        if live.iter().any(|(id, _)| *id == envelope) {
            return Err(AccountError::Live { id: envelope });
        }
        let shared = Arc::new(Shared {
            envelope,
            limits,
            lease: lease.clone(),
            lease_expires_at_ms: AtomicU64::new(lease.expires_at_ms()),
            allowance,
            metering,
            clock,
            cancel: cancel.child_token(),
            ledger: Mutex::new(Ledger::default()),
            calls: std::sync::OnceLock::new(),
        });
        live.push((envelope, Arc::downgrade(&shared)));
        Ok(RequestAccount { shared })
    }

    pub fn envelope(&self) -> Digest {
        self.shared.envelope
    }

    pub fn recording_calls(&self, calls: &crate::ledger::Calls) -> bool {
        self.shared.calls.set(calls.clone()).is_ok()
    }

    pub fn model<M>(&self, model: M) -> Accounted<M> {
        Accounted {
            model,
            account: self.clone(),
        }
    }

    pub fn cancel(&self) {
        self.shared.cancel.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.shared.cancel.is_cancelled()
    }

    pub fn statement(&self) -> Statement {
        let ledger = self.ledger();
        Statement {
            envelope: self.shared.envelope,
            allowance: self.shared.allowance,
            charged: ledger.charged,
            held: ledger.held,
            requests: ledger.requests.clone(),
        }
    }

    pub fn used(&self) -> EnvelopeUse {
        EnvelopeUse::Measured(self.statement().used())
    }

    pub fn close(&self) -> EnvelopeUse {
        self.ledger().closed = true;
        self.used()
    }

    pub fn now_ms(&self) -> u64 {
        self.shared.clock.now_ms()
    }

    pub fn renewed(&self, lease: &AdmissionLease) -> bool {
        let held = &self.shared.lease;
        let same = lease.generation() == held.generation()
            && lease.owner() == held.owner()
            && lease.epoch() == held.epoch();
        if same {
            self.shared
                .lease_expires_at_ms
                .fetch_max(lease.expires_at_ms(), Ordering::SeqCst);
        }
        same
    }

    pub fn lease_expires_at_ms(&self) -> u64 {
        self.shared.lease_expires_at_ms.load(Ordering::SeqCst)
    }

    pub fn exhausted(&self) -> Option<Refused> {
        self.ledger().exhausted.clone()
    }

    pub fn withhold(&self, wanted: Spent) -> Result<Withheld, Refused> {
        let envelope = self.shared.envelope;
        let now_ms = self.now_ms();
        let mut ledger = self.ledger();
        if ledger.closed {
            return Err(Refused::Closed { envelope });
        }
        let committed = saturating_add(&ledger.charged, &ledger.held);
        if let Err(refusal) = self.shared.limits.admit(&committed, &wanted, now_ms) {
            let refused = Refused::Bounded {
                envelope,
                refusal: refusal.into(),
            };
            ledger.exhausted = Some(refused.clone());
            return Err(refused);
        }
        ledger.held = saturating_add(&ledger.held, &wanted);
        Ok(Withheld {
            account: self.clone(),
            wanted,
        })
    }

    pub fn reserve_request(
        &self,
        estimated_input: u64,
        maximum_output: u64,
    ) -> Result<RequestAllowance, Refused> {
        let now_ms = self.now_ms();
        let envelope = self.shared.envelope;
        if self.shared.cancel.is_cancelled() {
            return Err(Refused::Cancelled { envelope });
        }
        let bounded = |refusal: AccountingError| Refused::Bounded { envelope, refusal };
        let reservation = budget::reserve(
            RequestBound {
                max_input_tokens: estimated_input,
                max_output_tokens: maximum_output,
            },
            self.shared.metering.pricing(),
        )
        .map_err(bounded)?;
        let wanted = reservation.spent();
        let lease_expires_at_ms = self.lease_expires_at_ms();
        if now_ms >= lease_expires_at_ms {
            return Err(Refused::LeaseLapsed {
                envelope,
                expires_at_ms: lease_expires_at_ms,
            });
        }
        let mut ledger = self.ledger();
        if ledger.closed {
            return Err(Refused::Closed { envelope });
        }
        let committed = saturating_add(&ledger.charged, &ledger.held);
        if let Err(refusal) = self.shared.limits.admit(&committed, &wanted, now_ms) {
            let refused = bounded(refusal.into());
            ledger.exhausted = Some(refused.clone());
            return Err(refused);
        }
        ledger.held = saturating_add(&ledger.held, &wanted);
        ledger.requests.push(RequestEntry {
            reserved: wanted,
            charged: Spent::default(),
            charge: Charge::Open,
        });
        Ok(RequestAllowance {
            account: self.clone(),
            index: ledger.requests.len() - 1,
            reservation,
            resolved: false,
        })
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.shared
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn deadline_ms(&self) -> u64 {
        self.shared
            .limits
            .expires_at_unix_ms
            .min(self.lease_expires_at_ms())
    }

    fn remaining(&self) -> Duration {
        Duration::from_millis(self.deadline_ms().saturating_sub(self.now_ms()))
    }

    async fn overdue(&self) {
        let mut deadline = self.deadline_ms();
        let mut wait = self.remaining();
        loop {
            tokio::time::sleep(wait).await;
            let extended = self.deadline_ms();
            if extended <= deadline {
                return;
            }
            wait = Duration::from_millis(extended - deadline);
            deadline = extended;
        }
    }
}

pub struct Withheld {
    account: RequestAccount,
    wanted: Spent,
}

impl Drop for Withheld {
    fn drop(&mut self) {
        let mut ledger = self.account.ledger();
        ledger.held = saturating_sub(&ledger.held, &self.wanted);
    }
}

pub struct RequestAllowance {
    account: RequestAccount,
    index: usize,
    reservation: Reservation,
    resolved: bool,
}

impl RequestAllowance {
    pub fn settle(mut self, usage: &Usage) -> Charge {
        let reported = budget::reported(self.account.shared.metering.contract(), usage);
        let (charge, charged) = match budget::settle(&self.reservation, reported, None) {
            Ok(debit) if debit.usage.is_some() => (Charge::Reported, debit.spent()),
            Ok(debit) => (Charge::Unreported, debit.spent()),
            Err(_) => (
                Charge::Unreported,
                Spent {
                    calls: self.reservation.calls,
                    processed_tokens: u64::MAX,
                    cost_micros: u64::MAX,
                },
            ),
        };
        self.resolve(charge, charged);
        charge
    }

    pub fn retain_unless_proven_not_sent(mut self, error: &CompletionError) -> Charge {
        match proven_not_sent(error) {
            true => self.resolve(Charge::Released, Spent::default()),
            false => {
                let reserved = self.reservation.spent();
                self.resolve(Charge::Retained, reserved)
            }
        }
    }

    fn resolve(&mut self, charge: Charge, charged: Spent) -> Charge {
        if self.resolved {
            return charge;
        }
        self.resolved = true;
        let reserved = self.reservation.spent();
        let mut ledger = self.account.ledger();
        ledger.held = saturating_sub(&ledger.held, &reserved);
        ledger.charged = saturating_add(&ledger.charged, &charged);
        if let Some(entry) = ledger.requests.get_mut(self.index) {
            entry.charged = charged;
            entry.charge = charge;
        }
        charge
    }
}

impl Drop for RequestAllowance {
    fn drop(&mut self) {
        let reserved = self.reservation.spent();
        self.resolve(Charge::Retained, reserved);
    }
}

#[derive(Clone)]
pub struct Accounted<M> {
    model: M,
    account: RequestAccount,
}

impl<M> Accounted<M> {
    pub fn account(&self) -> &RequestAccount {
        &self.account
    }

    pub fn model(&self) -> &M {
        &self.model
    }
}

impl<M: Transport> Transport for Accounted<M> {
    fn protocol(&self) -> Protocol {
        self.model.protocol()
    }
}

impl<M> CompletionModel for Accounted<M>
where
    M: CompletionModel,
{
    type Response = M::Response;
    type StreamingResponse = M::StreamingResponse;
    type Client = M::Client;

    fn make(_client: &Self::Client, _model: impl Into<String>) -> Self {
        unreachable!("an accounted model is built by `RequestAccount::model`, from an envelope")
    }

    async fn completion(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse<Self::Response>, CompletionError> {
        let account = &self.account;
        let envelope = account.envelope();
        let maximum_output = request
            .max_tokens
            .ok_or(Refused::NoOutputCeiling { envelope })
            .map_err(Refused::into_error)?;
        let estimated_input =
            serde_json::to_vec(&request).map_or(u64::MAX, |sent| sent.len() as u64);
        let allowance = account
            .reserve_request(estimated_input, maximum_output)
            .map_err(Refused::into_error)?;
        tokio::select! {
            biased;
            _ = account.shared.cancel.cancelled() => {
                drop(allowance);
                Err(Refused::CancelledInFlight { envelope }.into_error())
            }
            _ = account.overdue() => {
                drop(allowance);
                Err(Refused::Overdue {
                    envelope,
                    expires_at_unix_ms: account.deadline_ms(),
                }
                .into_error())
            }
            answered = self.model.completion(request) => {
                match &answered {
                    Ok(response) => {
                        if let Some(calls) = account.shared.calls.get() {
                            calls.record(&response.usage);
                        }
                        allowance.settle(&response.usage)
                    }
                    Err(error) => allowance.retain_unless_proven_not_sent(error),
                };
                answered
            }
        }
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse<Self::StreamingResponse>, CompletionError> {
        Err(CompletionError::ProviderError(
            STREAMING_UNACCOUNTED.to_string(),
        ))
    }

    fn composes_native_output_with_tools(&self) -> bool {
        self.model.composes_native_output_with_tools()
    }
}

pub fn proven_not_sent(error: &CompletionError) -> bool {
    let CompletionError::HttpError(rig_core::http_client::Error::Instance(inner)) = error else {
        return false;
    };
    inner
        .downcast_ref::<reqwest::Error>()
        .is_some_and(reqwest::Error::is_connect)
}

fn priced_alike(
    envelope: Digest,
    allowance: &Reservation,
    pricing: Option<&Pricing>,
) -> Result<(), AccountError> {
    match (&allowance.cost, pricing) {
        (None, _) => Ok(()),
        (Some(_), None) => Err(AccountingError::MoneyWithoutPrice.into()),
        (Some(cost), Some(pricing)) if cost.revision != *pricing.profile().revision() => {
            Err(AccountError::Revision {
                id: envelope,
                envelope: cost.revision.as_str().to_string(),
                selected: pricing.profile().revision().as_str().to_string(),
            })
        }
        (Some(_), Some(_)) => Ok(()),
    }
}

fn saturating_add(left: &Spent, right: &Spent) -> Spent {
    Spent {
        calls: left.calls.saturating_add(right.calls),
        processed_tokens: left.processed_tokens.saturating_add(right.processed_tokens),
        cost_micros: left.cost_micros.saturating_add(right.cost_micros),
    }
}

fn saturating_sub(left: &Spent, right: &Spent) -> Spent {
    Spent {
        calls: left.calls.saturating_sub(right.calls),
        processed_tokens: left.processed_tokens.saturating_sub(right.processed_tokens),
        cost_micros: left.cost_micros.saturating_sub(right.cost_micros),
    }
}
