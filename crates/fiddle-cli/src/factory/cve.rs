use std::sync::Arc;

use fiddle_core::{CapabilityId, DeploymentRule, EffectName, WorkKey, JIRA_ISSUE_FILED};
use fiddle_runtime::cve::factory::{
    self as cve, CveEditor, CveRequest, Declined, DeclinedFiling, Mitigate, Repaired, SharedSource,
    SharedWork, LEGACY_REFERENCE, SHARED,
};
use fiddle_runtime::effect::{Executor, ReadRetry, Recurrence};
use fiddle_runtime::factory::agent_profile::TerminalKind;
use fiddle_runtime::factory::artifact::{ArtifactKind, ObjectReader, ResolvedArtifact};
use fiddle_runtime::factory::record::RecordHead;
use fiddle_runtime::factory::registry::Registration;
use fiddle_runtime::factory::runner::{Editor, Ran};
use fiddle_runtime::factory::sources::{FactSource, Facts};
use tokio_util::sync::CancellationToken;

use super::clients::{ClientRefusal, Clients};
use super::{
    built_in, forge_work, strictest, Completed, FactoryError, Gate, Observation, Observing,
    RunPolicy, Untraced,
};

pub const GATE: Gate = Gate {
    capability: cve::MITIGATE,
    root: cve::ORACLE_ROOT,
    validator: cve::validator,
    reviewer: built_in::reviewer,
    tail: cve::tail,
    transport: Clients::protocol,
    profiles: None,
    developer: None,
};

pub const OBSERVING: Observing = Observing {
    capability: cve::MITIGATE,
    sources,
    admit: Some(admit),
    editor: Some(editor),
    reviewer: None,
    completion: Some(completing),
};

const SELECTION_REMEDY: &str = "name an advisory that the scan reports at a grade \
     [orchestration.cve] severities names, or one with a published exploit";

const REFERENCE_REMEDY: &str = "run the CVE route as `cve`, the reference the legacy route \
     files and publishes under";

const PREFIX_REMEDY: &str = "close the shared pull request, or move its head branch under \
     security/";

pub fn registration(clients: &Arc<Clients>) -> Registration {
    let clients = Arc::clone(clients);
    Registration::new(move || {
        let refused = |refusal: ClientRefusal| refusal.to_string();
        let model = clients.model_name().map_err(refused)?;
        clients.repository().map_err(refused)?;
        clients.jira().map_err(refused)?;
        clients.cve().map_err(refused)?;
        Ok(Mitigate::new(model))
    })
}

fn sources(observation: &Observation<'_>) -> Result<Vec<Box<dyn FactSource>>, FactoryError> {
    let reference = observation.reference.as_str();
    if reference != LEGACY_REFERENCE {
        return Err(FactoryError::Ineligible {
            stated: format!(
                "the CVE route works the reference `{LEGACY_REFERENCE}`, and this run names \
                 `{reference}`, under which the legacy filings and branches of the advisory \
                 are not found"
            ),
            remedy: REFERENCE_REMEDY.to_string(),
        });
    }
    let clients = observation.clients;
    let deployment = clients.cve().map_err(FactoryError::ClientUnresolved)?;
    let request: CveRequest =
        serde_json::from_value(observation.input.clone()).map_err(|error| {
            FactoryError::InputUnreadable {
                reason: error.to_string(),
            }
        })?;
    cve::qualify(&request, &deployment.severities).map_err(|refused| FactoryError::Ineligible {
        stated: refused.to_string(),
        remedy: SELECTION_REMEDY.to_string(),
    })?;
    let config = observation.config;
    Ok(vec![Box::new(SharedSource {
        gh: clients.github().map_err(FactoryError::ClientUnresolved)?,
        repo: clients
            .repository()
            .map_err(FactoryError::ClientUnresolved)?
            .to_string(),
        work: WorkKey::derive(&config.project.name, observation.reference)?,
        requirements: observation.input.to_string(),
        repository: observation.repository.map(std::path::Path::to_path_buf),
        approved_base: config
            .factory
            .as_ref()
            .and_then(|factory| factory.acceptance.as_ref())
            .map(|acceptance| acceptance.base.as_str().to_string()),
    })])
}

fn shared(facts: &Facts) -> Result<SharedWork, FactoryError> {
    let observed = facts
        .observed(SHARED)
        .ok_or_else(|| FactoryError::FactsUnavailable {
            reasons: vec![format!("the fact `{SHARED}` was not observed")],
        })?;
    SharedWork::read(&observed.content).map_err(|reason| FactoryError::Unobservable { reason })
}

