use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use fiddle_core::{CapabilityId, DeploymentRule, EffectName};
use tokio_util::sync::CancellationToken;

use super::claim::{ClaimError, Renewer};
use super::git_record::StoreError;
use super::lease::{renew, AdmissionLease, Admitted, Clock, LeaseError};
use super::record::RecordHead;
use super::record_authority::{Proceeded, RecordAuthority, RecordScope, RECORD_UPDATED};
use crate::agent::account::RequestAccount;
use crate::effect::DeploymentPolicy;

const RENEWAL_FRACTION: u64 = 2;
const HEARTBEAT_FRACTION: u64 = 8;
const HEARTBEAT_CEILING_MS: u64 = 1_000;
const DROP_PATIENCE: Duration = Duration::from_secs(10);

pub(crate) fn due(lease: &AdmissionLease, clock: &dyn Clock, term_ms: u64) -> bool {
    lease.expires_at_ms().saturating_sub(clock.now_ms()) <= term_ms / RENEWAL_FRACTION
}

pub(crate) fn heartbeat(term_ms: u64) -> u64 {
    (term_ms / HEARTBEAT_FRACTION).clamp(1, HEARTBEAT_CEILING_MS)
}

fn until_due(lease: &AdmissionLease, clock: &dyn Clock, term_ms: u64) -> Duration {
    let due_at_ms = lease
        .expires_at_ms()
        .saturating_sub(term_ms / RENEWAL_FRACTION);
    let until_due_ms = due_at_ms.saturating_sub(clock.now_ms());
    let poll_ms = heartbeat(term_ms);
    Duration::from_millis(until_due_ms.min(poll_ms))
}

fn until_lapse(lease: &AdmissionLease, clock: &dyn Clock, term_ms: u64) -> Duration {
    let until_lapse_ms = lease.expires_at_ms().saturating_sub(clock.now_ms());
    let poll_ms = heartbeat(term_ms);
    Duration::from_millis(until_lapse_ms.clamp(1, poll_ms))
}

pub(crate) fn renewed_into(account: Option<&RequestAccount>, lease: &AdmissionLease) {
    if let Some(account) = account {
        if !account.renewed(lease) {
            account.cancel();
        }
    }
}

#[derive(Debug)]
pub(crate) enum Halt {
    Lease(LeaseError),
    Store(StoreError),
    Moved { current: Option<String> },
    Lapsed(Lapse),
    Unstarted(String),
}

struct Snapshot(DeploymentRule);

impl DeploymentPolicy for Snapshot {
    fn rule_for(&self, kind: &EffectName) -> DeploymentRule {
        match *kind == EffectName::shipped(RECORD_UPDATED) {
            true => self.0,
            false => DeploymentRule::Deny,
        }
    }
}

pub(crate) struct Renewal {
    authority: RecordAuthority,
    capability: CapabilityId,
    project: String,
    invocation_ref: String,
    policy: Snapshot,
    cancel: CancellationToken,
    clock: Arc<dyn Clock + Send + Sync>,
    term_ms: u64,
    until_ms: Option<u64>,
    account: Option<RequestAccount>,
}

impl Renewal {
    pub(crate) fn until(self, until_ms: u64) -> Renewal {
        Renewal {
            until_ms: Some(until_ms),
            ..self
        }
    }

    fn renewable(&self, clock: &dyn Clock) -> bool {
        self.until_ms
            .is_none_or(|until_ms| clock.now_ms() < until_ms)
    }

    pub(crate) fn of(
        authority: &RecordAuthority,
        scope: &RecordScope<'_>,
        clock: Arc<dyn Clock + Send + Sync>,
        term_ms: u64,
        account: Option<RequestAccount>,
    ) -> Renewal {
        Renewal {
            authority: authority.clone(),
            capability: scope.capability,
            project: scope.project.to_string(),
            invocation_ref: scope.invocation_ref.to_string(),
            policy: Snapshot(
                scope
                    .deployment
                    .rule_for(&EffectName::shipped(RECORD_UPDATED)),
            ),
            cancel: scope.cancel.clone(),
            clock,
            term_ms,
            until_ms: None,
            account,
        }
    }

    fn scope(&self) -> RecordScope<'_> {
        RecordScope {
            capability: self.capability,
            project: &self.project,
            invocation_ref: &self.invocation_ref,
            deployment: &self.policy,
            cancel: &self.cancel,
        }
    }
}

pub(crate) struct Kept {
    pub(crate) head: RecordHead,
    pub(crate) lease: AdmissionLease,
}

