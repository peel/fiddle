use fiddle_core::decision::{DecisionBinding, DecisionRequestId, InterpretedHumanDecision};
use fiddle_core::{
    DefinitionContract, DefinitionDigest, Digest, Direction, EffectId, FactBinding, IdentityError,
    NodeId, NodeKey, PayloadHash, ProducerDigest, Published, RequestKey, WorkKey,
};
use tokio_util::sync::CancellationToken;

use super::artifact::{
    ArtifactKind, ArtifactRef, ObjectReader, ObjectWriter, ResolvedArtifact, WriteError,
};
use super::lease::{AdmissionLease, Clock};
use super::record::{OutputBinding, RecordHead};
use super::record_authority::{RecordAuthority, RecordScope};
use super::retain::{retain_under, RetainError, Retention};
use crate::agent::spend::SpendHook;
use crate::effect::ResolvedDecision;
use crate::human::interpret::{interpret_cited, InterpretationBounds};
use crate::human::validate::{Decider, Ignored, IgnoredReply};

pub const DECISION_NODE: &str = "decision/approval";

const SCHEMA: &str = "fiddle.decision.proposal.v1";
const PROPOSAL: &str = "decision.proposal";
const REDIRECT: &str = "decision.redirect";
const HUMAN: &str = "decision.human";

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InteractionSource {
    pub channel: String,
    pub conversation: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Proposal {
    pub request: RequestKey,
    pub source: InteractionSource,
    pub actors: Vec<Decider>,
    pub candidate: ArtifactRef,
    pub effect: EffectId,
    pub payload: PayloadHash,
    pub facts: Vec<FactBinding>,
}

impl Proposal {
    pub fn id(&self) -> Digest {
        let canonical = self.canonical();
        let mut fields: Vec<Vec<u8>> = vec![
            canonical.request.0 .0.to_vec(),
            canonical.source.channel.into_bytes(),
            canonical.source.conversation.into_bytes(),
            (canonical.actors.len() as u64).to_be_bytes().to_vec(),
        ];
        fields.extend(
            canonical
                .actors
                .iter()
                .map(|actor| actor.to_string().into_bytes()),
        );
        fields.push(canonical.candidate.object.as_str().as_bytes().to_vec());
        fields.push(canonical.candidate.digest.0.to_vec());
        fields.push(canonical.candidate.kind.as_str().as_bytes().to_vec());
        fields.push(canonical.effect.0.into_bytes());
        fields.push(canonical.payload.0.into_bytes());
        fields.push((canonical.facts.len() as u64).to_be_bytes().to_vec());
        for fact in &canonical.facts {
            fields.push(fact.source.as_bytes().to_vec());
            fields.push(fact.revision.as_bytes().to_vec());
            fields.push(fact.digest.0.to_vec());
        }
        let framed: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
        Digest::of_fields(PROPOSAL, &framed)
    }

    fn canonical(&self) -> Proposal {
        let mut actors = self.actors.clone();
        actors.sort();
        actors.dedup();
        let mut facts = self.facts.clone();
        facts.sort_by(|left, right| {
            (&left.source, &left.revision, left.digest).cmp(&(
                &right.source,
                &right.revision,
                right.digest,
            ))
        });
        facts.dedup();
        Proposal {
            actors,
            facts,
            ..self.clone()
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: String,
    request: RequestKey,
    source: InteractionSource,
    actors: Vec<Decider>,
    candidate: ArtifactRef,
    effect: String,
    payload: String,
    facts: Vec<FactBinding>,
}

impl Document {
    fn of(proposal: &Proposal) -> Document {
        Document {
            schema: SCHEMA.to_string(),
            request: proposal.request,
            source: proposal.source.clone(),
            actors: proposal.actors.clone(),
            candidate: proposal.candidate.clone(),
            effect: proposal.effect.0.clone(),
            payload: proposal.payload.0.clone(),
            facts: proposal.facts.clone(),
        }
    }

    fn into_proposal(self) -> Option<Proposal> {
        (self.schema == SCHEMA).then_some(Proposal {
            request: self.request,
            source: self.source,
            actors: self.actors,
            candidate: self.candidate,
            effect: EffectId(self.effect),
            payload: PayloadHash(self.payload),
            facts: self.facts,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    #[error("the proposal names no candidate commit, so there is nothing to approve")]
    NotACandidate,

    #[error("the proposal cannot be identified: {0}")]
    Identity(#[from] IdentityError),

    #[error("the proposal {proposal} could not be written as an object: {cause}")]
    Unwritten {
        proposal: Digest,
        cause: &'static str,
    },

    #[error("the proposal {proposal} could not be retained: {cause}")]
    Unretained {
        proposal: Digest,
        cause: &'static str,
    },

    #[error(
        "the record moved while the proposal {proposal} was retained; read it again before \
         asking"
    )]
    Conflict { proposal: Digest },

    #[error("the record holds {count} proposals {proposal}, and a question is asked from one")]
    NotPending { proposal: Digest, count: usize },

    #[error("the retained proposal {proposal} could not be read: {cause}")]
    Unread {
        proposal: Digest,
        cause: &'static str,
    },

    #[error("the retained proposal {proposal} does not hold the bindings its identity names")]
    Diverged { proposal: Digest },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pending {
    work: WorkKey,
    id: Digest,
    revision: String,
    proposal: Proposal,
}

impl Pending {
    pub fn id(&self) -> Digest {
        self.id
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }

    pub fn proposal(&self) -> &Proposal {
        &self.proposal
    }
}

pub async fn persist(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    clock: &dyn Clock,
    lease: &AdmissionLease,
    observed: &RecordHead,
    writer: &ObjectWriter,
    proposal: &Proposal,
) -> Result<Pending, ApprovalError> {
    if proposal.candidate.kind != ArtifactKind::Candidate {
        return Err(ApprovalError::NotACandidate);
    }
    let canonical = proposal.canonical();
    let id = canonical.id();
    let document =
        serde_json::to_vec(&Document::of(&canonical)).map_err(|_| ApprovalError::Unwritten {
            proposal: id,
            cause: "the proposal does not encode",
        })?;
    let bound = writer
        .blob(ArtifactKind::Evidence, &document)
        .map_err(|error| ApprovalError::Unwritten {
            proposal: id,
            cause: unwritten(&error),
        })?;
    let output = OutputBinding {
        key: NodeKey {
            generation: lease.generation(),
            node: NodeId::parse(DECISION_NODE)?,
            definition: definition(&canonical)?,
            input: id,
        },
        producer: ProducerDigest(Digest::of_fields(HUMAN, &[])),
        facts: canonical.facts.clone(),
        artifacts: vec![canonical.candidate.clone(), bound],
        evidence: vec![],
    };
    match retain_under(authority, scope, clock, lease, observed, &[output]).await {
        Ok(Retention::Retained(retained)) => Ok(Pending {
            work: authority.work().clone(),
            id,
            revision: retained.revision().to_string(),
            proposal: canonical,
        }),
        Ok(Retention::Conflict { .. }) => Err(ApprovalError::Conflict { proposal: id }),
        Err(error) => Err(ApprovalError::Unretained {
            proposal: id,
            cause: unretained(&error),
        }),
    }
}

pub async fn pending(
    authority: &RecordAuthority,
    reader: &ObjectReader,
    cancel: &CancellationToken,
    id: Digest,
) -> Result<Pending, ApprovalError> {
    let unread = |cause| ApprovalError::Unread {
        proposal: id,
        cause,
    };
    let head = authority
        .read(cancel)
        .await
        .map_err(|_| unread("the record could not be read"))?
        .ok_or(ApprovalError::NotPending {
            proposal: id,
            count: 0,
        })?;
    let held: Vec<&OutputBinding> = head
        .record()
        .outputs
        .iter()
        .filter(|output| output.key.node.as_str() == DECISION_NODE && output.key.input == id)
        .collect();
    let [output] = held.as_slice() else {
        return Err(ApprovalError::NotPending {
            proposal: id,
            count: held.len(),
        });
    };
    let of_kind = |kind| {
        output
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == kind)
            .ok_or(ApprovalError::Diverged { proposal: id })
    };
    let candidate = of_kind(ArtifactKind::Candidate)?;
    let bound = of_kind(ArtifactKind::Evidence)?;
    let ResolvedArtifact::Evidence(document) = reader
        .resolve(bound)
        .map_err(|error| unread(error.state()))?
    else {
        return Err(ApprovalError::Diverged { proposal: id });
    };
    let proposal = serde_json::from_slice::<Document>(&document)
        .ok()
        .and_then(Document::into_proposal)
        .ok_or(ApprovalError::Diverged { proposal: id })?;
    let holds = proposal.id() == id
        && proposal == proposal.canonical()
        && &proposal.candidate == candidate
        && proposal.facts == output.facts;
    if !holds {
        return Err(ApprovalError::Diverged { proposal: id });
    }
    Ok(Pending {
        work: authority.work().clone(),
        id,
        revision: head.revision().to_string(),
        proposal,
    })
}

pub struct Response {
    pub source: InteractionSource,
    pub reference: String,
    pub author: Decider,
    pub body: String,
}

pub struct Current<'c> {
    pub requirements: &'c str,
    pub directions: &'c [Direction],
    pub selected: &'c [&'c str],
    pub candidate: &'c ArtifactRef,
    pub effect: &'c EffectId,
    pub payload: &'c PayloadHash,
    pub facts: &'c [FactBinding],
    pub actors: &'c [Decider],
}

pub struct Interpreter<'i, M> {
    pub model: M,
    pub question: &'i str,
    pub bounds: &'i InterpretationBounds,
    pub spend: &'i SpendHook,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stale {
    Request,
    Candidate,
    Effect,
    Payload,
    Fact { source: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Suspension {
    Unanswered,
    Unclear,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceRef {
    pub source: InteractionSource,
    pub reference: String,
}

pub struct Approval {
    decision: ResolvedDecision,
}

impl Approval {
    pub fn decision(&self) -> &ResolvedDecision {
        &self.decision
    }
}

pub struct Redirect {
    pub request: RequestKey,
    pub direction: Direction,
    pub instruction: Published,
}

pub enum Outcome {
    Approved(Approval),
    Rejected { reason: Published },
    Redirected(Redirect),
    Suspended(Suspension),
    Invalidated { stale: Vec<Stale> },
}

pub struct Decision {
    pub outcome: Outcome,
    pub answered_by: Option<SourceRef>,
    pub evidence: Option<String>,
    pub declined: Vec<IgnoredReply>,
}

pub async fn decide<M>(
    pending: &Pending,
    current: &Current<'_>,
    responses: &[Response],
    interpreter: Interpreter<'_, M>,
) -> Result<Decision, ApprovalError>
where
    M: rig_core::completion::CompletionModel + 'static,
{
    let proposal = &pending.proposal;
    let (admitted, declined) = authoritative(proposal, current, responses);
    let Some(acted_on) = admitted.last() else {
        return Ok(Decision {
            outcome: Outcome::Suspended(Suspension::Unanswered),
            answered_by: None,
            evidence: None,
            declined,
        });
    };
    let answered_by = Some(SourceRef {
        source: acted_on.source.clone(),
        reference: acted_on.reference.clone(),
    });
    let stale = revalidate(&pending.work, proposal, current)?;
    if !stale.is_empty() {
        return Ok(Decision {
            outcome: Outcome::Invalidated { stale },
            answered_by,
            evidence: None,
            declined,
        });
    }
    let cited = interpret_cited(
        interpreter.model,
        interpreter.question,
        &acted_on.body,
        interpreter.bounds,
        interpreter.spend,
    )
    .await;
    let outcome = match cited.decision {
        InterpretedHumanDecision::Approve => {
            let binding = DecisionBinding {
                request: DecisionRequestId(pending.id.to_string()),
                effect: proposal.effect.clone(),
                payload: proposal.payload.clone(),
                head_sha: proposal.candidate.object.as_str().to_string(),
            };
            match ResolvedDecision::approved(binding, &InterpretedHumanDecision::Approve) {
                Some(decision) => Outcome::Approved(Approval { decision }),
                None => Outcome::Suspended(Suspension::Unclear),
            }
        }
        InterpretedHumanDecision::Reject { reason } => Outcome::Rejected { reason },
        InterpretedHumanDecision::Redirect { instruction } => Outcome::Redirected(redirected(
            &pending.work,
            pending.id,
            current,
            &acted_on.reference,
            instruction,
        )?),
        InterpretedHumanDecision::Unclear => Outcome::Suspended(Suspension::Unclear),
    };
    Ok(Decision {
        outcome,
        answered_by,
        evidence: cited.evidence,
        declined,
    })
}

fn authoritative<'r>(
    proposal: &Proposal,
    current: &Current<'_>,
    responses: &'r [Response],
) -> (Vec<&'r Response>, Vec<IgnoredReply>) {
    let mut admitted = Vec::new();
    let mut declined = Vec::new();
    for response in responses {
        let decline = |reason| IgnoredReply {
            comment: response.reference.clone(),
            author: response.author.clone(),
            reason,
        };
        if response.source != proposal.source {
            declined.push(decline(Ignored::ForeignSource));
        } else if !proposal.actors.contains(&response.author)
            || !current.actors.contains(&response.author)
        {
            declined.push(decline(Ignored::ActorNotAuthorized));
        } else {
            admitted.push(response);
        }
    }
    (admitted, declined)
}

fn revalidate(
    work: &WorkKey,
    proposal: &Proposal,
    current: &Current<'_>,
) -> Result<Vec<Stale>, ApprovalError> {
    let request = RequestKey::derive(
        work,
        current.requirements,
        current.directions,
        current.selected,
    )?;
    let mut stale = Vec::new();
    if request != proposal.request {
        stale.push(Stale::Request);
    }
    if current.candidate != &proposal.candidate {
        stale.push(Stale::Candidate);
    }
    if current.effect != &proposal.effect {
        stale.push(Stale::Effect);
    }
    if current.payload != &proposal.payload {
        stale.push(Stale::Payload);
    }
    for bound in &proposal.facts {
        let held = current
            .facts
            .iter()
            .any(|fact| fact.source == bound.source && fact.retains(bound).unwrap_or(false));
        if !held {
            stale.push(Stale::Fact {
                source: bound.source.clone(),
            });
        }
    }
    Ok(stale)
}

fn redirected(
    work: &WorkKey,
    proposal: Digest,
    current: &Current<'_>,
    reference: &str,
    instruction: Published,
) -> Result<Redirect, ApprovalError> {
    let id = Digest::of_fields(
        REDIRECT,
        &[
            &proposal.0,
            reference.as_bytes(),
            instruction.as_str().as_bytes(),
        ],
    );
    let direction = Direction {
        id: format!("redirect-{id}"),
        authorized: true,
    };
    let mut observed = current.directions.to_vec();
    observed.push(direction.clone());
    let mut selected = current.selected.to_vec();
    selected.push(&direction.id);
    let request = RequestKey::derive(work, current.requirements, &observed, &selected)?;
    Ok(Redirect {
        request,
        direction,
        instruction,
    })
}

fn definition(proposal: &Proposal) -> Result<DefinitionDigest, IdentityError> {
    let mut required: Vec<String> = proposal
        .facts
        .iter()
        .map(|fact| fact.source.clone())
        .collect();
    required.sort();
    required.dedup();
    DefinitionDigest::derive(&DefinitionContract {
        step_kind: "decision".into(),
        input_schema: SCHEMA.into(),
        output_schema: "fiddle.decision.answer.v1".into(),
        required_facts: required,
        minimum_authority: "Human".into(),
        acceptance: "an authorized person answers the exact retained proposal".into(),
    })
}

fn unwritten(error: &WriteError) -> &'static str {
    match error {
        WriteError::NotABlob { .. } => "the object is not a blob",
        WriteError::Oversize { .. } => "the proposal is larger than an evidence artifact may be",
        WriteError::FileName(_) | WriteError::NotAFile { .. } => "the object is not a file",
        WriteError::Unwritable { .. } => "git could not write the object",
    }
}

fn unretained(error: &RetainError) -> &'static str {
    match error {
        RetainError::NothingOffered | RetainError::Incomplete { .. } => {
            "the proposal is not a selectable output"
        }
        RetainError::ConflictingOutput { .. } => {
            "the record holds this proposal with different content"
        }
        RetainError::NotRetained { .. } => "the remote record does not retain the proposal",
        RetainError::NotSuperseded { .. } => "the proposal supersedes nothing",
        RetainError::Leased { .. } | RetainError::OutsideLease { .. } | RetainError::Lease(_) => {
            "the admission lease does not hold this generation"
        }
        RetainError::Update(_) => "the record update was refused",
        RetainError::Store(_) => "the record store failed",
    }
}
