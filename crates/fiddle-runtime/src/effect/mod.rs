pub mod receipt;
pub mod registry;

pub use fiddle_macros::{Effect, VariantCount};
pub use receipt::{EffectError, EffectReceipt, ObservedState, Recurrence};
pub use registry::{
    describe, install, registered, resolve, Construct, EffectDescriptor, RegistryError, BUILT_IN,
};

use crate::agent::Verdict;
use crate::git::{GitCli, GitError};
use crate::github::{GhCli, GhError};
use crate::jira::{JiraError, JiraHttp};
use fiddle_core::{
    combine, effect_id, payload_hash, CapabilityId, DecisionBinding, DeploymentRule, EffectId,
    EffectName, HumanDecisionRequest, HumanDecisionRequirement, InterpretedHumanDecision,
    Observation, PayloadHash, PolicyDecision, ProposedEffect, VerificationState, WorkItemState,
    ENSURE_PULL_REQUEST,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectOutcome {
    Committed,
    NotCommitted,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EffectPhase {
    Inspect,
    Apply,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RetryAdvice {
    pub retry_after: Option<Duration>,
    pub rate_limit_remaining: Option<u64>,
}

impl RetryAdvice {
    pub fn wants_a_wait(&self) -> bool {
        self.retry_after.is_some() || self.rate_limit_remaining == Some(0)
    }
}

pub trait AdapterError: std::error::Error + std::any::Any + Send + Sync + 'static {
    fn outcome(&self, phase: EffectPhase) -> EffectOutcome;

    fn advice(&self) -> RetryAdvice {
        RetryAdvice::default()
    }

    fn is_worth_reading_again(&self) -> bool {
        false
    }

    fn duplicates(&self) -> Option<usize> {
        None
    }
}

impl std::error::Error for Box<dyn AdapterError> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        (**self).source()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionStep {
    ValidateCapability,
    DeriveIdentity,
    InspectPostcondition,
    CombinePolicy,
    ResolveDecision,
    Authorize,
    Apply,
    ObservePostcondition,
}

impl ExecutionStep {
    pub fn as_str(&self) -> &'static str {
        match self {
            ExecutionStep::ValidateCapability => "validate_capability",
            ExecutionStep::DeriveIdentity => "derive_identity",
            ExecutionStep::InspectPostcondition => "inspect_postcondition",
            ExecutionStep::CombinePolicy => "combine_policy",
            ExecutionStep::ResolveDecision => "resolve_decision",
            ExecutionStep::Authorize => "authorize",
            ExecutionStep::Apply => "apply",
            ExecutionStep::ObservePostcondition => "observe_postcondition",
        }
    }
}

pub trait EffectTrace: Send + Sync {
    fn step(&self, kind: &EffectName, step: ExecutionStep);
}

pub trait DeploymentPolicy: Send + Sync {
    fn rule_for(&self, kind: &EffectName) -> DeploymentRule;
}

#[derive(Clone)]
pub struct EffectContext {
    pub gh: Option<GhCli>,
    pub git: Option<GitCli>,
    pub jira: Option<JiraHttp>,
    pub work: PathBuf,
    pub cancel: CancellationToken,
}

impl EffectContext {
    pub fn new(gh: GhCli, git: GitCli, work: PathBuf, cancel: CancellationToken) -> Self {
        Self {
            gh: Some(gh),
            git: Some(git),
            jira: None,
            work,
            cancel,
        }
    }

    pub fn tracking(jira: JiraHttp, work: PathBuf, cancel: CancellationToken) -> Self {
        Self {
            gh: None,
            git: None,
            jira: Some(jira),
            work,
            cancel,
        }
    }

    pub fn with_jira(mut self, jira: JiraHttp) -> Self {
        self.jira = Some(jira);
        self
    }

    pub fn jira_client(&self) -> Result<&JiraHttp, JiraError> {
        self.jira.as_ref().ok_or(JiraError::Unconfigured)
    }

    pub fn gh_client(&self) -> Result<&GhCli, GhError> {
        self.gh.as_ref().ok_or(GhError::Unconfigured)
    }

    pub fn git_client(&self) -> Result<&GitCli, GitError> {
        self.git.as_ref().ok_or(GitError::Unconfigured)
    }
}

#[async_trait::async_trait]
pub trait ReadClock: Send + Sync + std::fmt::Debug {
    async fn wait(&self, delay: Duration);
}

#[derive(Debug)]
pub struct SleepingClock;

#[async_trait::async_trait]
impl ReadClock for SleepingClock {
    async fn wait(&self, delay: Duration) {
        tokio::time::sleep(delay).await;
    }
}

#[derive(Clone, Debug)]
pub struct ReadRetry {
    attempts: u32,
    initial: Duration,
    max: Duration,
    clock: Arc<dyn ReadClock>,
}

impl ReadRetry {
    pub fn bounded(attempts: u32, initial: Duration, max: Duration) -> Self {
        Self::served_by(attempts, initial, max, Arc::new(SleepingClock))
    }

    pub fn none() -> Self {
        Self::bounded(1, Duration::ZERO, Duration::ZERO)
    }

    pub fn served_by(
        attempts: u32,
        initial: Duration,
        max: Duration,
        clock: Arc<dyn ReadClock>,
    ) -> Self {
        Self {
            attempts: attempts.max(1),
            initial,
            max,
            clock,
        }
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    pub fn delay(&self, attempt: u32, advice: RetryAdvice, effect: &EffectId) -> Duration {
        if let Some(asked) = advice.retry_after {
            return asked.min(self.max);
        }
        let doublings = 1u32
            .checked_shl(attempt.saturating_sub(1))
            .unwrap_or(u32::MAX);
        let step = self
            .initial
            .checked_mul(doublings)
            .unwrap_or(self.max)
            .min(self.max);
        jitter(step, effect)
    }
}

fn jitter(step: Duration, effect: &EffectId) -> Duration {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in effect.0.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let half = step.as_nanos() / 2;
    let extra = half.saturating_mul(u128::from(hash % 1_001)) / 1_000;
    Duration::from_nanos(u64::try_from(half + extra).unwrap_or(u64::MAX))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Settle {
    WhenTheLookSucceeds,
    WhenThePostconditionAppears,
}

struct Settled<S, E> {
    observed: Result<Option<S>, E>,
    reads: u32,
}

#[async_trait::async_trait]
pub trait IntegrationOperation: Send + Sync + Sized {
    type State: ObservedState + Send;

    type Error: AdapterError;

    fn kind(&self) -> EffectName;

    fn target(&self) -> String;

    fn minimum(&self) -> HumanDecisionRequirement;

    fn payload(&self) -> String;

    async fn inspect(&self, ctx: &EffectContext) -> Result<Option<Self::State>, Self::Error>;

    async fn apply(
        &self,
        ctx: &EffectContext,
        authorized: &AuthorizedEffect<Self>,
    ) -> Result<(), Self::Error>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitAuthor {
    pub name: String,
    pub email: String,
}

#[derive(Clone, Debug)]
pub struct StepParams {
    pub capability: CapabilityId,
    pub repo: Option<String>,
    pub head_owner: Option<String>,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub head_sha: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub draft: bool,
    pub pull_request: Option<u64>,
    pub check_workflow: Option<String>,
    pub decision_request: Option<HumanDecisionRequest>,
    pub issue_key: Option<String>,
    pub issue_updated: Option<String>,
    pub reaching: Option<String>,
    pub mention: Option<String>,
    pub account: Option<String>,
    pub author: Option<CommitAuthor>,
    pub earned: StepOutputs,
}

impl StepParams {
    pub fn for_capability(capability: CapabilityId) -> Self {
        Self {
            capability,
            repo: None,
            head_owner: None,
            branch: None,
            base: None,
            head_sha: None,
            title: None,
            body: None,
            draft: false,
            pull_request: None,
            check_workflow: None,
            decision_request: None,
            issue_key: None,
            issue_updated: None,
            reaching: None,
            mention: None,
            account: None,
            author: None,
            earned: StepOutputs::default(),
        }
    }

    pub fn observing(mut self, work_item: Option<&WorkItemState>) -> Self {
        if let Some(work_item) = work_item {
            self.issue_key = Some(work_item.id.clone());
            self.issue_updated = work_item.revision.clone();
        }
        self
    }

    pub fn earned_pull_request(&self, kind: &EffectName) -> Result<u64, EffectError> {
        self.earned
            .pull_request()
            .ok_or_else(|| EffectError::Unbuildable {
                kind: kind.clone(),
                reason: "no step before this one in this run opened a pull request, and a \
                         later step is given what a step earned rather than a number from \
                         the step parameters"
                    .to_string(),
            })
    }

    pub fn earned_head_sha(&self, kind: &EffectName) -> Result<String, EffectError> {
        self.earned
            .head_sha()
            .map(str::to_string)
            .ok_or_else(|| EffectError::Unbuildable {
                kind: kind.clone(),
                reason: "no step before this one in this run committed the workspace, and a \
                         later step publishes the commit a step earned rather than a \
                         `head_sha` from the step parameters"
                    .to_string(),
            })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StepOutputs {
    pull_request: Option<u64>,
    verdict: Option<Verdict>,
    head_sha: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OutputRefusal {
    #[error(
        "the `{step}` step answered with the external reference `{answered}`, which is not \
         a pull request number, and a later step is given no guess in its place"
    )]
    Unreadable { step: EffectName, answered: String },

    #[error(
        "the `{step}` step named no pull request, and a later step is given no guess in \
         its place"
    )]
    Unnamed { step: EffectName },

    #[error(
        "the `{step}` step names pull request {answered} and this run already earned \
         {held}, so no later step can be told which one it acts on"
    )]
    Diverged {
        step: EffectName,
        held: u64,
        answered: u64,
    },

    #[error(
        "an evaluation step answered `{answered}` and this run already earned the verdict \
         `{held}`, so no later step can be told which one it acts on"
    )]
    Reconsidered {
        held: &'static str,
        answered: &'static str,
    },

    #[error(
        "the commit step answered `{answered}`, which is not forty hexadecimal characters, \
         and a later step is given no guess in its place"
    )]
    Misspelt { answered: String },

    #[error(
        "the commit step answered `{answered}` and this run already earned `{held}`, so no \
         later step can be told which sha it publishes"
    )]
    Recommitted { held: String, answered: String },
}

