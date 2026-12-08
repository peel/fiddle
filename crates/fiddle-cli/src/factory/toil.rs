use std::path::{Path, PathBuf};
use std::sync::Arc;

use fiddle_core::{InvocationRef, InvocationScheme, ProposedEffect, JIRA_ISSUE_TRANSITIONED};
use fiddle_runtime::capability::workflow::{Step, Workflow, WorkflowFile};
use fiddle_runtime::effect::{
    EffectContext, EffectError, EffectReceipt, Executor, IntegrationOperation,
};
use fiddle_runtime::factory::evaluation::{
    Judgment, ReviewRequest, ReviewUnavailable, SemanticReviewer,
};
use fiddle_runtime::factory::publication::{noted_already, CheckReads, Noting, TrackerNote};
use fiddle_runtime::factory::registry::Registration;
use fiddle_runtime::factory::runner::Editor;
use fiddle_runtime::factory::sources::{FactSource, Facts, JiraIssue};
use fiddle_runtime::gateway::Gateway;
use fiddle_runtime::jira::{AddComment, ConfiguredNames, JiraError, JiraHttp, MarkedComment};
use fiddle_runtime::toil::factory::{
    checked_tail, refused, rejected, validator, AmbiguityGate, Planned, Ticket, Toil, ToilEditor,
    ToilReviewer, ORACLE_ROOT, TICKET, TOIL,
};
use fiddle_runtime::toil::{branch, pull_request_title, Refusal, ReviewBounds};
use fiddle_runtime::AttemptTrace;

use super::clients::{ClientRefusal, Clients};
use super::{FactoryError, Gate, Observation, Observing, Told};
use crate::config;
use crate::render::{opened_by_fiddle, refusal_note};

mod ticket_gate;

const WORKFLOWS_DIR: &str = "workflows";

const TOIL_DOCUMENT: &str = "toil.toml";

pub const GATE: Gate = Gate {
    subject: None,
    capability: TOIL,
    root: ORACLE_ROOT,
    validator,
    reviewer: unrouted,
    tail: checked_tail,
    transport: Clients::protocol,
    profiles: None,
    developer: None,
};

pub const OBSERVING: Observing = Observing {
    capability: TOIL,
    sources,
    admit: Some(admit),
    refused: Some(told_refusal),
    editor: Some(editor),
    reviewer: Some(reviewer),
    rejected: Some(|_| Ok(rejected())),
    no_change: None,
    needs_input: None,
    completion: None,
    gate: Some(ticket_gate::gate),
};

pub fn registrations(clients: &Arc<Clients>) -> Vec<Registration> {
    let clients = Arc::clone(clients);
    vec![Registration::new(move || {
        let refused = |refusal: ClientRefusal| refusal.to_string();
        clients.repository().map_err(refused)?;
        clients.git().map_err(refused)?;
        clients.jira().map_err(refused)?;
        clients.model_name().map(Toil::new).map_err(refused)
    })]
}

fn unobservable(reason: String) -> FactoryError {
    FactoryError::Unobservable { reason }
}

fn sources(observation: &Observation<'_>) -> Result<Vec<Box<dyn FactSource>>, FactoryError> {
    let reference = observation.reference;
    if reference.scheme() != InvocationScheme::Jira {
        return Err(unobservable(format!(
            "the toil capability works a Jira ticket, and `{}` names none",
            reference.as_str()
        )));
    }
    let config = observation.config;
    let jira = config
        .jira
        .as_ref()
        .ok_or_else(|| unobservable("the document names no [jira] table".to_string()))?;
    let http = observation
        .clients
        .jira()
        .map_err(FactoryError::ClientUnresolved)?;
    let names = ConfiguredNames::new(
        jira.workflow.ready.clone(),
        jira.workflow.in_progress.clone(),
        jira.workflow.in_review.clone(),
        jira.workflow.blocked.clone(),
        jira.workflow.done.clone(),
    );
    Ok(vec![Box::new(
        JiraIssue::new(TICKET, http, names, &jira.site, reference.value())
            .directed_by(config::deciders(config)),
    )])
}

fn ticket(observation: &Observation<'_>, facts: &Facts) -> Result<Ticket, FactoryError> {
    let observed = facts
        .observed(TICKET)
        .ok_or_else(|| FactoryError::FactsUnavailable {
            reasons: vec![format!("the fact `{TICKET}` was not observed")],
        })?;
    let config = observation.config;
    let repository = config.github.as_ref().map(|github| github.repo.to_string());
    Ticket::read(
        &observed.content,
        &observed.binding.revision,
        repository.as_deref(),
        &config::deciders(config),
    )
    .map_err(unobservable)
}

