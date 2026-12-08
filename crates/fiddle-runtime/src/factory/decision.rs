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
use crate::human::interpret::{interpret_cited, Cited, InterpretationBounds, Uninterpreted};
use crate::human::validate::{Decider, Ignored, IgnoredReply};

pub const DECISION_NODE: &str = "decision/approval";
pub const REDIRECT_NODE: &str = "decision/redirect";
pub const REJECTED_NODE: &str = "decision/rejected";
pub const APPROVED_NODE: &str = "decision/approved";

const SCHEMA: &str = "fiddle.decision.proposal.v1";
const REDIRECT_SCHEMA: &str = "fiddle.decision.redirect.v1";
const REJECTED_SCHEMA: &str = "fiddle.decision.rejected.v1";
const APPROVED_SCHEMA: &str = "fiddle.decision.approved.v1";
const PROPOSAL: &str = "decision.proposal";
const REDIRECT: &str = "decision.redirect";
const REJECTED: &str = "decision.rejected";
const APPROVED: &str = "decision.approved";
const HUMAN: &str = "decision.human";

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InteractionSource {
    pub channel: String,
    pub conversation: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub reference: String,
    pub ordinal: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Proposal {
    pub request: RequestKey,
    pub source: InteractionSource,
    pub question: Question,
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
            canonical.question.reference.into_bytes(),
            canonical.question.ordinal.to_be_bytes().to_vec(),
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
    question: Question,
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
            question: proposal.question.clone(),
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
            question: self.question,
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

    #[error("the reply to the proposal {proposal} was not interpreted, because the attempt was cancelled")]
    Cancelled { proposal: Digest },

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

    #[error("the record could not be read to find the proposal held for a candidate")]
    Unrecorded,

    #[error("the record was not read to find the proposal held for a candidate, because the attempt was cancelled")]
    Interrupted,

    #[error("the record holds {count} answers of one kind to the proposal {proposal}, and a proposal is answered once")]
    AnsweredTwice { proposal: Digest, count: usize },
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

pub struct Recorder<'r> {
    pub authority: &'r RecordAuthority,
    pub scope: &'r RecordScope<'r>,
    pub clock: &'r dyn Clock,
    pub lease: &'r AdmissionLease,
    pub writer: &'r ObjectWriter,
    pub reader: &'r ObjectReader,
}

pub async fn persist(
    recorder: &Recorder<'_>,
    observed: &RecordHead,
    proposal: &Proposal,
) -> Result<Pending, ApprovalError> {
    let Recorder {
        authority,
        scope,
        clock,
        lease,
        writer,
        ..
    } = *recorder;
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
            definition: definition(&canonical, "decision", SCHEMA)?,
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
    let proposal = read_proposal(reader, output)?;
    Ok(Pending {
        work: authority.work().clone(),
        id,
        revision: head.revision().to_string(),
        proposal,
    })
}

pub async fn held(
    authority: &RecordAuthority,
    reader: &ObjectReader,
    cancel: &CancellationToken,
    candidate: &ArtifactRef,
    effect: &EffectId,
    payload: &PayloadHash,
) -> Result<Option<Pending>, ApprovalError> {
    if candidate.kind != ArtifactKind::Candidate {
        return Err(ApprovalError::NotACandidate);
    }
    let Some(head) = authority
        .read(cancel)
        .await
        .map_err(|_| match cancel.is_cancelled() {
            true => ApprovalError::Interrupted,
            false => ApprovalError::Unrecorded,
        })?
    else {
        return Ok(None);
    };
    let mut found: Vec<Pending> = Vec::new();
    for output in head
        .record()
        .outputs
        .iter()
        .filter(|output| output.key.node.as_str() == DECISION_NODE)
    {
        let proposal = read_proposal(reader, output)?;
        if &proposal.candidate == candidate
            && &proposal.effect == effect
            && &proposal.payload == payload
        {
            found.push(Pending {
                work: authority.work().clone(),
                id: output.key.input,
                revision: head.revision().to_string(),
                proposal,
            });
        }
    }
    Ok(found
        .into_iter()
        .max_by_key(|pending| pending.proposal.question.ordinal))
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RejectedDocument {
    schema: String,
    proposal: Digest,
    reference: String,
    reason: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovedDocument {
    schema: String,
    proposal: Digest,
    reference: String,
}

struct Answer {
    node: &'static str,
    schema: &'static str,
    domain: &'static str,
    step: &'static str,
}

const REJECTION: Answer = Answer {
    node: REJECTED_NODE,
    schema: REJECTED_SCHEMA,
    domain: REJECTED,
    step: "rejected",
};

const APPROVAL: Answer = Answer {
    node: APPROVED_NODE,
    schema: APPROVED_SCHEMA,
    domain: APPROVED,
    step: "approved",
};

impl Answer {
    fn node(&self, proposal: Digest) -> String {
        format!("{}/{proposal}", self.node)
    }

    fn input(&self, proposal: Digest) -> Digest {
        Digest::of_fields(self.domain, &[&proposal.0])
    }

    async fn retain(
        &self,
        recorder: &Recorder<'_>,
        pending: &Pending,
        document: Result<Vec<u8>, serde_json::Error>,
    ) -> Result<(), ApprovalError> {
        let id = pending.id;
        let document = document.map_err(|_| ApprovalError::Unwritten {
            proposal: id,
            cause: "the answer does not encode",
        })?;
        let bound = recorder
            .writer
            .blob(ArtifactKind::Evidence, &document)
            .map_err(|error| ApprovalError::Unwritten {
                proposal: id,
                cause: unwritten(&error),
            })?;
        let proposal = &pending.proposal;
        let output = OutputBinding {
            key: NodeKey {
                generation: recorder.lease.generation(),
                node: NodeId::parse(&self.node(id))?,
                definition: definition(proposal, self.step, self.schema)?,
                input: self.input(id),
            },
            producer: ProducerDigest(Digest::of_fields(HUMAN, &[])),
            facts: proposal.facts.clone(),
            artifacts: vec![proposal.candidate.clone(), bound],
            evidence: vec![],
        };
        let cancel = recorder.scope.cancel;
        let observed = recorder
            .authority
            .read(cancel)
            .await
            .map_err(|_| unread_or_interrupted(cancel, id))?
            .ok_or(ApprovalError::NotPending {
                proposal: id,
                count: 0,
            })?;
        match retain_under(
            recorder.authority,
            recorder.scope,
            recorder.clock,
            recorder.lease,
            &observed,
            &[output],
        )
        .await
        {
            Ok(Retention::Retained(_)) => Ok(()),
            Ok(Retention::Conflict { .. }) => Err(ApprovalError::Conflict { proposal: id }),
            Err(error) => Err(ApprovalError::Unretained {
                proposal: id,
                cause: unretained(&error),
            }),
        }
    }

    async fn held(
        &self,
        authority: &RecordAuthority,
        reader: &ObjectReader,
        cancel: &CancellationToken,
        proposal: Digest,
    ) -> Result<Option<Vec<u8>>, ApprovalError> {
        let head = match authority.read(cancel).await {
            Ok(Some(head)) => head,
            Ok(None) => return Ok(None),
            Err(_) => return Err(unread_or_interrupted(cancel, proposal)),
        };
        let node = self.node(proposal);
        let held: Vec<&OutputBinding> = head
            .record()
            .outputs
            .iter()
            .filter(|output| output.key.node.as_str() == node)
            .collect();
        let output = match held.as_slice() {
            [] => return Ok(None),
            [output] => output,
            _ => {
                return Err(ApprovalError::AnsweredTwice {
                    proposal,
                    count: held.len(),
                })
            }
        };
        if output.key.input != self.input(proposal) {
            return Err(ApprovalError::Diverged { proposal });
        }
        let (_, document) = documented(reader, output, proposal)?;
        Ok(Some(document))
    }
}

fn unread_or_interrupted(cancel: &CancellationToken, proposal: Digest) -> ApprovalError {
    match cancel.is_cancelled() {
        true => ApprovalError::Interrupted,
        false => ApprovalError::Unread {
            proposal,
            cause: "the record could not be read",
        },
    }
}

pub async fn refuse(
    recorder: &Recorder<'_>,
    pending: &Pending,
    reference: &str,
    reason: &Published,
) -> Result<(), ApprovalError> {
    let document = serde_json::to_vec(&RejectedDocument {
        schema: REJECTED_SCHEMA.to_string(),
        proposal: pending.id,
        reference: reference.to_string(),
        reason: reason.as_str().to_string(),
    });
    REJECTION.retain(recorder, pending, document).await
}

pub async fn refused(
    authority: &RecordAuthority,
    reader: &ObjectReader,
    cancel: &CancellationToken,
    proposal: Digest,
) -> Result<Option<Published>, ApprovalError> {
    let Some(document) = REJECTION.held(authority, reader, cancel, proposal).await? else {
        return Ok(None);
    };
    let document: RejectedDocument =
        serde_json::from_slice(&document).map_err(|_| ApprovalError::Diverged { proposal })?;
    match document.schema == REJECTED_SCHEMA && document.proposal == proposal {
        true => Ok(Some(Published::of(document.reason))),
        false => Err(ApprovalError::Diverged { proposal }),
    }
}

pub async fn approve(
    recorder: &Recorder<'_>,
    pending: &Pending,
    approval: &Approval,
    reference: &str,
) -> Result<(), ApprovalError> {
    let expected = approved_by(pending).ok_or(ApprovalError::Diverged {
        proposal: pending.id,
    })?;
    if approval.proposal != pending.id || approval.decision.binding() != expected.binding() {
        return Err(ApprovalError::Diverged {
            proposal: pending.id,
        });
    }
    let document = serde_json::to_vec(&ApprovedDocument {
        schema: APPROVED_SCHEMA.to_string(),
        proposal: pending.id,
        reference: reference.to_string(),
    });
    APPROVAL.retain(recorder, pending, document).await
}

pub async fn approved(
    authority: &RecordAuthority,
    reader: &ObjectReader,
    cancel: &CancellationToken,
    pending: &Pending,
) -> Result<Option<Approval>, ApprovalError> {
    let proposal = pending.id;
    let Some(document) = APPROVAL.held(authority, reader, cancel, proposal).await? else {
        return Ok(None);
    };
    let document: ApprovedDocument =
        serde_json::from_slice(&document).map_err(|_| ApprovalError::Diverged { proposal })?;
    match document.schema == APPROVED_SCHEMA && document.proposal == proposal {
        true => approved_by(pending)
            .map(|decision| Some(Approval { decision, proposal }))
            .ok_or(ApprovalError::Diverged { proposal }),
        false => Err(ApprovalError::Diverged { proposal }),
    }
}

fn approved_by(pending: &Pending) -> Option<ResolvedDecision> {
    let proposal = &pending.proposal;
    let binding = DecisionBinding {
        request: DecisionRequestId(pending.id.to_string()),
        effect: proposal.effect.clone(),
        payload: proposal.payload.clone(),
        head_sha: proposal.candidate.object.as_str().to_string(),
    };
    ResolvedDecision::approved(binding, &InterpretedHumanDecision::Approve)
}

fn next_question(
    head: &RecordHead,
    reader: &ObjectReader,
    id: Digest,
    proposal: &Proposal,
) -> Result<Option<u64>, ApprovalError> {
    let mut bound: Option<u64> = None;
    for other in &head.record().outputs {
        if other.key.node.as_str() != DECISION_NODE || other.key.input == id {
            continue;
        }
        let asked = match read_proposal(reader, other) {
            Ok(asked) => asked,
            Err(ApprovalError::Diverged { .. }) => continue,
            Err(error) => return Err(error),
        };
        let bounds =
            asked.source == proposal.source && asked.question.ordinal >= proposal.question.ordinal;
        if bounds {
            bound = Some(bound.map_or(asked.question.ordinal, |held| {
                held.min(asked.question.ordinal)
            }));
        }
    }
    Ok(bound)
}

fn read_proposal(reader: &ObjectReader, output: &OutputBinding) -> Result<Proposal, ApprovalError> {
    let id = output.key.input;
    let (candidate, document) = documented(reader, output, id)?;
    let proposal = serde_json::from_slice::<Document>(&document)
        .ok()
        .and_then(Document::into_proposal)
        .ok_or(ApprovalError::Diverged { proposal: id })?;
    let holds = proposal.id() == id
        && proposal == proposal.canonical()
        && proposal.candidate == candidate
        && proposal.facts == output.facts;
    if !holds {
        return Err(ApprovalError::Diverged { proposal: id });
    }
    Ok(proposal)
}

fn documented(
    reader: &ObjectReader,
    output: &OutputBinding,
    id: Digest,
) -> Result<(ArtifactRef, Vec<u8>), ApprovalError> {
    let of_kind = |kind| {
        output
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == kind)
            .ok_or(ApprovalError::Diverged { proposal: id })
    };
    let candidate = of_kind(ArtifactKind::Candidate)?;
    let bound = of_kind(ArtifactKind::Evidence)?;
    match reader.resolve(bound) {
        Ok(ResolvedArtifact::Evidence(document)) => Ok((candidate.clone(), document)),
        Ok(_) => Err(ApprovalError::Diverged { proposal: id }),
        Err(error) => Err(ApprovalError::Unread {
            proposal: id,
            cause: error.state(),
        }),
    }
}

pub struct Response {
    pub source: InteractionSource,
    pub ordinal: u64,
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
    Redirected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Suspension {
    Unanswered,
    Unclear,
    BudgetExhausted,
    Conflicting,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceRef {
    pub source: InteractionSource,
    pub reference: String,
}

pub struct Approval {
    decision: ResolvedDecision,
    proposal: Digest,
}

impl Approval {
    pub(crate) fn carried(decision: ResolvedDecision, proposal: Digest) -> Approval {
        Approval { decision, proposal }
    }

    pub fn decision(&self) -> &ResolvedDecision {
        &self.decision
    }

    pub fn proposal(&self) -> Digest {
        self.proposal
    }
}

pub struct Redirect {
    pub reference: String,
    pub request: RequestKey,
    pub direction: Direction,
    pub instruction: Published,
}

pub enum Outcome {
    Approved(Approval),
    Rejected { reason: Published, proposal: Digest },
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
    recorder: &Recorder<'_>,
) -> Result<Decision, ApprovalError>
where
    M: rig_core::completion::CompletionModel + 'static,
{
    let proposal = &pending.proposal;
    let head = recorder
        .authority
        .read(recorder.scope.cancel)
        .await
        .map_err(|_| ApprovalError::Unread {
            proposal: pending.id,
            cause: "the record could not be read",
        })?
        .ok_or(ApprovalError::NotPending {
            proposal: pending.id,
            count: 0,
        })?;
    let bound = next_question(&head, recorder.reader, pending.id, proposal)?;
    let (admitted, declined) = authoritative(proposal, bound, current, responses);
    let decided = |outcome, answered_by, evidence, declined| Decision {
        outcome,
        answered_by,
        evidence,
        declined,
    };
    let Some(acted_on) = admitted.iter().max_by_key(|reply| reply.ordinal).copied() else {
        return Ok(decided(
            Outcome::Suspended(Suspension::Unanswered),
            None,
            None,
            declined,
        ));
    };
    let latest = admitted
        .iter()
        .filter(|reply| reply.ordinal == acted_on.ordinal)
        .count();
    if latest > 1 {
        return Ok(decided(
            Outcome::Suspended(Suspension::Conflicting),
            None,
            None,
            declined,
        ));
    }
    let answered_by = Some(SourceRef {
        source: acted_on.source.clone(),
        reference: acted_on.reference.clone(),
    });
    let stale = revalidate(&pending.work, proposal, current)?;
    if !stale.is_empty() {
        return Ok(decided(
            Outcome::Invalidated { stale },
            answered_by,
            None,
            declined,
        ));
    }
    let recorded = redirects_in(&head, recorder.reader, pending.id)?;
    if !recorded.is_empty() {
        let outcome = match recorded
            .into_iter()
            .find(|redirect| redirect.reference == acted_on.reference)
        {
            Some(redirect) => Outcome::Redirected(redirect),
            None => Outcome::Invalidated {
                stale: vec![Stale::Redirected],
            },
        };
        return Ok(decided(outcome, answered_by, None, declined));
    }
    let cited = match interpret_cited(
        interpreter.model,
        interpreter.question,
        &acted_on.body,
        interpreter.bounds,
        interpreter.spend,
    )
    .await
    {
        Ok(cited) => cited,
        Err(Uninterpreted::BudgetExhausted(_)) => {
            return Ok(decided(
                Outcome::Suspended(Suspension::BudgetExhausted),
                answered_by,
                None,
                declined,
            ))
        }
        Err(Uninterpreted::Cancelled { .. }) => {
            return Err(ApprovalError::Cancelled {
                proposal: pending.id,
            })
        }
    };
    let Cited { decision, evidence } = cited;
    let outcome = match decision {
        InterpretedHumanDecision::Approve => match approved_by(pending) {
            Some(decision) => Outcome::Approved(Approval {
                decision,
                proposal: pending.id,
            }),
            None => Outcome::Suspended(Suspension::Unclear),
        },
        InterpretedHumanDecision::Reject { reason } => Outcome::Rejected {
            reason,
            proposal: pending.id,
        },
        InterpretedHumanDecision::Redirect { instruction } => Outcome::Redirected(
            redirected(pending, current, &acted_on.reference, instruction, recorder).await?,
        ),
        InterpretedHumanDecision::Unclear => Outcome::Suspended(Suspension::Unclear),
    };
    Ok(decided(outcome, answered_by, evidence, declined))
}

fn authoritative<'r>(
    proposal: &Proposal,
    bound: Option<u64>,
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
        let answers = response.ordinal > proposal.question.ordinal
            && bound.is_none_or(|next| response.ordinal < next);
        if response.source != proposal.source {
            declined.push(decline(Ignored::ForeignSource));
        } else if !answers {
            declined.push(decline(Ignored::NotAnAnswer));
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

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RedirectDocument {
    schema: String,
    proposal: Digest,
    reference: String,
    request: RequestKey,
    direction: String,
    instruction: String,
}

fn redirect_id(proposal: Digest, reference: &str) -> Digest {
    Digest::of_fields(REDIRECT, &[&proposal.0, reference.as_bytes()])
}

fn direction_of(proposal: Digest, reference: &str) -> Direction {
    Direction {
        id: format!("redirect-{}", redirect_id(proposal, reference)),
        authorized: true,
    }
}

async fn redirected(
    pending: &Pending,
    current: &Current<'_>,
    reference: &str,
    instruction: Published,
    recorder: &Recorder<'_>,
) -> Result<Redirect, ApprovalError> {
    let id = pending.id;
    let direction = direction_of(id, reference);
    let mut observed = current.directions.to_vec();
    observed.push(direction.clone());
    let mut selected = current.selected.to_vec();
    selected.push(&direction.id);
    let request = RequestKey::derive(&pending.work, current.requirements, &observed, &selected)?;
    let document = serde_json::to_vec(&RedirectDocument {
        schema: REDIRECT_SCHEMA.to_string(),
        proposal: id,
        reference: reference.to_string(),
        request,
        direction: direction.id.clone(),
        instruction: instruction.as_str().to_string(),
    })
    .map_err(|_| ApprovalError::Unwritten {
        proposal: id,
        cause: "the redirect does not encode",
    })?;
    let bound = recorder
        .writer
        .blob(ArtifactKind::Evidence, &document)
        .map_err(|error| ApprovalError::Unwritten {
            proposal: id,
            cause: unwritten(&error),
        })?;
    let proposal = &pending.proposal;
    let output = OutputBinding {
        key: NodeKey {
            generation: recorder.lease.generation(),
            node: NodeId::parse(&redirect_node(id))?,
            definition: definition(proposal, "redirect", REDIRECT_SCHEMA)?,
            input: redirect_id(id, reference),
        },
        producer: ProducerDigest(Digest::of_fields(HUMAN, &[])),
        facts: proposal.facts.clone(),
        artifacts: vec![proposal.candidate.clone(), bound],
        evidence: vec![],
    };
    let unread = |_| ApprovalError::Unread {
        proposal: id,
        cause: "the record could not be read",
    };
    let observed = recorder
        .authority
        .read(recorder.scope.cancel)
        .await
        .map_err(unread)?
        .ok_or(ApprovalError::NotPending {
            proposal: id,
            count: 0,
        })?;
    match retain_under(
        recorder.authority,
        recorder.scope,
        recorder.clock,
        recorder.lease,
        &observed,
        &[output],
    )
    .await
    {
        Ok(Retention::Retained(_)) => Ok(Redirect {
            reference: reference.to_string(),
            request,
            direction,
            instruction,
        }),
        Ok(Retention::Conflict { .. }) => Err(ApprovalError::Conflict { proposal: id }),
        Err(error) => Err(ApprovalError::Unretained {
            proposal: id,
            cause: unretained(&error),
        }),
    }
}

pub fn redirect_node(proposal: Digest) -> String {
    format!("{REDIRECT_NODE}/{proposal}")
}

pub async fn redirects(
    authority: &RecordAuthority,
    reader: &ObjectReader,
    cancel: &CancellationToken,
    proposal: Digest,
) -> Result<Vec<Redirect>, ApprovalError> {
    match authority.read(cancel).await {
        Ok(Some(head)) => redirects_in(&head, reader, proposal),
        Ok(None) => Ok(vec![]),
        Err(_) => Err(ApprovalError::Unread {
            proposal,
            cause: "the record could not be read",
        }),
    }
}

fn redirects_in(
    head: &RecordHead,
    reader: &ObjectReader,
    proposal: Digest,
) -> Result<Vec<Redirect>, ApprovalError> {
    let node = redirect_node(proposal);
    let mut found = Vec::new();
    for output in &head.record().outputs {
        if output.key.node.as_str() != node {
            continue;
        }
        let (_, document) = documented(reader, output, proposal)?;
        let Ok(document) = serde_json::from_slice::<RedirectDocument>(&document) else {
            return Err(ApprovalError::Diverged { proposal });
        };
        let direction = direction_of(proposal, &document.reference);
        let holds = document.schema == REDIRECT_SCHEMA
            && output.key.input == redirect_id(proposal, &document.reference)
            && document.direction == direction.id;
        if !holds {
            return Err(ApprovalError::Diverged { proposal });
        }
        found.push(Redirect {
            reference: document.reference,
            request: document.request,
            direction,
            instruction: Published::of(document.instruction),
        });
    }
    Ok(found)
}

fn definition(
    proposal: &Proposal,
    step_kind: &str,
    schema: &str,
) -> Result<DefinitionDigest, IdentityError> {
    let mut required: Vec<String> = proposal
        .facts
        .iter()
        .map(|fact| fact.source.clone())
        .collect();
    required.sort();
    required.dedup();
    DefinitionDigest::derive(&DefinitionContract {
        step_kind: step_kind.into(),
        input_schema: schema.into(),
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
        RetainError::Settlement(_) => "the attempt envelope could not be settled",
    }
}
