use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fiddle_runtime::cve::factory::{pilot_profiles, validator};
use fiddle_runtime::factory::agent_profile::{AgentProfile, Profiles};
use fiddle_runtime::factory::comparison::{Manifest, OperatorBudget, Pilot, TrialKey, TrialReport};
use fiddle_runtime::factory::lease::Clock;
use fiddle_runtime::factory::pilot::CorpusFile;
use fiddle_runtime::factory::trial::{
    pilot_migration, run, Arena, Stopped, SystemClock, TrialError,
};
use fiddle_runtime::gateway::Thinking;
use tokio_util::sync::CancellationToken;

use super::clients::Clients;
use super::{built_in, FactoryError};
use crate::config::Config;

const CAPABILITY: &str = "cve_mitigate";
const VARIABLES: [&str; 3] = [
    "FIDDLE_PILOT_MAX_CALLS",
    "FIDDLE_PILOT_MAX_TOKENS",
    "FIDDLE_PILOT_MAX_COST_MICROS",
];
const ACCEPTANCE_TIMEOUT: Duration = Duration::from_secs(600);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

fn refused(reason: impl Into<String>) -> FactoryError {
    FactoryError::PilotRefused {
        reason: reason.into(),
    }
}

fn operator_total() -> Result<OperatorBudget, FactoryError> {
    let mut values = [0u64; 3];
    for (value, variable) in values.iter_mut().zip(VARIABLES) {
        let text = std::env::var(variable).map_err(|_| {
            refused(format!(
                "{variable} is not set: the operator must set the approved pilot total"
            ))
        })?;
        *value = text
            .parse::<u64>()
            .ok()
            .filter(|number| *number > 0)
            .ok_or_else(|| refused(format!("{variable} is not a positive whole number")))?;
    }
    Ok(OperatorBudget {
        max_calls: values[0],
        max_processed_tokens: values[1],
        max_cost_micros: values[2],
    })
}

