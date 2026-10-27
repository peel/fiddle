use std::sync::Arc;

use fiddle_core::InvocationScheme;
use fiddle_runtime::factory::evaluation::{
    Judgment, ReviewRequest, ReviewUnavailable, SemanticReviewer,
};
use fiddle_runtime::factory::registry::Registration;
use fiddle_runtime::factory::runner::Editor;
use fiddle_runtime::factory::sources::{FactSource, Facts, JiraIssue};
use fiddle_runtime::gateway::Gateway;
use fiddle_runtime::jira::ConfiguredNames;
use fiddle_runtime::toil::factory::{
    refused, tail, validator, AmbiguityGate, Planned, Ticket, Toil, ToilEditor, ToilReviewer,
    ORACLE_ROOT, REACHING, TICKET, TOIL,
};
use fiddle_runtime::toil::{branch, pull_request_title, Refusal, ReviewBounds};

use super::clients::{ClientRefusal, Clients};
use super::{FactoryError, Gate, Observation, Observing};
use crate::config;

pub const GATE: Gate = Gate {
    capability: TOIL,
    root: ORACLE_ROOT,
    validator,
    reviewer: unrouted,
    tail,
    transport: Clients::protocol,
    profiles: None,
    developer: None,
};

pub const OBSERVING: Observing = Observing {
    capability: TOIL,
    sources,
    admit: Some(admit),
    editor: Some(editor),
    reviewer: Some(reviewer),
    completion: None,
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
    let key = &ticket.facts.id;
    Ok(Planned {
        repo: github.repo.to_string(),
        head_owner: github.repo.owner.clone(),
        branch: branch(&github.branch_prefix, key),
        base: github.base.clone(),
        title: pull_request_title(key, Some(&ticket.facts.summary)),
        draft: true,
        reaching: REACHING.to_string(),
    })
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
    Ok(Box::new(ToilEditor::new(
        gateway.model,
        ticket,
        config::toil_bounds(observation.config).scope,
        gate,
        planned,
    )))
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
    Ok(Box::new(ToilReviewer::new(
        gateway.model,
        ticket(observation, facts)?,
        repository.to_path_buf(),
        git,
    )))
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