fn admit(observation: &Observation<'_>, facts: &Facts) -> Result<(), FactoryError> {
    let bound = observation
        .clients
        .cve()
        .map_err(FactoryError::ClientUnresolved)?
        .max_attempts;
    shared(facts)?
        .admitted(bound)
        .map_err(|stated| FactoryError::Ineligible {
            stated,
            remedy: PREFIX_REMEDY.to_string(),
        })
}

fn editor(
    observation: &Observation<'_>,
    facts: &Facts,
) -> Result<Box<dyn Editor + Send>, FactoryError> {
    let shared = shared(facts)?;
    let clients = observation.clients;
    let deployment = clients.cve().map_err(FactoryError::ClientUnresolved)?;
    let gateway = clients.model().map_err(FactoryError::ClientUnresolved)?;
    let repository = observation
        .repository
        .ok_or(FactoryError::RecordUnconfigured)?;
    let git = clients.git().map_err(FactoryError::ClientUnresolved)?;
    let cancel = CancellationToken::new();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| "the fetch of the shared head could not start".to_string())?
                    .block_on(cve::fetched_head(&git, repository, &shared, &cancel))
            })
            .join()
            .unwrap_or_else(|_| Err("the fetch of the shared head did not finish".to_string()))
    })
    .map_err(|reason| FactoryError::FactsUnavailable {
        reasons: vec![reason],
    })?;
    CveEditor::new(deployment.clone(), gateway, shared)
        .map(|editor| Box::new(editor) as Box<dyn Editor + Send>)
        .map_err(|reason| FactoryError::Unobservable { reason })
}

fn declined(repository: &std::path::Path, ran: &Ran) -> Option<Declined> {
    let reader = ObjectReader::new(repository).ok()?;
    ran.outputs
        .iter()
        .filter(|output| output.key.node.as_str() == cve::REPAIR)
        .flat_map(|output| output.artifacts.iter())
        .filter(|artifact| artifact.kind == ArtifactKind::Json)
        .find_map(|artifact| match reader.resolve(artifact) {
            Ok(ResolvedArtifact::Json(value)) => match serde_json::from_value(value) {
                Ok(Repaired::NoChange(declined)) => Some(*declined),
                _ => None,
            },
            _ => None,
        })
}

fn completing<'a>(
    observation: &'a Observation<'a>,
    ran: &'a Ran,
    _head: Option<&'a RecordHead>,
    cancel: &'a CancellationToken,
) -> Completed<'a> {
    Box::pin(async move {
        if ran.terminal != Some(TerminalKind::NoChange) {
            return Ok(None);
        }
        let repository = observation
            .repository
            .ok_or(FactoryError::RecordUnconfigured)?;
        let Some(declined) = declined(repository, ran) else {
            return Ok(None);
        };
        let context = observation
            .clients
            .effects(forge_work(observation.config), cancel)
            .map_err(FactoryError::ClientUnresolved)?;
        let kind = EffectName::shipped(JIRA_ISSUE_FILED);
        let policy = RunPolicy {
            record: DeploymentRule::Deny,
            tail: vec![(kind.clone(), strictest(observation.config, None, &kind))],
        };
        let executor = Executor::new(
            CapabilityId(cve::MITIGATE),
            observation.config.project.name.clone(),
            observation.reference.as_str(),
            &policy,
            &context,
            &Untraced,
            ReadRetry::none(),
        );
        match cve::file_declined(&executor, &context, &declined).await {
            Ok(()) => Ok(None),
            Err(refused) => {
                let reason = format!("the declined advisory was not filed: {refused}");
                Err(match refused {
                    DeclinedFiling::Refused(_) => FactoryError::TailAwaiting { reason },
                    DeclinedFiling::Unread(_) => FactoryError::TailIncomplete { reason },
                    DeclinedFiling::Unbuilt(_) => FactoryError::Failed { reason },
                    DeclinedFiling::Effect(error) => match error.recurrence() {
                        Recurrence::Correctable => FactoryError::TailIncomplete { reason },
                        Recurrence::Awaiting => FactoryError::TailAwaiting { reason },
                        Recurrence::Permanent => FactoryError::Failed { reason },
                    },
                })
            }
        }
    })
}