pub async fn pilot(
    config: &Config,
    manifest_path: &Path,
    evidence: &Path,
    root: &Path,
    capture: bool,
    cancel: &CancellationToken,
) -> Result<String, FactoryError> {
    let approved = operator_total()?;
    let bytes = std::fs::read(manifest_path)
        .map_err(|error| refused(format!("the manifest cannot be read: {}", error.kind())))?;
    let manifest = Manifest::parse(&bytes).map_err(|error| refused(error.to_string()))?;
    let acceptance = validator()
        .digest()
        .map_err(|error| refused(error.to_string()))?;
    let (approval, profiles) = pilot_profiles(acceptance);
    let registry = Profiles::register(&approval, AgentProfile::current(acceptance), profiles)
        .map_err(|error| refused(error.to_string()))?;
    if let Some(other) = manifest
        .cases
        .iter()
        .find(|case| case.capability != CAPABILITY)
    {
        return Err(refused(format!(
            "the pilot runs only {CAPABILITY} locally, and the case `{}` names `{}`",
            other.name, other.capability
        )));
    }
    let registries = BTreeMap::from([(CAPABILITY.to_string(), registry)]);
    let pilot =
        Pilot::validate(manifest, &registries).map_err(|error| refused(error.to_string()))?;
    pilot
        .launch(&approved, SystemClock.now_ms())
        .map_err(|error| refused(error.to_string()))?;
    let empty = std::fs::read_dir(evidence)
        .map_err(|error| {
            refused(format!(
                "the evidence directory cannot be read: {}",
                error.kind()
            ))
        })?
        .next()
        .is_none();
    if !empty {
        return Err(refused(
            "the evidence directory is not empty; one directory holds one pilot",
        ));
    }
    let factory = config.factory.as_ref().ok_or_else(|| {
        refused(
            "the document names no [factory] table, so the pilot has no provider contract; \
             add [factory] with [factory.provider]",
        )
    })?;
    let provider = factory.provider.as_ref().ok_or_else(|| {
        refused("the document names no [factory.provider], so no request can be bounded")
    })?;
    let clients = Arc::new(Clients::configured(config));
    let transport = clients.protocol().unwrap_or_default();
    for model in &pilot.manifest().models {
        if transport != model.protocol {
            return Err(refused(format!(
                "[agent] speaks {}, and the manifest runs `{}` on {}; set protocol = \"{}\" in \
                 [agent]",
                transport.name(),
                model.model,
                model.protocol.name(),
                model.protocol.name()
            )));
        }
    }
    if transport != provider.protocol {
        return Err(refused(format!(
            "[agent] speaks {}, and [factory.provider] declares {}; set the same protocol = \
             \"{}\" in both",
            transport.name(),
            provider.protocol.name(),
            transport.name()
        )));
    }
    let named = clients
        .model_name()
        .map_err(|error| refused(error.to_string()))?
        .to_string();
    if let Some(model) = pilot
        .manifest()
        .models
        .iter()
        .find(|model| model.model != named)
    {
        return Err(refused(format!(
            "the manifest runs `{}`, and [agent] names `{named}`",
            model.model
        )));
    }
    if clients
        .thinking()
        .is_some_and(|thinking| thinking != Thinking::Default)
    {
        return Err(refused(
            "the pilot sends no thinking setting, and [agent] names one; remove `thinking` from \
             [agent]",
        ));
    }
    let captures = evidence.join("capture");
    let super::clients::Captured {
        model,
        capture: captured,
        costs,
    } = clients
        .captured(capture.then_some(captures.as_path()))
        .map_err(|error| refused(error.to_string()))?;
    let corpus_path = manifest_path
        .parent()
        .unwrap_or(Path::new("."))
        .join(&pilot.manifest().corpus_file);
    let corpus = CorpusFile::read(&corpus_path).map_err(|error| refused(error.to_string()))?;
    let guides = guides_of(&corpus, root)?;
    let max_tokens = built_in::output_limit(clients.agent_max_tokens()).map_err(refused)?;
    let reviewer = built_in::reviewer_over(
        model.clone(),
        usize::try_from(factory.context.max_result_bytes).unwrap_or(usize::MAX),
        max_tokens,
    );
    let work = evidence.join("work");
    let trials = evidence.join("trials");
    for dir in [&work, &trials] {
        std::fs::create_dir_all(dir).map_err(|error| {
            refused(format!(
                "the evidence directory is not writable: {}",
                error.kind()
            ))
        })?;
    }
    let kept = |report: &TrialReport| {
        let bytes = pilot.record(report).map_err(|error| error.to_string())?;
        std::fs::write(trials.join(file_of(report)), bytes)
            .map_err(|error| format!("the evidence directory is not writable: {}", error.kind()))
    };
    let ran = run(
        Arena {
            pilot: &pilot,
            root,
            corpus: &corpus,
            guides: &guides,
            validator: &validator(),
            models: |key: &TrialKey| {
                if let Some(captured) = &captured {
                    captured.label(&format!("{}-{}-{}", key.arm.as_str(), key.case, key.trial));
                }
                model.clone()
            },
            migration: &pilot_migration,
            reviewer: reviewer.as_ref(),
            record: &kept,
            reported: &|| costs.drain(),
            reported_so_far: {
                let costs = costs.clone();
                Arc::new(move || costs.total())
            },
            request_timeout: REQUEST_TIMEOUT,
            transport,
            contract: provider.contract,
            dir: &work,
            clock: Arc::new(SystemClock),
            cancel: cancel.clone(),
            acceptance_timeout: ACCEPTANCE_TIMEOUT,
        },
        &approved,
    )
    .await
    .map_err(|error| match error {
        TrialError::Ledger(_) | TrialError::Record(_) | TrialError::Unprofiled { .. } => {
            FactoryError::PilotStopped {
                reason: format!(
                    "{error}\nEVIDENCE: every trial that ended before it is kept under {}",
                    trials.display()
                ),
            }
        }
        other => refused(other.to_string()),
    })?;
    let mut lines = vec![
        format!(
            "PILOT {}: launched {} of {} planned trials",
            pilot.manifest().pilot,
            ran.reports.len(),
            ran.planned
        ),
        format!(
            "SPENT: {} calls, {} processed tokens, {} micros charged to the pilot account, each \
             trial at the larger of its estimate and its reported cost",
            ran.spent.calls, ran.spent.processed_tokens, ran.spent.cost_micros
        ),
        estimated_line(&ran.reports),
        reported_line(&ran.reports),
        format!("EVIDENCE: {}", trials.display()),
        "PROMOTION: none; the production profile stays current".to_string(),
    ];
    match &ran.stopped {
        Some(stopped) => {
            lines.push(format!("STOPPED: {}", stopped_text(stopped)));
            Err(FactoryError::PilotStopped {
                reason: lines.join("\n"),
            })
        }
        None => {
            let comparison = pilot
                .compare(&ran.reports)
                .map_err(|error| refused(error.to_string()))?;
            let summary = serde_json::to_vec_pretty(comparison.summary())
                .map_err(|error| refused(error.to_string()))?;
            let path = evidence.join("comparison.json");
            write(&path, &Ok::<_, String>(summary))?;
            lines.push(format!("COMPARISON: {}", path.display()));
            Ok(lines.join("\n"))
        }
    }
}

