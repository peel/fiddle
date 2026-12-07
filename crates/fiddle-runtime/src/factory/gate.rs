use fiddle_core::decision::{decision_request_id, DecisionBinding};
use fiddle_core::{
    effect_id, payload_hash, Direction, EffectName, FactBinding, Published, RequestKey,
};
use tokio_util::sync::CancellationToken;

use super::artifact::ArtifactRef;
use super::decision::{
    held, persist, refuse, refused, Approval, ApprovalError, Current, Decision, InteractionSource,
    Outcome, Pending, Question, Recorder, Response, Stale, Suspension,
};
use crate::human::validate::Decider;

#[async_trait::async_trait(?Send)]
pub trait Gatekeeper: Send + Sync {
    fn source(&self) -> InteractionSource;

    fn actors(&self) -> Vec<Decider>;

    fn requirements(&self) -> &str;

    fn directions(&self) -> &[Direction];

    async fn ask(
        &self,
        binding: &DecisionBinding,
        cancel: &CancellationToken,
    ) -> Result<Question, String>;

    async fn responses(
        &self,
        question: &Question,
        cancel: &CancellationToken,
    ) -> Result<Vec<Response>, String>;

    async fn decide(
        &self,
        pending: &Pending,
        current: &Current<'_>,
        responses: &[Response],
        recorder: &Recorder<'_>,
    ) -> Result<Decision, ApprovalError>;

    async fn close(
        &self,
        question: &Question,
        reason: &Published,
        cancel: &CancellationToken,
    ) -> Result<(), String>;
}

pub struct Gated<'g> {
    pub candidate: &'g ArtifactRef,
    pub kind: &'g EffectName,
    pub resource: &'g str,
    pub payload: &'g str,
    pub facts: &'g [FactBinding],
}

pub enum Passed {
    Approved(Approval),
    Awaiting(String),
    Rejected(Published),
}

#[derive(Debug, thiserror::Error)]
pub enum GateError {
    #[error("the question could not be asked: {0}")]
    Unasked(String),

    #[error("the answers to the question could not be read: {0}")]
    Unread(String),

    #[error("the rejection is recorded, and the question could not be closed: {0}")]
    Unclosed(String),

    #[error(transparent)]
    Approval(#[from] ApprovalError),
}

fn selected(directions: &[Direction]) -> Vec<&str> {
    directions
        .iter()
        .filter(|direction| direction.authorized)
        .map(|direction| direction.id.as_str())
        .collect()
}

fn stale(stale: &[Stale]) -> String {
    let named: Vec<String> = stale
        .iter()
        .map(|it| serde_json::to_string(it).unwrap_or_default())
        .collect();
    format!(
        "the answer is to a proposal that has since changed ({}); a changed proposal is asked \
         again when its candidate changes",
        named.join(", ")
    )
}

fn waiting(suspension: Suspension) -> String {
    match suspension {
        Suspension::Unanswered => "no entitled person has answered the question yet",
        Suspension::Unclear => "the answer is neither an approval nor a refusal",
        Suspension::BudgetExhausted => "the budget for reading answers is spent",
        Suspension::Conflicting => "two entitled answers at one position disagree",
    }
    .to_string()
}

async fn closed(
    keeper: &dyn Gatekeeper,
    pending: &Pending,
    reason: Published,
    cancel: &CancellationToken,
) -> Result<Passed, GateError> {
    keeper
        .close(&pending.proposal().question, &reason, cancel)
        .await
        .map_err(GateError::Unclosed)?;
    Ok(Passed::Rejected(reason))
}

pub async fn pass(
    keeper: &dyn Gatekeeper,
    recorder: &Recorder<'_>,
    gated: &Gated<'_>,
) -> Result<Passed, GateError> {
    let scope = recorder.scope;
    let cancel = scope.cancel;
    let effect = effect_id(
        scope.project,
        scope.invocation_ref,
        gated.kind.as_str(),
        gated.resource,
    );
    let payload = payload_hash(gated.payload);
    let found = held(
        recorder.authority,
        recorder.reader,
        cancel,
        gated.candidate,
        &effect,
        &payload,
    )
    .await?;
    let directions = keeper.directions();
    let chosen = selected(directions);
    let Some(pending) = found else {
        let binding = DecisionBinding {
            request: decision_request_id(scope.project, scope.invocation_ref, &effect),
            effect: effect.clone(),
            payload: payload.clone(),
            head_sha: gated.candidate.object.as_str().to_string(),
        };
        let question = keeper
            .ask(&binding, cancel)
            .await
            .map_err(GateError::Unasked)?;
        let proposal = super::decision::Proposal {
            request: RequestKey::derive(
                recorder.authority.work(),
                keeper.requirements(),
                directions,
                &chosen,
            )
            .map_err(ApprovalError::from)?,
            source: keeper.source(),
            question,
            actors: keeper.actors(),
            candidate: gated.candidate.clone(),
            effect,
            payload,
            facts: gated.facts.to_vec(),
        };
        let observed = recorder
            .authority
            .read(cancel)
            .await
            .map_err(|_| GateError::Unread("the record could not be read".to_string()))?
            .ok_or_else(|| GateError::Unread("the record holds no head".to_string()))?;
        persist(recorder, &observed, &proposal).await?;
        return Ok(Passed::Awaiting(
            "the question is asked and waits for an entitled answer".to_string(),
        ));
    };
    if let Some(reason) = refused(recorder.authority, recorder.reader, cancel, pending.id()).await?
    {
        return closed(keeper, &pending, reason, cancel).await;
    }
    let responses = keeper
        .responses(&pending.proposal().question, cancel)
        .await
        .map_err(GateError::Unread)?;
    let actors = keeper.actors();
    let current = Current {
        requirements: keeper.requirements(),
        directions,
        selected: &chosen,
        candidate: gated.candidate,
        effect: &effect,
        payload: &payload,
        facts: gated.facts,
        actors: &actors,
    };
    let decision = keeper
        .decide(&pending, &current, &responses, recorder)
        .await?;
    match decision.outcome {
        Outcome::Approved(approval) => Ok(Passed::Approved(approval)),
        Outcome::Rejected { reason } => {
            let reference = decision
                .answered_by
                .as_ref()
                .map_or("", |answered| answered.reference.as_str());
            refuse(recorder, &pending, reference, &reason).await?;
            closed(keeper, &pending, reason, cancel).await
        }
        Outcome::Suspended(suspension) => Ok(Passed::Awaiting(waiting(suspension))),
        Outcome::Invalidated { stale: changed } => Ok(Passed::Awaiting(stale(&changed))),
        Outcome::Redirected(_) => Ok(Passed::Awaiting(
            "the answer redirects the work; the redirect is recorded and the next run reads it"
                .to_string(),
        )),
    }
}
