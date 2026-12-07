use super::client::{FactoryIdentity, LedgerClient, LedgerClientError};
use super::project::{
    Activation, ActivationOutcome, Declaration, ExportDiagnostic, Projection, ProjectionError,
};
use super::record::{LedgerRecordError, Name, RecordId, Ref, Timestamp, Trigger, WriteBatch};
use super::spool::{Delivery, Flushed, Spool, SpoolError};
use super::usage::ModelCall;
use crate::effect::{
    AdapterError, AuthorizedEffect, DeploymentPolicy, DynEffect, Effect, EffectContext,
    EffectError, EffectOutcome, EffectPhase, EffectTrace, ErasedReceipt, ExecutionStep, Executor,
    FromStepParams, ObservedState, ReadRetry, StepParams,
};
use crate::evidence::EvidenceError;
use fiddle_core::{AttemptId, CapabilityId, DeploymentRule, EffectName, ReportBundle, RunOutcome};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

pub const RECORDS_APPENDED: &str = "ledger.records_appended";

pub fn activation_outcome(outcome: &RunOutcome) -> ActivationOutcome {
    match outcome {
        RunOutcome::Completed => ActivationOutcome::Finished,
        RunOutcome::Suspended { reason } => ActivationOutcome::Waiting {
            reason: reason.to_string(),
        },
        RunOutcome::Rejected { findings } => ActivationOutcome::HandedOff {
            reason: fiddle_core::joined(findings),
        },
        RunOutcome::Retryable { reason } => ActivationOutcome::Broken {
            error: reason.to_string(),
        },
        RunOutcome::Failed { error } => ActivationOutcome::Broken {
            error: error.to_string(),
        },
    }
}

pub fn timestamp(at: SystemTime) -> Timestamp {
    let millis = at
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis();
    let moment = time::OffsetDateTime::from_unix_timestamp_nanos(millis as i128 * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let written = moment
        .format(&time::format_description::well_known::Rfc3339)
        .expect("a UTC moment always formats as RFC 3339");
    Timestamp::parse(&written).expect("an RFC 3339 UTC moment is a ledger timestamp")
}

pub struct Activated<'a> {
    pub bundle: &'a ReportBundle,
    pub calls: &'a [ModelCall],
    pub trigger: Trigger,
    pub started: SystemTime,
    pub finished: SystemTime,
}

pub fn activation(activated: &Activated<'_>) -> Activation {
    Activation {
        attempt: activated.bundle.attempt_id.clone(),
        resumes: None,
        trigger: activated.trigger,
        started_at: timestamp(activated.started),
        finished_at: timestamp(activated.finished),
        requests: Ref::parse(&activated.bundle.invocation_ref)
            .ok()
            .into_iter()
            .collect(),
        outcome: activation_outcome(&activated.bundle.outcome),
        produced: Vec::new(),
        checks: Vec::new(),
        calls: activated.calls.to_vec(),
        estimate: None,
    }
}

pub struct ObservedRun<'a> {
    pub attempt: AttemptId,
    pub reference: &'a str,
    pub requests: Option<&'a [String]>,
    pub outcome: &'a RunOutcome,
    pub calls: &'a [ModelCall],
    pub trigger: Trigger,
    pub started: SystemTime,
    pub finished: SystemTime,
}