fn estimated_line(reports: &[TrialReport]) -> String {
    let estimated = reports.iter().fold(0u64, |total, report| {
        total.saturating_add(report.statement.charged.cost_micros)
    });
    format!(
        "ESTIMATED: {estimated} micros at the pinned rates, over {} trials",
        reports.len()
    )
}

fn reported_line(reports: &[TrialReport]) -> String {
    let charges = reports
        .iter()
        .filter_map(|report| report.reported_charges)
        .fold(
            (0u64, 0u64, 0u64),
            |(micros, reported, requests), charges| {
                (
                    micros.saturating_add(charges.micros),
                    reported + charges.reported,
                    requests + charges.requests,
                )
            },
        );
    format!(
        "REPORTED: {} micros from the provider's x-litellm-response-cost, on {} of {} requests",
        charges.0, charges.1, charges.2
    )
}

fn guides_of(corpus: &CorpusFile, root: &Path) -> Result<PathBuf, FactoryError> {
    let repositories: Vec<&str> = corpus
        .cases
        .iter()
        .filter_map(|entry| entry.provenance.as_ref())
        .map(|provenance| provenance.repository.as_str())
        .collect();
    match repositories.split_first() {
        Some((first, rest)) if rest.iter().all(|other| other == first) => {
            Ok(root.join(first).join("guides"))
        }
        _ => Err(refused(
            "the corpus file names no single fixture repository, so the pilot has no guide \
             directory",
        )),
    }
}

fn file_of(report: &TrialReport) -> String {
    format!(
        "{}-{}-{}.json",
        report.arm.as_str(),
        report.case,
        report.trial
    )
}

fn write(path: &Path, bytes: &Result<Vec<u8>, impl std::fmt::Display>) -> Result<(), FactoryError> {
    let bytes = bytes
        .as_ref()
        .map_err(|error| refused(format!("a trial report does not encode: {error}")))?;
    std::fs::write(path, bytes).map_err(|error| {
        refused(format!(
            "the evidence directory is not writable: {}",
            error.kind()
        ))
    })
}

fn stopped_text(stopped: &Stopped) -> String {
    match stopped {
        Stopped::Admission { trial, refusal } => format!(
            "admission refused trial {} of the {} arm on `{}`: {refusal}",
            trial.trial, trial.arm, trial.case
        ),
        Stopped::Overrun { trial, excess } => format!(
            "trial {} of the {} arm on `{}` overran its hold by {} calls, {} tokens and {} \
             micros",
            trial.trial,
            trial.arm,
            trial.case,
            excess.calls,
            excess.processed_tokens,
            excess.cost_micros
        ),
        Stopped::Faulted { trial, fault } => format!(
            "trial {} of the {} arm on `{}` stopped on a fault outside its profile, so no \
             later trial was launched: {fault}",
            trial.trial, trial.arm, trial.case
        ),
        Stopped::Cancelled { trial } => format!(
            "cancelled before trial {} of the {} arm on `{}`",
            trial.trial, trial.arm, trial.case
        ),
    }
}