impl StepOutputs {
    pub fn pull_request(&self) -> Option<u64> {
        self.pull_request
    }

    pub fn verdict(&self) -> Option<&Verdict> {
        self.verdict.as_ref()
    }

    pub fn head_sha(&self) -> Option<&str> {
        self.head_sha.as_deref()
    }

    pub fn record_head_sha(&mut self, answered: &str) -> Result<(), OutputRefusal> {
        let answered = answered.trim();
        if !crate::git::publish::is_object_name(answered) {
            return Err(OutputRefusal::Misspelt {
                answered: answered.to_string(),
            });
        }
        match &self.head_sha {
            Some(held) if held != answered => Err(OutputRefusal::Recommitted {
                held: held.clone(),
                answered: answered.to_string(),
            }),
            _ => {
                self.head_sha = Some(answered.to_string());
                Ok(())
            }
        }
    }

    pub fn record_verdict(&mut self, answered: Verdict) -> Result<(), OutputRefusal> {
        match &self.verdict {
            Some(held) if *held != answered => Err(OutputRefusal::Reconsidered {
                held: held.as_str(),
                answered: answered.as_str(),
            }),
            _ => {
                self.verdict = Some(answered);
                Ok(())
            }
        }
    }

    pub fn record(&mut self, receipt: &ErasedReceipt) -> Result<(), OutputRefusal> {
        match receipt.kind.as_str() {
            ENSURE_PULL_REQUEST => self.record_pull_request(receipt),
            _ => Ok(()),
        }
    }

