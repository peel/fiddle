use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use fiddle_core::{CapabilityId, DeploymentRule, EffectName};
use tokio_util::sync::CancellationToken;

use super::git_record::StoreError;
use super::lease::{renew, AdmissionLease, Admitted, Clock, LeaseError};
use super::record::RecordHead;
use super::record_authority::{Proceeded, RecordAuthority, RecordScope, RECORD_UPDATED};
use crate::agent::account::RequestAccount;
use crate::effect::DeploymentPolicy;

const RENEWAL_FRACTION: u64 = 2;
const HEARTBEAT_FRACTION: u64 = 8;
const HEARTBEAT_CEILING_MS: u64 = 1_000;

pub(crate) fn due(lease: &AdmissionLease, clock: &dyn Clock, term_ms: u64) -> bool {
    lease.expires_at_ms().saturating_sub(clock.now_ms()) <= term_ms / RENEWAL_FRACTION
}

fn until_due(lease: &AdmissionLease, clock: &dyn Clock, term_ms: u64) -> Duration {
    let due_at_ms = lease
        .expires_at_ms()
        .saturating_sub(term_ms / RENEWAL_FRACTION);
    let until_due_ms = due_at_ms.saturating_sub(clock.now_ms());
    let poll_ms = (term_ms / HEARTBEAT_FRACTION).clamp(1, HEARTBEAT_CEILING_MS);
    Duration::from_millis(until_due_ms.min(poll_ms))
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
    account: Option<RequestAccount>,
}

impl Renewal {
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
                halted: None,
            }),
            wake: Condvar::new(),
            halted: tokio::sync::Notify::new(),
        });
        let renewing = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("fiddle-lease-renewal".to_string())
            .spawn(move || keep(&renewing, &renewal))
            .map_err(|error| Halt::Unstarted(error.to_string()))?;
        Ok(Keeper {
            shared,
            thread: Some(thread),
        })
    }

    pub(crate) async fn halted(&self) {
        self.shared.halted.notified().await;
    }

    pub(crate) fn stop(mut self) -> (Kept, Option<Halt>) {
        self.join();
        let mut state = self.shared.lock();
        let kept = Kept {
            head: state.kept.head.clone(),
            lease: state.kept.lease.clone(),
        };
        (kept, state.halted.take())
    }

    fn join(&mut self) {
        self.shared.lock().stopping = true;
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.join();
    }
}

fn keep(shared: &Shared, renewal: &Renewal) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            halt(
                shared,
                &mut shared.lock(),
                renewal,
                Halt::Unstarted(error.to_string()),
            );
            return;
        }
    };
    let clock = renewal.clock.as_ref();
    let scope = renewal.scope();
    let mut state = shared.lock();
    loop {
        if state.stopping {
            return;
        }
        let kept = &state.kept;
        if kept.lease.current(kept.head.record(), clock).is_err() {
            return;
        }
        if !due(&kept.lease, clock, renewal.term_ms) {
            let wait = until_due(&kept.lease, clock, renewal.term_ms);
            state = shared
                .wake
                .wait_timeout(state, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
            continue;
        }
        let renewed = runtime.block_on(renew(
            &renewal.authority,
            &scope,
            clock,
            &kept.head,
            &kept.lease,
            renewal.term_ms,
        ));
        let stopped = match renewed {
            Ok(Proceeded::Ran(Admitted { lease, head })) => {
                renewed_into(renewal.account.as_ref(), &lease);
                state.kept = Kept { head, lease };
                continue;
            }
            Ok(Proceeded::Conflict { current }) => {
                match runtime.block_on(renewal.authority.read(&renewal.cancel)) {
                    Ok(Some(fresh)) => {
                        let superseded = state.kept.lease.current(fresh.record(), clock);
                        state.kept.head = fresh;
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
        halt(shared, &mut state, renewal, stopped);
        return;
    }
}

fn halt(shared: &Shared, state: &mut State, renewal: &Renewal, stopped: Halt) {
    if let Some(account) = &renewal.account {
        account.cancel();
    }
    state.halted = Some(stopped);
    shared.halted.notify_one();
}