pub fn observed_activation(run: &ObservedRun<'_>) -> Result<Activation, ProjectionError> {
    let requests = match run.requests {
        None => Ref::parse(run.reference).ok().into_iter().collect(),
        Some(named) => named
            .iter()
            .map(|request| {
                Ref::parse(request).map_err(|error| ProjectionError::RequestUnnamed {
                    request: request.clone(),
                    reason: error.to_string(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
    };
    Ok(Activation {
        attempt: run.attempt.clone(),
        resumes: None,
        trigger: run.trigger,
        started_at: timestamp(run.started),
        finished_at: timestamp(run.finished),
        requests,
        outcome: activation_outcome(run.outcome),
        produced: Vec::new(),
        checks: Vec::new(),
        calls: run.calls.to_vec(),
        estimate: None,
    })
}

pub fn usage_gap(
    run_id: &RecordId,
    read: &Result<Vec<ModelCall>, EvidenceError>,
    observed: u64,
    unrecorded: &[String],
) -> Option<ExportDiagnostic> {
    let calls = match read {
        Ok(calls) => calls,
        Err(error) => {
            return Some(ExportDiagnostic::UsageUnread {
                run_id: run_id.as_str().to_string(),
                reason: error.to_string(),
            })
        }
    };
    let recorded = calls.len() as u64;
    match (recorded == observed, unrecorded.first()) {
        (true, None) => None,
        (_, Some(reason)) => Some(ExportDiagnostic::UsageUnread {
            run_id: run_id.as_str().to_string(),
            reason: reason.clone(),
        }),
        (false, None) => Some(ExportDiagnostic::UsageUnrecorded {
            run_id: run_id.as_str().to_string(),
            observed,
            recorded,
        }),
    }
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct FlushReport {
    pub batches: usize,
    pub accepted: u64,
    pub duplicates: u64,
    pub remaining: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
}

impl FlushReport {
    fn of(flushed: &Flushed, refused: Vec<String>) -> Self {
        FlushReport {
            batches: flushed.batches,
            accepted: flushed.accepted,
            duplicates: flushed.duplicates,
            remaining: flushed.remaining,
            stopped: flushed.stopped.as_ref().map(ToString::to_string),
            refused,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Landed {
    Delivered { accepted: u64, duplicates: u64 },
    Spooled { path: PathBuf, cause: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub landed: Landed,
    pub flushed: FlushReport,
}

impl ObservedState for Kept {
    type Value = Kept;

    fn describe(&self) -> String {
        match &self.landed {
            Landed::Delivered {
                accepted,
                duplicates,
            } => {
                format!("the ledger holds the batch: {accepted} accepted, {duplicates} duplicates")
            }
            Landed::Spooled { path, cause } => format!(
                "the ledger could not take the batch ({cause}), and the spool {} keeps it",
                path.display()
            ),
        }
    }

    fn reference(&self) -> Option<String> {
        None
    }

    fn into_value(self) -> Kept {
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExportFailure {
    #[error(transparent)]
    Ledger(LedgerClientError),
    #[error(transparent)]
    Spool(SpoolError),
}

impl AdapterError for ExportFailure {
    fn outcome(&self, _phase: EffectPhase) -> EffectOutcome {
        EffectOutcome::NotCommitted
    }
}

#[derive(Effect)]
#[effect(
    name = RECORDS_APPENDED,
    minimum = "automatic",
    target = "{endpoint}",
    state = Kept,
    error = ExportFailure
)]
pub struct AppendRecords {
    endpoint: String,
    #[payload]
    records: Vec<String>,
    #[payload]
    digest: String,
    batch: WriteBatch,
    client: Arc<LedgerClient>,
    spool: Option<PathBuf>,
    kept: Arc<Mutex<Option<Kept>>>,
}

impl FromStepParams for AppendRecords {
    fn from_params(_executor: &Executor<'_>, _params: &StepParams) -> Result<Self, EffectError> {
        Err(EffectError::Unbuildable {
            kind: EffectName::shipped(RECORDS_APPENDED),
            reason: "the ledger export is built from a run's projection at the activation \
                     boundary and never from a workflow step"
                .to_string(),
        })
    }
}

impl AppendRecords {
    pub fn new(
        endpoint: &str,
        batch: WriteBatch,
        client: Arc<LedgerClient>,
        spool: Option<PathBuf>,
    ) -> Result<Self, LedgerRecordError> {
        let digest = blake3::hash(&batch.encode()?).to_hex().to_string();
        Ok(AppendRecords {
            endpoint: endpoint.to_string(),
            records: batch
                .records()
                .iter()
                .map(|record| record.id().as_str().to_string())
                .collect(),
            digest,
            batch,
            client,
            spool,
            kept: Arc::new(Mutex::new(None)),
        })
    }

    fn held(&self) -> Option<Kept> {
        self.kept
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    async fn inspect(&self, _ctx: &EffectContext) -> Result<Option<Kept>, ExportFailure> {
        Ok(self.held())
    }

    async fn apply(
        &self,
        _ctx: &EffectContext,
        _authorized: &AuthorizedEffect<Self>,
    ) -> Result<(), ExportFailure> {
        let spool = located(self.spool.as_deref()).map_err(ExportFailure::Spool)?;
        if let Err(error) = self.client.whoami().await {
            if !error.retryable() {
                return Err(ExportFailure::Ledger(error));
            }
            let cause = format!(
                "the identity check GET /v1/whoami was not answered, so no batch was posted: \
                 {error}"
            );
            spool
                .hold(&self.batch, error)
                .await
                .map_err(ExportFailure::Spool)?;
            self.keep(Kept {
                landed: Landed::Spooled {
                    path: spool.path().to_path_buf(),
                    cause,
                },
                flushed: FlushReport {
                    stopped: Some(
                        "the spool was not flushed: the identity check was not answered"
                            .to_string(),
                    ),
                    ..FlushReport::default()
                },
            });
            return Ok(());
        }
        let flushed = match spool.flush(&self.client).await {
            Ok(flushed) => FlushReport::of(&flushed, Vec::new()),
            Err(SpoolError::Refused {
                path,
                flushed,
                refusals,
            }) => {
                if refusals.iter().any(|refusal| credential(&refusal.error)) {
                    return Err(ExportFailure::Spool(SpoolError::Refused {
                        path,
                        flushed,
                        refusals,
                    }));
                }
                let refused = refusals
                    .iter()
                    .map(|refusal| {
                        format!(
                            "line {} ({} records): {}",
                            refusal.line, refusal.records, refusal.error
                        )
                    })
                    .collect();
                FlushReport::of(&flushed, refused)
            }
            Err(other) => return Err(ExportFailure::Spool(other)),
        };
        let landed = match spool
            .write(&self.client, &self.batch)
            .await
            .map_err(ExportFailure::Spool)?
        {
            Delivery::Delivered(appended) => Landed::Delivered {
                accepted: appended.accepted,
                duplicates: appended.duplicates,
            },
            Delivery::Spooled { cause } => Landed::Spooled {
                path: spool.path().to_path_buf(),
                cause: cause.to_string(),
            },
        };
        self.keep(Kept { landed, flushed });
        Ok(())
    }

    fn keep(&self, kept: Kept) {
        *self
            .kept
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(kept);
    }
}

fn located(configured: Option<&Path>) -> Result<Spool, SpoolError> {
    configured.map(Spool::new).ok_or(SpoolError::NoLocation)
}

fn credential(error: &LedgerClientError) -> bool {
    matches!(
        error,
        LedgerClientError::Unauthorized(_)
            | LedgerClientError::Forbidden(_)
            | LedgerClientError::PersonToken { .. }
            | LedgerClientError::UnknownTokenKind { .. }
            | LedgerClientError::FactorySubject(_)
    )
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExportStatus {
    Unconfigured,
    Unexported,
    Denied,
    AwaitingDecision,
    Delivered,
    Spooled,
    Refused,
    Unkept,
    Unresolved,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExportReport {
    pub status: ExportStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger_outcome: Option<Name>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<RecordId>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<ExportDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landed: Option<Landed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flushed: Option<FlushReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ErasedReceipt>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<&'static str>,
}

impl ExportReport {
    fn with(status: ExportStatus) -> Self {
        ExportReport {
            status,
            ledger_outcome: None,
            records: Vec::new(),
            diagnostics: Vec::new(),
            refusal: None,
            http_status: None,
            reason: None,
            landed: None,
            flushed: None,
            receipt: None,
            steps: Vec::new(),
        }
    }

    pub fn unconfigured() -> Self {
        ExportReport::with(ExportStatus::Unconfigured)
    }

    pub fn unprojected(error: &ProjectionError) -> Self {
        ExportReport {
            reason: Some(error.to_string()),
            ..ExportReport::with(ExportStatus::Unexported)
        }
    }
}

struct Rule(DeploymentRule);

impl DeploymentPolicy for Rule {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        self.0
    }
}

#[derive(Default)]
struct Steps(Mutex<Vec<&'static str>>);

impl EffectTrace for Steps {
    fn step(&self, _kind: &EffectName, step: ExecutionStep) {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(step.as_str());
    }
}

pub struct ExportContext<'a> {
    pub capability: CapabilityId,
    pub project: &'a str,
    pub invocation_ref: &'a str,
    pub work: PathBuf,
    pub cancel: &'a CancellationToken,
}

pub struct Exporter {
    endpoint: Result<String, String>,
    client: Result<Arc<LedgerClient>, String>,
    spool: Option<PathBuf>,
    rule: DeploymentRule,
}

impl std::fmt::Debug for Exporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Exporter")
            .field("endpoint", &self.endpoint)
            .field(
                "client",
                &self.client.as_ref().map(|client| format!("{client:?}")),
            )
            .field("spool", &self.spool)
            .field("rule", &self.rule)
            .finish()
    }
}

impl Exporter {
    pub fn new(
        endpoint: Result<String, String>,
        token: Result<String, String>,
        timeout: Duration,
        spool: Option<PathBuf>,
        rule: DeploymentRule,
    ) -> Self {
        let client = match (&endpoint, &token) {
            (Err(absent), _) | (Ok(_), Err(absent)) => Err(absent.clone()),
            (Ok(url), Ok(token)) => LedgerClient::new(url, token, timeout)
                .map(Arc::new)
                .map_err(|error| error.to_string()),
        };
        Exporter {
            endpoint,
            client,
            spool,
            rule,
        }
    }

    pub async fn identity(&self) -> Result<FactoryIdentity, IdentityRefused> {
        let client = self.client.as_ref().map_err(|reason| IdentityRefused {
            reason: reason.clone(),
            retryable: false,
        })?;
        client.whoami().await.map_err(|error| IdentityRefused {
            retryable: error.retryable(),
            reason: error.to_string(),
        })
    }

    pub async fn export(
        &self,
        projection: &Projection,
        gap: Option<ExportDiagnostic>,
        ctx: &ExportContext<'_>,
    ) -> ExportReport {
        let ledger_outcome = projection.outcome().ledger_outcome.clone();
        let unexported = |diagnostics: Vec<ExportDiagnostic>| ExportReport {
            ledger_outcome: ledger_outcome.clone(),
            diagnostics,
            ..ExportReport::with(ExportStatus::Unexported)
        };
        let batch = match (projection.batch(), gap) {
            (Ok(_), Some(gap)) => return unexported(vec![gap]),
            (Err(diagnostics), gap) => {
                return unexported(diagnostics.iter().cloned().chain(gap).collect())
            }
            (Ok(batch), None) => batch.clone(),
        };
        let records: Vec<RecordId> = batch.records().iter().map(|r| r.id().clone()).collect();
        let base = ExportReport {
            ledger_outcome: ledger_outcome.clone(),
            records: records.clone(),
            ..ExportReport::with(ExportStatus::Unresolved)
        };
        let (client, endpoint) = match (&self.client, &self.endpoint) {
            (Ok(client), Ok(endpoint)) => (client, endpoint),
            (Err(reason), _) | (_, Err(reason)) => {
                return ExportReport {
                    status: ExportStatus::Refused,
                    refusal: Some("unusable"),
                    reason: Some(reason.clone()),
                    ..base
                }
            }
        };
        let operation =
            match AppendRecords::new(endpoint, batch, Arc::clone(client), self.spool.clone()) {
                Ok(operation) => operation,
                Err(error) => {
                    return ExportReport {
                        status: ExportStatus::Unexported,
                        reason: Some(error.to_string()),
                        ..base
                    }
                }
            };
        let kept = Arc::clone(&operation.kept);
        let effects = EffectContext {
            gh: None,
            git: None,
            jira: None,
            work: ctx.work.clone(),
            cancel: ctx.cancel.clone(),
        };
        let rule = Rule(self.rule);
        let steps = Steps::default();
        let executor = Executor::new(
            ctx.capability,
            ctx.project.to_string(),
            ctx.invocation_ref.to_string(),
            &rule,
            &effects,
            &steps,
            ReadRetry::none(),
        );
        let ran = Box::new(operation)
            .run(&executor, &StepParams::for_capability(ctx.capability))
            .await;
        let taken = steps
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let base = ExportReport {
            steps: taken,
            ..base
        };
        match ran {
            Ok(receipt) => {
                let held = kept
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                match held {
                    Some(held) => ExportReport {
                        status: match held.landed {
                            Landed::Delivered { .. } => ExportStatus::Delivered,
                            Landed::Spooled { .. } => ExportStatus::Spooled,
                        },
                        landed: Some(held.landed),
                        flushed: Some(held.flushed),
                        receipt: Some(receipt),
                        ..base
                    },
                    None => ExportReport {
                        reason: Some(receipt.postcondition.clone()),
                        receipt: Some(receipt),
                        ..base
                    },
                }
            }
            Err(EffectError::PolicyDenied { reason, .. }) => ExportReport {
                status: ExportStatus::Denied,
                reason: Some(reason),
                ..base
            },
            Err(EffectError::HumanDecisionRequired { reason, .. }) => ExportReport {
                status: ExportStatus::AwaitingDecision,
                reason: Some(reason),
                ..base
            },
            Err(error) => match error.adapter_source::<ExportFailure>() {
                Some(failure) => refused(failure, base),
                None => ExportReport {
                    reason: Some(error.to_string()),
                    ..base
                },
            },
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{reason}")]
pub struct IdentityRefused {
    pub reason: String,
    pub retryable: bool,
}

fn refused(failure: &ExportFailure, base: ExportReport) -> ExportReport {
    let reason = Some(failure.to_string());
    let ledger = |error: &LedgerClientError, base: ExportReport| ExportReport {
        status: ExportStatus::Refused,
        refusal: Some(refusal_of(error)),
        http_status: error.status(),
        reason: Some(error.to_string()),
        ..base
    };
    match failure {
        ExportFailure::Ledger(error) | ExportFailure::Spool(SpoolError::Ledger(error)) => {
            ledger(error, base)
        }
        ExportFailure::Spool(SpoolError::Refused { refusals, .. }) => {
            match refusals.iter().find(|refusal| credential(&refusal.error)) {
                Some(refusal) => ExportReport {
                    reason,
                    ..ledger(&refusal.error, base)
                },
                None => ExportReport {
                    status: ExportStatus::Refused,
                    refusal: Some("spooled_batch"),
                    reason,
                    ..base
                },
            }
        }
        ExportFailure::Spool(SpoolError::Record(_)) => ExportReport {
            status: ExportStatus::Refused,
            refusal: Some("record"),
            reason,
            ..base
        },
        ExportFailure::Spool(
            SpoolError::NoLocation
            | SpoolError::Io { .. }
            | SpoolError::Busy { .. }
            | SpoolError::Exhausted { .. }
            | SpoolError::NotKept { .. }
            | SpoolError::Corrupt { .. },
        ) => ExportReport {
            status: ExportStatus::Unkept,
            reason,
            ..base
        },
    }
}

fn refusal_of(error: &LedgerClientError) -> &'static str {
    match error {
        LedgerClientError::Invalid(_) => "invalid",
        LedgerClientError::Unauthorized(_) => "unauthorized",
        LedgerClientError::Forbidden(_) => "forbidden",
        LedgerClientError::Conflict(_) => "conflict",
        LedgerClientError::PersonToken { .. } => "person_token",
        LedgerClientError::UnknownTokenKind { .. } | LedgerClientError::FactorySubject(_) => {
            "identity"
        }
        LedgerClientError::Refused { .. } => "refused",
        LedgerClientError::Record(_) => "record",
        LedgerClientError::Malformed { .. } => "malformed",
        LedgerClientError::Unavailable { .. } | LedgerClientError::Unreachable(_) => "unreachable",
        LedgerClientError::InvalidUrl(_)
        | LedgerClientError::UrlCredentials
        | LedgerClientError::InsecureUrl(_)
        | LedgerClientError::InvalidToken
        | LedgerClientError::Client(_) => "unusable",
    }
}

pub fn declared(
    declaration: Option<&Declaration>,
    activation: &Activation,
) -> Result<Projection, ProjectionError> {
    match declaration {
        Some(declaration) => super::project::project(declaration, activation),
        None => super::project::project_unexported(activation),
    }
}
