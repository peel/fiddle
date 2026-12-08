use fiddle_core::decision::{DecisionBinding, DecisionRequestId};
use fiddle_core::{
    effect_id, payload_hash, Digest, Direction, EffectName, FactBinding, Published, RequestKey,
};
use tokio_util::sync::CancellationToken;

use super::artifact::ArtifactRef;
use super::decision::{
    approve, approved, held, persist, refuse, refused, Approval, ApprovalError, Current, Decision,
    InteractionSource, Outcome, Pending, Proposal, Question, Recorder, Response, Stale, Suspension,
};
use crate::human::validate::Decider;

const GATE_REQUEST: &str = "gate.request";

const REDIRECTED: &str =
    "the answer redirects the work; the redirect is recorded and the next run reads it";

#[async_trait::async_trait(?Send)]
pub trait Gatekeeper: Send + Sync {
    fn source(&self) -> InteractionSource;

    fn actors(&self) -> Vec<Decider>;

    fn requirements(&self) -> &str;

    fn directions(&self) -> &[Direction];

    async fn ask_or_reuse(
        &self,
        binding: &DecisionBinding,
        cancel: &CancellationToken,
    ) -> Result<Question, String>;

    async fn responses(
        &self,
        question: &Question,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Response>>, String>;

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
        closing: &Closing,
        cancel: &CancellationToken,
    ) -> Result<(), String>;
}

pub enum Closing {
    Approved,
    Rejected(Published),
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

    #[error("the question is asked, and the record could not be read to keep it: {0}")]
    Unrecorded(String),