    fn record_pull_request(&mut self, receipt: &ErasedReceipt) -> Result<(), OutputRefusal> {
        let step = receipt.kind.clone();
        let answered = receipt
            .external_ref
            .as_deref()
            .ok_or_else(|| OutputRefusal::Unnamed { step: step.clone() })?;
        let number = answered
            .parse::<u64>()
            .map_err(|_| OutputRefusal::Unreadable {
                step: step.clone(),
                answered: answered.to_string(),
            })?;
        match self.pull_request {
            Some(held) if held != number => Err(OutputRefusal::Diverged {
                step,
                held,
                answered: number,
            }),
            _ => {
                self.pull_request = Some(number);
                Ok(())
            }
        }
    }
}

pub fn required<T: Clone>(
    held: &Option<T>,
    kind: &EffectName,
    parameter: &'static str,
) -> Result<T, EffectError> {
    held.clone().ok_or_else(|| EffectError::Unbuildable {
        kind: kind.clone(),
        reason: format!("the step names no `{parameter}`"),
    })
}

pub trait FromStepParams: Sized {
    fn from_params(executor: &Executor<'_>, params: &StepParams) -> Result<Self, EffectError>;
}

pub fn build<O>(
    executor: &Executor<'_>,
    params: &StepParams,
) -> Result<Box<dyn DynEffect>, EffectError>
where
    O: FromStepParams + IntegrationOperation + 'static,
{
    Ok(Box::new(O::from_params(executor, params)?))
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ErasedReceipt {
    pub kind: EffectName,
    pub effect_id: EffectId,
    pub payload_hash: PayloadHash,
    pub target: String,
    pub outcome: EffectOutcome,
    pub postcondition: String,
    pub external_ref: Option<String>,
}

impl ErasedReceipt {
    pub fn of<T>(kind: EffectName, receipt: EffectReceipt<T>) -> Self {
        Self {
            kind,
            effect_id: receipt.effect_id,
            payload_hash: receipt.payload_hash,
            target: receipt.target,
            outcome: receipt.outcome,
            postcondition: receipt.postcondition,
            external_ref: receipt.external_ref,
        }
    }
}

#[async_trait::async_trait]
pub trait DynEffect: Send + Sync {
    fn kind(&self) -> EffectName;

    async fn run(
        self: Box<Self>,
        executor: &Executor<'_>,
        params: &StepParams,
    ) -> Result<ErasedReceipt, EffectError>;
}

#[async_trait::async_trait]
impl<O> DynEffect for O
where
    O: IntegrationOperation + 'static,
{
    fn kind(&self) -> EffectName {
        IntegrationOperation::kind(self)
    }

    async fn run(
        self: Box<Self>,
        executor: &Executor<'_>,
        params: &StepParams,
    ) -> Result<ErasedReceipt, EffectError> {
        let kind = IntegrationOperation::kind(&*self);
        let proposed = ProposedEffect {
            capability: params.capability,
            kind: kind.clone(),
            target: IntegrationOperation::target(&*self),
            payload: IntegrationOperation::payload(&*self),
        };
        executor
            .execute(proposed, *self)
            .await
            .map(|receipt| ErasedReceipt::of(kind, receipt))
    }
}

pub struct ResolvedDecision {
    binding: DecisionBinding,
}

impl ResolvedDecision {
    pub fn approved(binding: DecisionBinding, verdict: &InterpretedHumanDecision) -> Option<Self> {
        matches!(verdict, InterpretedHumanDecision::Approve).then_some(Self { binding })
    }

    pub fn binding(&self) -> &DecisionBinding {
        &self.binding
    }
}

/// ```
/// use fiddle_runtime::effect::AuthorizedEffect;
/// fn takes_an_envelope<T>(_: &AuthorizedEffect<T>) {}
/// ```
///
/// ```compile_fail
/// use fiddle_runtime::effect::AuthorizedEffect;
/// use fiddle_runtime::core::{EffectId, PayloadHash};
///
/// let forged: AuthorizedEffect<()> = AuthorizedEffect {
///     effect_id: EffectId("0000000000000000".to_string()),
///     payload_hash: PayloadHash("0000000000000000".to_string()),
///     operation: (),
/// };
/// ```
pub struct AuthorizedEffect<T> {
    effect_id: EffectId,
    payload_hash: PayloadHash,
    operation: T,
}

impl<T: IntegrationOperation> AuthorizedEffect<T> {
    pub fn claimed(
        grant: &crate::factory::effect_delivery::Grant<crate::factory::effect_delivery::ByClaim>,
        operation: T,
    ) -> Result<AuthorizedEffect<T>, EffectError> {
        let kind = operation.kind();
        let payload = operation.payload();
        if grant.effect() != &kind || grant.resource() != operation.target() {
            return Err(EffectError::Unbuildable {
                kind,
                reason: "the claim grants another effect or resource than this operation names"
                    .to_string(),
            });
        }
        if grant.payload() != payload {
            return Err(EffectError::PayloadDiverged {
                kind,
                approved: fiddle_core::payload_hash(grant.payload()),
                applying: fiddle_core::payload_hash(&payload),
            });
        }
        Ok(AuthorizedEffect {
            effect_id: grant.effect_id().clone(),
            payload_hash: fiddle_core::payload_hash(&payload),
            operation,
        })
    }
}

impl<T> AuthorizedEffect<T> {
    pub fn effect_id(&self) -> &EffectId {
        &self.effect_id
    }

    pub fn payload_hash(&self) -> &PayloadHash {
        &self.payload_hash
    }
}

pub struct Executor<'a> {
    capability: CapabilityId,
    project: String,
    invocation_ref: String,
    deployment: &'a dyn DeploymentPolicy,
    ctx: &'a EffectContext,
    trace: &'a dyn EffectTrace,
    read_retry: ReadRetry,
}

impl<'a> Executor<'a> {
    pub fn new(
        capability: CapabilityId,
        project: String,
        invocation_ref: String,
        deployment: &'a dyn DeploymentPolicy,
        ctx: &'a EffectContext,
        trace: &'a dyn EffectTrace,
        read_retry: ReadRetry,
    ) -> Self {
        Self {
            capability,
            project,
            invocation_ref,
            deployment,
            ctx,
            trace,
            read_retry,
        }
    }

