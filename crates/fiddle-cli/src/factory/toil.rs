use std::sync::Arc;

use fiddle_core::InvocationScheme;
use fiddle_runtime::factory::evaluation::{
    Judgment, ReviewRequest, ReviewUnavailable, SemanticReviewer,
};
use fiddle_runtime::factory::registry::Registration;
use fiddle_runtime::factory::runner::Editor;
use fiddle_runtime::factory::sources::{FactSource, Facts, JiraIssue};
use fiddle_runtime::jira::ConfiguredNames;
use fiddle_runtime::toil::factory::{
    tail, validator, Ticket, Toil, ToilEditor, ToilReviewer, ORACLE_ROOT, TICKET, TOIL,
};
use fiddle_runtime::toil::Refusal;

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
        stated: format!(
            "`{}` is not work this build takes on. The rule that failed: {}. What the gate \
             found: {}",
            refusal.work_item, refusal.failed_rule, refusal.found
        ),
        remedy: refusal.remedy.clone(),
    }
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
    Ok(Box::new(ToilEditor::new(
        gateway.model,
        ticket(observation, facts)?,
        config::toil_bounds(observation.config).scope,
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
    Ok(Box::new(ToilReviewer::new(
        gateway.model,
        ticket(observation, facts)?,
        repository.to_path_buf(),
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