    #[error("the answer is recorded, and the question it answers could not be closed: {0}")]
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

fn named(stale: &[Stale]) -> String {
    stale
        .iter()
        .map(|it| serde_json::to_string(it).unwrap_or_default())
        .collect::<Vec<String>>()
        .join(", ")
}

fn asked_again(stale: &[Stale]) -> String {
    format!(
        "the proposal the answer was given to has since changed ({}); the question is asked \
         again about the proposal as it is now",
        named(stale)
    )
}

fn unanswerable(stale: &[Stale]) -> String {
    format!(
        "the answer is to a proposal this run cannot act on ({}), so nothing is acted on",
        named(stale)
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
    closing: &Closing,
    cancel: &CancellationToken,
) -> Result<(), GateError> {
    keeper
        .close(&pending.proposal().question, closing, cancel)
        .await
        .map_err(|why| failed(cancel, GateError::Unclosed(why)))
}

fn request_of(proposal: &Proposal) -> DecisionRequestId {
    let mut fields: Vec<Vec<u8>> = vec![proposal.request.0 .0.to_vec()];
    for fact in &proposal.facts {
        fields.push(fact.source.as_bytes().to_vec());
        fields.push(fact.revision.as_bytes().to_vec());
        fields.push(fact.digest.0.to_vec());
    }
    let framed: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    let digest = Digest::of_fields(GATE_REQUEST, &framed).to_string();
    DecisionRequestId(digest[..16].to_string())
}

fn failed(cancel: &CancellationToken, failure: GateError) -> GateError {
    match cancel.is_cancelled() {
        true => GateError::Approval(ApprovalError::Interrupted),
        false => failure,
    }
}

async fn asking(
    keeper: &dyn Gatekeeper,
    recorder: &Recorder<'_>,
    proposed: Proposal,
    answered: Option<&Question>,
) -> Result<(), GateError> {
    let cancel = recorder.scope.cancel;
    let binding = DecisionBinding {
        request: request_of(&proposed),
        effect: proposed.effect.clone(),
        payload: proposed.payload.clone(),
        head_sha: proposed.candidate.object.as_str().to_string(),
    };
    let mut question = keeper
        .ask_or_reuse(&binding, cancel)
        .await
        .map_err(|reason| failed(cancel, GateError::Unasked(reason)))?;
    if let Some(answered) = answered {
        if question.reference == answered.reference {
            return Err(GateError::Unasked(format!(
                "the question asked again is {}, which was already asked about the proposal \
                 before it changed",
                answered.reference
            )));
        }
        question.ordinal = question.ordinal.max(answered.ordinal + 1);
    }
    let proposal = Proposal {
        question,
        ..proposed
    };
    let observed = match recorder.authority.read(cancel).await {
        Ok(Some(observed)) => observed,
        Ok(None) => {
            return Err(GateError::Unrecorded(
                "the record holds no head to retain the question under".to_string(),
            ))
        }
        Err(_) if cancel.is_cancelled() => {
            return Err(GateError::Approval(ApprovalError::Interrupted))
        }
        Err(error) => return Err(GateError::Unrecorded(error.to_string())),
    };
    persist(recorder, &observed, &proposal).await?;
    Ok(())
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
    let proposed = Proposal {
        request: RequestKey::derive(
            recorder.authority.work(),
            keeper.requirements(),
            directions,
            &chosen,
        )
        .map_err(ApprovalError::from)?,
        source: keeper.source(),
        question: Question {
            reference: String::new(),
            ordinal: 0,
        },
        actors: keeper.actors(),
        candidate: gated.candidate.clone(),
        effect: effect.clone(),
        payload: payload.clone(),
        facts: gated.facts.to_vec(),
    };
    let Some(pending) = found else {
        asking(keeper, recorder, proposed, None).await?;
        return Ok(Passed::Awaiting(
            "the question is asked and waits for an entitled answer".to_string(),
        ));
    };
    if let Some(reason) = refused(recorder.authority, recorder.reader, cancel, pending.id()).await?
    {
        closed(keeper, &pending, &Closing::Rejected(reason.clone()), cancel).await?;
        return Ok(Passed::Rejected(reason));
    }
    if let Some(approval) = approved(recorder.authority, recorder.reader, cancel, &pending).await? {
        closed(keeper, &pending, &Closing::Approved, cancel).await?;
        return Ok(Passed::Approved(approval));
    }
    let asked = &pending.proposal().question;
    let Some(responses) = keeper
        .responses(asked, cancel)
        .await
        .map_err(|reason| failed(cancel, GateError::Unread(reason)))?
    else {
        asking(keeper, recorder, proposed, Some(asked)).await?;
        return Ok(Passed::Awaiting(
            "the question is no longer open where it was asked, so it is asked again".to_string(),
        ));
    };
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
    let reference = decision
        .answered_by
        .as_ref()
        .map_or(String::new(), |answered| answered.reference.clone());
    match decision.outcome {
        Outcome::Approved(approval) => {
            approve(recorder, &pending, &approval, &reference).await?;
            closed(keeper, &pending, &Closing::Approved, cancel).await?;
            Ok(Passed::Approved(approval))
        }
        Outcome::Rejected { reason, proposal } => {
            if proposal != pending.id() {
                return Err(GateError::Approval(ApprovalError::Diverged {
                    proposal: pending.id(),
                }));
            }
            refuse(recorder, &pending, &reference, &reason).await?;
            closed(keeper, &pending, &Closing::Rejected(reason.clone()), cancel).await?;
            Ok(Passed::Rejected(reason))
        }
        Outcome::Suspended(suspension) => Ok(Passed::Awaiting(waiting(suspension))),
        Outcome::Invalidated { stale }
            if stale
                .iter()
                .all(|it| matches!(it, Stale::Request | Stale::Fact { .. })) =>
        {
            asking(
                keeper,
                recorder,
                proposed,
                Some(&pending.proposal().question),
            )
            .await?;
            Ok(Passed::Awaiting(asked_again(&stale)))
        }
        Outcome::Invalidated { stale } => Ok(Passed::Awaiting(unanswerable(&stale))),
        Outcome::Redirected(_) => Ok(Passed::Awaiting(REDIRECTED.to_string())),
    }
}