struct State {
    kept: Kept,
    stopping: bool,
    finished: bool,
    halted: Option<Halt>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    halted: tokio::sync::Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub(crate) struct Keeper {
    shared: Arc<Shared>,
    clock: Arc<dyn Clock + Send + Sync>,
    finished: Option<tokio::sync::oneshot::Receiver<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Keeper {
    pub(crate) fn start(
        renewal: Renewal,
        head: RecordHead,
        lease: AdmissionLease,
    ) -> Result<Keeper, Halt> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                kept: Kept { head, lease },
                stopping: false,
                finished: false,
                halted: None,
            }),
            wake: Condvar::new(),
            halted: tokio::sync::Notify::new(),
        });
        let clock = renewal.clock.clone();
        let renewing = Arc::clone(&shared);
        let (done, finished) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("fiddle-lease-renewal".to_string())
            .spawn(move || {
                keep(&renewing, &renewal);
                renewing.lock().finished = true;
                renewing.wake.notify_all();
                let _ = done.send(());
            })
            .map_err(|error| Halt::Unstarted(error.to_string()))?;
        Ok(Keeper {
            shared,
            clock,
            finished: Some(finished),
            thread: Some(thread),
        })
    }

    pub(crate) async fn halted(&self) {
        self.shared.halted.notified().await;
    }

    pub(crate) async fn stop(mut self) -> (Kept, Option<Halt>) {
        self.signal();
        if let Some(finished) = self.finished.take() {
            let _ = finished.await;
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let mut state = self.shared.lock();
        let kept = Kept {
            head: state.kept.head.clone(),
            lease: state.kept.lease.clone(),
        };
        let halted = state
            .halted
            .take()
            .or_else(|| lapsed(&kept, self.clock.as_ref()));
        (kept, halted)
    }

    fn signal(&self) {
        self.shared.lock().stopping = true;
        self.shared.wake.notify_all();
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.signal();
        let deadline = std::time::Instant::now() + DROP_PATIENCE;
        let mut state = self.shared.lock();
        while !state.finished {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            state = self
                .shared
                .wake
                .wait_timeout(state, left)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Lapse {
    pub epoch: u64,
    pub expires_at_ms: u64,
    pub observed_at_ms: u64,
}

impl Lapse {
    pub(crate) fn of(error: &LeaseError) -> Option<Lapse> {
        match error {
            LeaseError::Expired {
                epoch,
                expires_at_ms,
                now_ms,
                ..
            } => Some(Lapse {
                epoch: *epoch,
                expires_at_ms: *expires_at_ms,
                observed_at_ms: *now_ms,
            }),
            _ => None,
        }
    }

    pub(crate) fn in_record(
        lease: &AdmissionLease,
        head: &RecordHead,
        clock: &dyn Clock,
    ) -> Option<Lapse> {
        lease
            .current(head.record(), clock)
            .err()
            .as_ref()
            .and_then(Lapse::of)
    }
}

pub(crate) fn lapse_of(halt: &Halt) -> Option<Lapse> {
    match halt {
        Halt::Lapsed(lapse) => Some(lapse.clone()),
        _ => None,
    }
}

fn lapsed(kept: &Kept, clock: &dyn Clock) -> Option<Halt> {
    Lapse::in_record(&kept.lease, &kept.head, clock).map(Halt::Lapsed)
}

fn keep(shared: &Shared, renewal: &Renewal) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            halt(shared, renewal, Halt::Unstarted(error.to_string()));
            return;
        }
    };
    let clock = renewal.clock.as_ref();
    let scope = renewal.scope();
    loop {
        let (head, lease) = {
            let mut state = shared.lock();
            loop {
                if state.stopping {
                    return;
                }
                if let Some(lapse) = lapsed(&state.kept, clock) {
                    drop(state);
                    halt(shared, renewal, lapse);
                    return;
                }
                let renewable = renewal.renewable(clock);
                if renewable && due(&state.kept.lease, clock, renewal.term_ms) {
                    break;
                }
                let wait = match renewable {
                    true => until_due(&state.kept.lease, clock, renewal.term_ms),
                    false => until_lapse(&state.kept.lease, clock, renewal.term_ms),
                };
                state = shared
                    .wake
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
            (state.kept.head.clone(), state.kept.lease.clone())
        };
        let renewed = runtime.block_on(renew(
            &renewal.authority,
            &scope,
            clock,
            &head,
            &lease,
            renewal.term_ms,
        ));
        let stopped = match renewed {
            Ok(Proceeded::Ran(Admitted { lease, head })) => {
                renewed_into(renewal.account.as_ref(), &lease);
                shared.lock().kept = Kept { head, lease };
                continue;
            }
            Ok(Proceeded::Conflict { current }) => {
                match runtime.block_on(renewal.authority.read(&renewal.cancel)) {
                    Ok(Some(fresh)) => {
                        let superseded = lease.current(fresh.record(), clock);
                        shared.lock().kept.head = fresh;
                        match superseded {
                            Err(lease @ LeaseError::Superseded { .. }) => Halt::Lease(lease),
                            _ => Halt::Moved { current },
                        }
                    }
                    Ok(None) => Halt::Moved { current },
                    Err(store) => Halt::Store(store),
                }
            }
            Err(lease) => Halt::Lease(lease),
        };
        halt(shared, renewal, stopped);
        return;
    }
}

fn halt(shared: &Shared, renewal: &Renewal, stopped: Halt) {
    let lapse = matches!(stopped, Halt::Lapsed(_));
    if let Some(account) = renewal.account.as_ref().filter(|_| !lapse) {
        account.cancel();
    }
    shared.lock().halted = Some(stopped);
    shared.halted.notify_one();
}

pub(crate) struct Claiming<'a, 'b> {
    authority: &'a RecordAuthority,
    scope: &'a RecordScope<'b>,
    clock: Arc<dyn Clock + Send + Sync>,
    term_ms: u64,
    account: Option<RequestAccount>,
    pub(crate) lease: AdmissionLease,
    pub(crate) lapses: Vec<Lapse>,
}

impl<'a, 'b> Claiming<'a, 'b> {
    pub(crate) fn new(
        authority: &'a RecordAuthority,
        scope: &'a RecordScope<'b>,
        clock: Arc<dyn Clock + Send + Sync>,
        term_ms: u64,
        account: Option<RequestAccount>,
        lease: AdmissionLease,
    ) -> Claiming<'a, 'b> {
        Claiming {
            authority,
            scope,
            clock,
            term_ms,
            account,
            lease,
            lapses: Vec::new(),
        }
    }
}

impl Renewer for Claiming<'_, '_> {
    async fn refresh(&mut self, head: RecordHead) -> Result<Proceeded<RecordHead>, ClaimError> {
        let clock = self.clock.as_ref();
        if self.lease.current(head.record(), clock).is_err()
            || !due(&self.lease, clock, self.term_ms)
        {
            return Ok(Proceeded::Ran(head));
        }
        match renew(
            self.authority,
            self.scope,
            clock,
            &head,
            &self.lease,
            self.term_ms,
        )
        .await?
        {
            Proceeded::Ran(Admitted { lease, head }) => {
                renewed_into(self.account.as_ref(), &lease);
                self.lease = lease;
                Ok(Proceeded::Ran(head))
            }
            Proceeded::Conflict { current } => Ok(Proceeded::Conflict { current }),
        }
    }

    async fn kept<F: std::future::Future>(
        &mut self,
        head: RecordHead,
        deadline_ms: Option<u64>,
        work: F,
    ) -> Result<Proceeded<(F::Output, RecordHead)>, ClaimError> {
        if self
            .lease
            .current(head.record(), self.clock.as_ref())
            .is_err()
        {
            return Ok(Proceeded::Ran((work.await, head)));
        }
        let until_ms =
            deadline_ms.unwrap_or_else(|| self.clock.now_ms().saturating_add(self.term_ms));
        let renewal = Renewal::of(
            self.authority,
            self.scope,
            self.clock.clone(),
            self.term_ms,
            self.account.clone(),
        )
        .until(until_ms);
        let keeper = Keeper::start(renewal, head, self.lease.clone()).map_err(claim_error)?;
        let mut work = std::pin::pin!(work);
        let (done, keeper) = tokio::select! {
            done = &mut work => (Some(done), keeper),
            _ = keeper.halted() => (None, keeper),
        };
        let (Kept { head, lease }, halted) = keeper.stop().await;
        self.lease = lease;
        match halted {
            None => {}
            Some(Halt::Lapsed(lapse)) => self.lapses.push(lapse),
            Some(Halt::Moved { current }) => return Ok(Proceeded::Conflict { current }),
            Some(other) => return Err(claim_error(other)),
        }
        let done = match done {
            Some(done) => done,
            None => work.await,
        };
        Ok(Proceeded::Ran((done, head)))
    }
}

fn claim_error(halt: Halt) -> ClaimError {
    match halt {
        Halt::Lease(lease) => ClaimError::Lease(lease),
        Halt::Store(store) => ClaimError::Update(store.into()),
        Halt::Moved { current } => ClaimError::Renewal(format!(
            "the record moved to {}",
            current.as_deref().unwrap_or("(absent)")
        )),
        Halt::Lapsed(lapse) => {
            ClaimError::Renewal(format!("the lease at epoch {} lapsed", lapse.epoch))
        }
        Halt::Unstarted(reason) => ClaimError::Renewal(reason),
    }
}