fn ineligible(refusal: &Refusal) -> FactoryError {
    FactoryError::Ineligible {
        stated: refused(refusal),
        remedy: refusal.remedy.clone(),
    }
}

fn planned(observation: &Observation<'_>, ticket: &Ticket) -> Result<Planned, FactoryError> {
    let config = observation.config;
    let github = config.github.as_ref().ok_or_else(|| {
        unobservable(
            "the toil capability publishes to a forge, and the document names no [github] table"
                .to_string(),
        )
    })?;
    let (document, workflow) = toil_document(observation.path).map_err(unobservable)?;
    let reaching = workflow
        .steps()
        .iter()
        .find_map(|step| match step {
            Step::Effect { name, reaching } if name.as_str() == JIRA_ISSUE_TRANSITIONED => {
                reaching.clone()
            }
            _ => None,
        })
        .ok_or_else(|| {
            unobservable(format!(
                "the toil document names no `reaching` status for `{JIRA_ISSUE_TRANSITIONED}`"
            ))
        })?;
    let key = &ticket.facts.id;
    Ok(Planned {
        repo: github.repo.to_string(),
        head_owner: github.repo.owner.clone(),
        branch: branch(&github.branch_prefix, key),
        base: github.base.clone(),
        title: pull_request_title(key, Some(&ticket.facts.summary)),
        body: opened_by_fiddle(observation.reference, &config.project.name, &document),
        draft: true,
        reaching,
        check_workflow: github.workflow.clone(),
        check_reads: Some(check_reads(&github.read_retry)),
    })
}

fn check_reads(retry: &config::ReadRetryTable) -> CheckReads {
    let millis =
        |duration: std::time::Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    CheckReads {
        attempts: retry.attempts,
        initial_ms: millis(retry.initial.as_duration()),
        max_ms: millis(retry.max.as_duration()),
    }
}

fn ambiguity_gate(
    observation: &Observation<'_>,
    gateway: &Gateway,
) -> Result<AmbiguityGate, FactoryError> {
    let config = observation.config;
    let agent = config
        .agent
        .as_ref()
        .ok_or_else(|| unobservable("the document names no [agent] table".to_string()))?;
    Ok(AmbiguityGate {
        eligibility: config::toil_bounds(config).eligibility,
        bounds: ReviewBounds {
            max_tokens: agent.max_tokens,
            deadline: agent.deadline.as_duration(),
        },
        redaction: gateway.redaction.clone(),
        noted: refusal_note,
        recorder: gateway.recorder.clone(),
    })
}

fn toil_document(config_path: &Path) -> Result<(PathBuf, Workflow), String> {
    let document = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(WORKFLOWS_DIR)
        .join(TOIL_DOCUMENT);
    let unusable = |reason: String| format!("the toil document is unusable: {reason}");
    let text = std::fs::read_to_string(&document).map_err(|error| unusable(error.to_string()))?;
    let file: WorkflowFile = toml::from_str(&text).map_err(|error| unusable(error.to_string()))?;
    let workflow = Workflow::try_from(file).map_err(|error| unusable(error.to_string()))?;
    Ok((document, workflow))
}