    pub fn capability(&self) -> CapabilityId {
        self.capability
    }

    pub fn project(&self) -> &str {
        &self.project
    }

    pub fn invocation_ref(&self) -> &str {
        &self.invocation_ref
    }

    pub fn git(&self) -> Result<&GitCli, GitError> {
        self.ctx.git_client()
    }

    pub fn gh(&self) -> Result<&GhCli, GhError> {
        self.ctx.gh_client()
    }

    pub fn cancel(&self) -> &CancellationToken {
        &self.ctx.cancel
    }

    pub async fn observe_checks(
        &self,
        repo: &str,
        head_sha: &str,
        required: &[String],
    ) -> Observation<VerificationState> {
        match self.ctx.gh_client() {
            Ok(gh) => {
                crate::github::observe_checks(gh, repo, head_sha, required, &self.ctx.cancel).await
            }
            Err(absent) => Observation::Unavailable {
                source: fiddle_core::SourceRef(format!("github:{repo}/commits/{head_sha}")),
                reason: absent.to_string(),
            },
        }
    }

    pub async fn execute<O>(
        &self,
        proposed: ProposedEffect,
        operation: O,
    ) -> Result<EffectReceipt<<O::State as ObservedState>::Value>, EffectError>
    where
        O: IntegrationOperation,
    {
        self.walk(proposed, operation, None).await
    }

