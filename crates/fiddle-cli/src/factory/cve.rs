use std::sync::Arc;

use fiddle_core::{DefinitionDigest, WorkKey};
use fiddle_runtime::cve::factory::{
    self as cve, CveEditor, CveRequest, Mitigate, SharedSource, SharedWork, LEGACY_REFERENCE,
    SHARED,
};
use fiddle_runtime::factory::registry::Registration;
use fiddle_runtime::factory::runner::{Editor, TailStep};
use fiddle_runtime::factory::sources::{FactSource, Facts};
use tokio_util::sync::CancellationToken;

use super::clients::{ClientRefusal, Clients};
use super::{built_in, Approved, FactoryError, Gate, Observation, Observing};

pub const GATE: Gate = Gate {
    subject: Some(cve::subject_of),
    capability: cve::MITIGATE,
    root: cve::ORACLE_ROOT,
    validator: cve::validator,
    reviewer: built_in::reviewer,
    tail: cve::tail,
    transport: Clients::protocol,
    profiles: Some(pilot_approved),
    developer: None,
};

fn pilot_approved(acceptance: DefinitionDigest) -> Approved {
    let (approval, profiles) = cve::pilot_profiles(acceptance);
    Approved { approval, profiles }
}

pub const OBSERVING: Observing = Observing {
    capability: cve::MITIGATE,
    sources,
    admit: Some(admit),
    refused: None,
    editor: Some(editor),
    reviewer: None,
    rejected: Some(rejected),
    no_change: Some(no_change),
    needs_input: Some(needs_input),
    completion: None,
    requests: Some(advisories),
};

const ADVISORY_SYSTEM: &str = "advisory";

fn advisories(input: &serde_json::Value) -> Result<Vec<String>, String> {
    let request = serde_json::from_value::<CveRequest>(input.clone())
        .map_err(|error| format!("the input is not a CVE request: {error}"))?;
    let mut requests: Vec<String> = Vec::new();
    for advisory in request.named().map_err(|refused| refused.to_string())? {
        let request = format!("{ADVISORY_SYSTEM}:{advisory}");
        if !requests.contains(&request) {
            requests.push(request);
        }
    }
    Ok(requests)
}

const SELECTION_REMEDY: &str = "name an advisory that the scan reports at a grade \
     [orchestration.cve] severities names, or one with a published exploit";

const REFERENCE_REMEDY: &str = "run the CVE route as `cve`, the reference the legacy route \
     files and publishes under";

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

pub(super) fn worked_reference(reference: &str) -> Result<(), FactoryError> {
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
    Ok(())
}

fn sources(observation: &Observation<'_>) -> Result<Vec<Box<dyn FactSource>>, FactoryError> {
    worked_reference(&observation.reference.as_str())?;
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
        account: clients
            .account()
            .map_err(FactoryError::ClientUnresolved)?
            .map(str::to_string),
        attempt_bound: deployment.max_attempts,
        repo: clients
            .repository()
            .map_err(FactoryError::ClientUnresolved)?
            .to_string(),
        work: WorkKey::derive(&config.project.name, observation.reference)?,
        requirements: observation.input.to_string(),
        record: config
            .factory
            .as_ref()
            .and_then(|factory| factory.record.as_ref().map(|record| (factory, record)))
            .map(|(factory, record)| {
                Ok::<_, FactoryError>(cve::SharedRecord {
                    repository: record.repository.clone(),
                    remote: record.remote.clone(),
                    namespace: factory.record_prefix.clone(),
                    git: super::record_git(&record.remote, clients)?,
                })
            })
            .transpose()?,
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

fn rejected(facts: &Facts) -> Result<Vec<TailStep<'static>>, FactoryError> {
    Ok(cve::rejected_tail(&shared(facts)?))
}

fn no_change(facts: &Facts) -> Result<Vec<TailStep<'static>>, FactoryError> {
    Ok(cve::declined_tail(&shared(facts)?))
}

fn needs_input(facts: &Facts) -> Result<Vec<TailStep<'static>>, FactoryError> {
    Ok(cve::needs_input_tail(&shared(facts)?))
}

fn admit(observation: &Observation<'_>, facts: &Facts) -> Result<(), FactoryError> {
    let bound = observation
        .clients
        .cve()
        .map_err(FactoryError::ClientUnresolved)?
        .max_attempts;
    shared(facts)?
        .admitted(bound)
        .map_err(|refused| FactoryError::Unadmitted {
            stated: refused.stated,
            remedy: refused.remedy.to_string(),
            kind: refused.kind,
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
        .map(|editor| editor.recording(clients.transcripts().cloned()))
        .map(|editor| Box::new(editor) as Box<dyn Editor + Send>)
        .map_err(|reason| FactoryError::Unobservable { reason })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cve_run_names_each_advisory_it_was_asked_and_refuses_an_input_it_cannot_name_by_its_cause()
    {
        assert_eq!(
            advisories(&serde_json::json!({"scan": {}, "advisory": "CVE-2026-1111"})),
            Ok(vec!["advisory:CVE-2026-1111".to_string()])
        );
        assert_eq!(
            advisories(
                &serde_json::json!({"scan": {}, "advisories": ["GHSA-2222-3333-4444", "CVE-2026-1111"]})
            ),
            Ok(vec![
                "advisory:GHSA-2222-3333-4444".to_string(),
                "advisory:CVE-2026-1111".to_string()
            ])
        );
        assert_eq!(
            advisories(
                &serde_json::json!({"scan": {}, "advisories": ["CVE-2026-1111", "GHSA-2222-3333-4444", "CVE-2026-1111"]})
            ),
            Ok(vec![
                "advisory:CVE-2026-1111".to_string(),
                "advisory:GHSA-2222-3333-4444".to_string()
            ]),
            "a repeated advisory is one request"
        );
        let unread = advisories(&serde_json::json!({"advisory": "CVE-2026-1111"})).unwrap_err();
        assert!(
            unread.starts_with("the input is not a CVE request: ") && unread.contains("scan"),
            "{unread}"
        );
        assert_eq!(
            advisories(&serde_json::json!({"scan": {}})),
            Err("the input names `advisory` or `advisories`, exactly one of the two".to_string())
        );
    }
}