#[derive(Debug, thiserror::Error)]
pub enum RefusalUnpublished {
    #[error("{0}")]
    Tracker(#[from] JiraError),

    #[error("{0}")]
    Effect(#[from] EffectError),
}

pub async fn publish_refusal(
    executor: &Executor<'_>,
    project: &str,
    reference: &InvocationRef,
    refusal: &Refusal,
    revision: Option<&str>,
) -> Result<EffectReceipt<MarkedComment>, RefusalUnpublished> {
    let revision = revision.ok_or_else(|| {
        JiraError::Malformed(format!(
            "the read of `{}` carried no revision, and this comment's identity is built from \
             one, so the refusal reached no ticket",
            refusal.work_item
        ))
    })?;
    let comment = AddComment::new(
        refusal.work_item.clone(),
        revision,
        refusal_note(refusal),
        project,
        &reference.as_str(),
    )?;
    let proposed = ProposedEffect {
        capability: executor.capability(),
        kind: comment.kind(),
        target: comment.target(),
        payload: comment.payload(),
    };
    Ok(executor.execute(proposed, comment).await?)
}

fn tracker(jira: Result<JiraHttp, ClientRefusal>, work_item: &str) -> Result<JiraHttp, String> {
    jira.map_err(|_| crate::render::refusal_unpublished(work_item, &JiraError::Unconfigured))
}

fn told_refusal<'a>(observation: &'a Observation<'a>, facts: &'a Facts) -> Told<'a> {
    Box::pin(async move {
        let config = observation.config;
        let Ok(ticket) = ticket(observation, facts) else {
            return;
        };
        let Err(refusal) = ticket.qualified(&config::toil_bounds(config).eligibility) else {
            return;
        };
        let jira = match tracker(observation.clients.jira(), &refusal.work_item) {
            Ok(jira) => jira,
            Err(unpublished) => {
                eprintln!("{unpublished}");
                return;
            }
        };
        let cancel = observation.cancel;
        let noting = TrackerNote {
            key: refusal.work_item.clone(),
            updated: ticket.facts.revision.clone().unwrap_or_default(),
            text: refusal_note(&refusal),
        };
        let invocation = observation.reference.as_str();
        let identity = Noting {
            note: &noting,
            project: &config.project.name,
            invocation_ref: &invocation,
        };
        match noted_already(&jira, &identity, cancel).await {
            Ok(false) => {}
            Ok(true) => return,
            Err(fault) => {
                eprintln!(
                    "{}",
                    crate::render::refusal_unpublished(&refusal.work_item, &fault)
                );
                return;
            }
        }
        let work = observation
            .path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let context = EffectContext::tracking(jira, work, cancel.clone());
        let trace = AttemptTrace::new();
        let unforged = config::PolicyTable::default();
        let untimed = config::ReadRetryTable::default();
        let (policy, read_retry) = match config.github.as_ref() {
            Some(github) => (&github.policy, github.read_retry.as_read_retry()),
            None => (&unforged, untimed.as_read_retry()),
        };
        let executor = Executor::new(
            fiddle_core::TOIL,
            config.project.name.clone(),
            observation.reference.as_str(),
            policy,
            &context,
            &trace,
            read_retry,
        );
        let told = publish_refusal(
            &executor,
            &config.project.name,
            observation.reference,
            &refusal,
            ticket.facts.revision.as_deref(),
        )
        .await;
        match told {
            Ok(receipt) => eprintln!(
                "{}",
                crate::render::refusal_published(
                    &refusal.work_item,
                    &receipt.effect_id.0,
                    receipt.external_ref.as_deref(),
                )
            ),
            Err(reason) => eprintln!(
                "{}",
                crate::render::refusal_unpublished(&refusal.work_item, &reason)
            ),
        }
    })
}

fn admit(observation: &Observation<'_>, facts: &Facts) -> Result<(), FactoryError> {
    ticket(observation, facts)?
        .qualified(&config::toil_bounds(observation.config).eligibility)
        .map_err(|refusal| ineligible(&refusal))
}

fn editor(
    observation: &Observation<'_>,
    facts: &Facts,
) -> Result<Box<dyn Editor + Send>, FactoryError> {
    let gateway = observation
        .clients
        .model()
        .map_err(FactoryError::ClientUnresolved)?;
    let ticket = ticket(observation, facts)?;
    let planned = planned(observation, &ticket)?;
    let gate = ambiguity_gate(observation, &gateway)?;
    Ok(Box::new(
        ToilEditor::new(
            gateway.model,
            ticket,
            config::toil_bounds(observation.config).scope,
            gate,
            planned,
        )
        .recorded(gateway.recorder),
    ))
}

fn reviewer(
    observation: &Observation<'_>,
    facts: &Facts,
) -> Result<Box<dyn SemanticReviewer + Send>, FactoryError> {
    let gateway = observation
        .clients
        .model()
        .map_err(FactoryError::ClientUnresolved)?;
    let repository = observation
        .repository
        .ok_or(FactoryError::RecordUnconfigured)?;
    let git = observation
        .clients
        .git()
        .map_err(FactoryError::ClientUnresolved)?;
    Ok(Box::new(
        ToilReviewer::new(
            gateway.model,
            ticket(observation, facts)?,
            repository.to_path_buf(),
            git,
            observation.cancel.clone(),
        )
        .recorded(gateway.recorder),
    ))
}

struct Unrouted;

#[async_trait::async_trait]
impl SemanticReviewer for Unrouted {
    async fn review(&self, _request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        Err(ReviewUnavailable(
            "the toil review reads its ticket and its candidate through the observed route, \
             and this run took no such route"
                .to_string(),
        ))
    }
}

fn unrouted(_clients: &Arc<Clients>) -> Box<dyn SemanticReviewer + Send> {
    Box::new(Unrouted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_with_no_tracker_prints_the_legacy_diagnostic() {
        let missing = tracker(
            Err(ClientRefusal::Unconfigured { table: "[jira]" }),
            "ISP-42",
        );
        assert_eq!(
            missing.err(),
            Some(crate::render::refusal_unpublished(
                "ISP-42",
                &JiraError::Unconfigured
            ))
        );
    }
}