    pub async fn execute_decided<O>(
        &self,
        proposed: ProposedEffect,
        operation: O,
        decision: &ResolvedDecision,
    ) -> Result<EffectReceipt<<O::State as ObservedState>::Value>, EffectError>
    where
        O: IntegrationOperation,
    {
        self.walk(proposed, operation, Some(decision)).await
    }

    async fn walk<O>(
        &self,
        proposed: ProposedEffect,
        operation: O,
        decision: Option<&ResolvedDecision>,
    ) -> Result<EffectReceipt<<O::State as ObservedState>::Value>, EffectError>
    where
        O: IntegrationOperation,
    {
        let kind = proposed.kind.clone();

        if registry::describe(&kind).is_none() {
            return Err(EffectError::UnknownEffect { kind });
        }

        self.trace.step(&kind, ExecutionStep::ValidateCapability);
        if proposed.capability != self.capability {
            return Err(EffectError::PolicyDenied {
                kind: kind.clone(),
                reason: format!(
                    "an executor bound to {} cannot propose for {}",
                    self.capability.0, proposed.capability.0
                ),
            });
        }

        let performing = operation.kind();
        if performing != kind {
            return Err(EffectError::IdentityDiverged {
                kind: kind.clone(),
                part: "kind",
                proposed: kind.to_string(),
                performing: performing.to_string(),
            });
        }

        let performing = operation.target();
        if performing != proposed.target {
            return Err(EffectError::IdentityDiverged {
                kind: kind.clone(),
                part: "target",
                proposed: proposed.target.clone(),
                performing,
            });
        }

        self.trace.step(&kind, ExecutionStep::DeriveIdentity);
        let effect_id = effect_id(
            &self.project,
            &self.invocation_ref,
            kind.as_str(),
            &proposed.target,
        );
        let payload_hash = payload_hash(&proposed.payload);

        self.trace.step(&kind, ExecutionStep::InspectPostcondition);
        match self
            .read_until_settled(&operation, &effect_id, Settle::WhenTheLookSucceeds)
            .await
            .observed
        {
            Ok(Some(state)) => {
                return Ok(receipt(
                    effect_id,
                    payload_hash,
                    proposed.target,
                    EffectOutcome::Committed,
                    state,
                ))
            }
            Ok(None) => {}
            Err(error) => return Err(adapter_failure(&kind, error)),
        }

        self.trace.step(&kind, ExecutionStep::CombinePolicy);
        match combine(operation.minimum(), self.deployment.rule_for(&kind)) {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny { reason } => {
                return Err(EffectError::PolicyDenied {
                    kind: kind.clone(),
                    reason,
                })
            }
            PolicyDecision::RequireHumanDecision { reason } => match decision {
                None => {
                    return Err(EffectError::HumanDecisionRequired {
                        kind: kind.clone(),
                        reason,
                    })
                }
                Some(decision) => {
                    self.trace.step(&kind, ExecutionStep::ResolveDecision);
                    let binding = decision.binding();

                    if binding.effect != effect_id {
                        return Err(EffectError::HumanDecisionRequired {
                            kind: kind.clone(),
                            reason: format!(
                                "the decision in hand answers effect {} and this is {}, \
                                 so nothing has answered it yet: {reason}",
                                binding.effect.0, effect_id.0
                            ),
                        });
                    }

                    if binding.payload != payload_hash {
                        return Err(EffectError::PayloadDiverged {
                            kind: kind.clone(),
                            approved: binding.payload.clone(),
                            applying: payload_hash.clone(),
                        });
                    }
                }
            },
        }

        self.trace.step(&kind, ExecutionStep::Authorize);
        let authorized = AuthorizedEffect {
            effect_id: effect_id.clone(),
            payload_hash: payload_hash.clone(),
            operation,
        };

        let applying = fiddle_core::payload_hash(&authorized.operation.payload());
        if authorized.payload_hash() != &applying {
            return Err(EffectError::PayloadDiverged {
                kind: kind.clone(),
                approved: authorized.payload_hash().clone(),
                applying,
            });
        }

        self.trace.step(&kind, ExecutionStep::Apply);
        let dispatched = authorized.operation.apply(self.ctx, &authorized).await;

        self.trace.step(&kind, ExecutionStep::ObservePostcondition);
        let settled = self
            .read_until_settled(
                &authorized.operation,
                &effect_id,
                Settle::WhenThePostconditionAppears,
            )
            .await;
        let spent = spent(settled.reads);

        match settled.observed {
            Ok(Some(state)) => Ok(receipt(
                effect_id,
                payload_hash,
                proposed.target,
                EffectOutcome::Committed,
                state,
            )),
            Ok(None) => match dispatched {
                Err(error) if error.outcome(EffectPhase::Apply) == EffectOutcome::NotCommitted => {
                    Err(adapter_failure(&kind, error))
                }
                Err(error) => Err(EffectError::Unresolved {
                    kind: kind.clone(),
                    reason: format!(
                        "the write was not observed{spent} and its answer was lost: {error}"
                    ),
                }),
                Ok(()) => Err(EffectError::Unresolved {
                    kind: kind.clone(),
                    reason: format!(
                        "the adapter reported success and the postcondition was \
                         not observed{spent}"
                    ),
                }),
            },
            Err(read_error) => match read_error.duplicates() {
                Some(count) => Err(EffectError::DuplicateState {
                    kind: kind.clone(),
                    count,
                }),
                None => match dispatched {
                    Err(error)
                        if error.outcome(EffectPhase::Apply) == EffectOutcome::NotCommitted =>
                    {
                        Err(adapter_failure(&kind, error))
                    }
                    unsettled => Err(EffectError::Unresolved {
                        kind: kind.clone(),
                        reason: format!(
                            "the outcome was unknown{} and the postcondition could \
                             not be read{spent}: {read_error}",
                            match &unsettled {
                                Err(error) => format!(" ({error})"),
                                Ok(()) => String::new(),
                            }
                        ),
                    }),
                },
            },
        }
    }

    async fn read_until_settled<O: IntegrationOperation>(
        &self,
        operation: &O,
        effect: &EffectId,
        settle: Settle,
    ) -> Settled<O::State, O::Error> {
        let mut reads: u32 = 0;
        loop {
            let observed = operation.inspect(self.ctx).await;
            reads += 1;

            let advice = match &observed {
                Ok(Some(_)) => return Settled { observed, reads },
                Ok(None) => match settle {
                    Settle::WhenTheLookSucceeds => return Settled { observed, reads },
                    Settle::WhenThePostconditionAppears => RetryAdvice::default(),
                },
                Err(error) if !error.is_worth_reading_again() => {
                    return Settled { observed, reads }
                }
                Err(error) => error.advice(),
            };

            if reads >= self.read_retry.attempts() {
                return Settled { observed, reads };
            }

            let delay = self.read_retry.delay(reads, advice, effect);
            tokio::select! {
                _ = self.ctx.cancel.cancelled() => return Settled { observed, reads },
                _ = self.read_retry.clock.wait(delay) => {}
            }
        }
    }
}

fn spent(reads: u32) -> String {
    match reads {
        0 | 1 => String::new(),
        reads => format!(" over {reads} reads"),
    }
}

fn receipt<S: ObservedState>(
    effect_id: EffectId,
    payload_hash: PayloadHash,
    target: String,
    outcome: EffectOutcome,
    state: S,
) -> EffectReceipt<S::Value> {
    EffectReceipt {
        effect_id,
        payload_hash,
        target,
        outcome,
        postcondition: state.describe(),
        external_ref: state.reference(),
        value: state.into_value(),
    }
}

fn adapter_failure<E: AdapterError>(kind: &EffectName, error: E) -> EffectError {
    match error.duplicates() {
        Some(count) => EffectError::DuplicateState {
            kind: kind.clone(),
            count,
        },
        None => EffectError::Adapter {
            kind: kind.clone(),
            source: Box::new(error),
        },
    }
}
