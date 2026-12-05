use std::path::{Path, PathBuf};

use fiddle_core::{InvocationRef, Published, RunOutcome};
use fiddle_runtime::cve::factory::{filed_advisories, filed_advisory, Unadmission, MITIGATE};
use fiddle_runtime::cve::sweep::{concluded, questioned, selected, settled, Ended, Sweep, SWEEP};
use fiddle_runtime::cve::verdict::CompleteFindings;
use fiddle_runtime::factory::agent_profile::TerminalKind;
use fiddle_runtime::factory::runner::Stage;
use fiddle_runtime::{ScanReport, Scanner, Wizcli};
use tokio_util::sync::CancellationToken;

use super::clients::Clients;
use super::{run_logged, Application, FactoryError, RunLog, RunReport};
use crate::config::Config;
use crate::exit::Exit;
use fiddle_runtime::agent::transcript::Transcripts;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SweepInput {
    scan: Option<PathBuf>,
}

pub struct SweepReport {
    pub sweep: Sweep,
    pub deferred: usize,
    pub terminal: Option<TerminalKind>,
    pub ran: Option<RunOutcome>,
    pub refused: bool,
    pub written: Vec<PathBuf>,
}

fn unusable(reason: String) -> FactoryError {
    FactoryError::SweepUnusable { reason }
}

fn read_scan(file: &Path) -> Result<ScanReport, FactoryError> {
    let bytes = std::fs::read(file).map_err(|error| {
        unusable(format!(
            "{} cannot be read: {}",
            file.display(),
            error.kind()
        ))
    })?;
    let document = serde_json::from_slice(&bytes)
        .map_err(|_| unusable(format!("{} is not one JSON document", file.display())))?;
    Ok(ScanReport {
        document,
        scanner_version: String::new(),
        image_digest: String::new(),
    })
}

fn receipts(effects: &[Stage], output: Option<&serde_json::Value>) -> Vec<(String, String)> {
    let filed = output.map(filed_advisories).unwrap_or_default();
    effects
        .iter()
        .filter_map(|stage| {
            let segment = stage.node.as_str().rsplit('/').next()?;
            let cve = filed.get(filed_advisory(segment)?)?.clone();
            let receipt = stage
                .claim
                .as_ref()
                .and_then(|claim| claim.receipt.clone())
                .or_else(|| stage.held.clone())?;
            Some((cve, receipt))
        })
        .collect()
}

struct Ran {
    refused: bool,
    outcome: RunOutcome,
    terminal: Option<TerminalKind>,
    output: Option<serde_json::Value>,
    unadmitted: Option<Unadmission>,
    receipts: Vec<(String, String)>,
    note: String,
}

fn reported(report: RunReport) -> Ran {
    Ran {
        refused: false,
        outcome: report.outcome(),
        terminal: report.terminal,
        unadmitted: None,
        receipts: receipts(&report.effects, report.output.as_ref()),
        note: report
            .suspended
            .as_ref()
            .map(|suspension| suspension.detail.clone())
            .or_else(|| report.rejection.clone())
            .unwrap_or_default(),
        output: report.output,
    }
}

fn refused(refusal: FactoryError) -> Ran {
    let note = refusal.to_string();
    let reason = Published::of(&note);
    let unadmitted = match &refusal {
        FactoryError::Unadmitted { kind, .. } => Some(*kind),
        _ => None,
    };
    let stopping = matches!(
        unadmitted,
        Some(Unadmission::AtTheBound | Unadmission::Unasked)
    );
    let outcome = match refusal.exit() {
        _ if stopping => RunOutcome::Completed,
        Exit::Waiting => RunOutcome::Suspended { reason },
        Exit::Retryable => RunOutcome::Retryable { reason },
        Exit::Rejected => RunOutcome::Rejected {
            findings: vec![reason],
        },
        Exit::Ran(_) | Exit::InvalidInput | Exit::Failed => RunOutcome::Failed { error: reason },
    };
    let (receipts, output) = match refusal {
        FactoryError::Rejected {
            effects, output, ..
        } => (receipts(&effects, output.as_ref()), output),
        _ => (Vec::new(), None),
    };
    Ran {
        refused: true,
        outcome,
        terminal: None,
        output,
        unadmitted,
        receipts,
        note,
    }
}

pub async fn sweep(
    application: &Application,
    config: &Config,
    path: &Path,
    reference: &InvocationRef,
    input: Option<&str>,
    log: &RunLog,
    recording: Option<Transcripts>,
) -> Result<SweepReport, FactoryError> {
    super::cve::worked_reference(&reference.as_str())?;
    let input = input.ok_or_else(|| FactoryError::InputUnreadable {
        reason: format!("{SWEEP} takes {{}} or {{\"scan\": <path>}}"),
    })?;
    let given: SweepInput =
        serde_json::from_str(input).map_err(|error| FactoryError::InputUnreadable {
            reason: error.to_string(),
        })?;
    let orchestration = config
        .orchestration
        .as_ref()
        .and_then(|orchestration| orchestration.cve.as_ref())
        .ok_or_else(|| unusable("the document names no [orchestration.cve] table".to_string()))?;
    let filing = match config.jira.as_ref().and_then(|jira| jira.filing.as_ref()) {
        None => None,
        Some(_) => Some((
            Clients::configured(config)
                .cve()
                .map_err(FactoryError::ClientUnresolved)?
                .filing
                .clone(),
            config.project.name.clone(),
        )),
    };
    let scanned = match &given.scan {
        Some(file) => Ok(read_scan(file)?),
        None => {
            let scanner = config.scanner.as_ref().ok_or_else(|| {
                unusable(
                    "the input names no scan file and the document names no [scanner] table"
                        .to_string(),
                )
            })?;
            Wizcli::new(
                PathBuf::from(&scanner.cli.program),
                scanner.cli.args.clone(),
                config.report.dir.join("scan"),
                scanner.timeout.as_duration(),
                CancellationToken::new(),
            )
            .scan(&orchestration.image)
            .await
            .map_err(|error| error.to_string())
        }
    };
    let selection = scanned.and_then(|report| {
        selected(
            &report,
            &orchestration.severities,
            orchestration.max_findings,
        )
        .map(|chosen| (report, chosen))
    });
    let (report, chosen) = match selection {
        Ok(selection) => selection,
        Err(why) => {
            let sweep = Sweep {
                findings: CompleteFindings::Unusable { why: why.clone() },
                advisories: Vec::new(),
                outcome: RunOutcome::Retryable {
                    reason: Published::of(&why),
                },
                filing,
            };
            return written(sweep, 0, None, None, config);
        }
    };
    let deferred = chosen
        .findings
        .projected()
        .unwrap_or(0)
        .saturating_sub(chosen.chosen.len());
    if chosen.chosen.is_empty() {
        let sweep = Sweep {
            findings: chosen.findings,
            advisories: Vec::new(),
            outcome: RunOutcome::Completed,
            filing,
        };
        return written(sweep, deferred, None, None, config);
    }
    let asked = serde_json::json!({
        "scan": report.document,
        "advisories": named(&chosen.chosen),
    })
    .to_string();
    let ran = match run_logged(
        application,
        config,
        path,
        reference,
        Some(MITIGATE),
        Some(&asked),
        log,
        recording,
    )
    .await
    {
        Ok(report) => reported(report),
        Err(refusal) => refused(refusal),
    };
    let advisories = settled(
        &chosen.chosen,
        &Ended {
            outcome: &ran.outcome,
            output: ran.output.as_ref(),
            unadmitted: ran.unadmitted,
            receipts: ran.receipts.clone(),
        },
    );
    let findings = match ran.unadmitted {
        Some(Unadmission::AtTheBound) => CompleteFindings::Unusable {
            why: ran.note.clone(),
        },
        _ => questioned(chosen.findings, ran.output.as_ref()),
    };
    let outcome = concluded(&ran.outcome, &advisories);
    let sweep = Sweep {
        findings,
        advisories,
        outcome,
        filing,
    };
    written(
        sweep,
        deferred,
        ran.terminal,
        Some((ran.outcome, ran.refused)),
        config,
    )
}

fn named(chosen: &[fiddle_core::ProjectedFinding]) -> Vec<&str> {
    let mut named: Vec<&str> = Vec::new();
    for finding in chosen {
        if !named.contains(&finding.cve.as_str()) {
            named.push(finding.cve.as_str());
        }
    }
    named
}

fn written(
    sweep: Sweep,
    deferred: usize,
    terminal: Option<TerminalKind>,
    ran: Option<(RunOutcome, bool)>,
    config: &Config,
) -> Result<SweepReport, FactoryError> {
    let written = sweep
        .write(&config.report.dir)
        .map_err(|error| FactoryError::Failed {
            reason: format!("the sweep reports could not be written: {}", error.kind()),
        })?;
    Ok(SweepReport {
        sweep,
        deferred,
        terminal,
        refused: ran.as_ref().is_some_and(|(_, refused)| *refused),
        ran: ran.map(|(outcome, _)| outcome),
        written,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_that_ends_in_an_error_keeps_the_outcome_its_exit_code_names() {
        let reason = || "the run stopped".to_string();
        let unadmitted = |kind| FactoryError::Unadmitted {
            stated: reason(),
            remedy: reason(),
            kind,
        };
        let refusals = [
            FactoryError::Failed { reason: reason() },
            FactoryError::RecordUnavailable { reason: reason() },
            FactoryError::Rejected {
                reason: reason(),
                effects: Vec::new(),
                output: None,
            },
            FactoryError::RecordAwaiting { reason: reason() },
            FactoryError::BudgetExhausted { reason: reason() },
            FactoryError::InputUnreadable { reason: reason() },
            unadmitted(Unadmission::AtTheBound),
            unadmitted(Unadmission::Unasked),
            unadmitted(Unadmission::Uncounted),
        ];
        let ended: Vec<(u8, Option<Unadmission>)> = refusals
            .into_iter()
            .map(|refusal| {
                let ran = refused(refusal);
                (crate::exit::code(Exit::Ran(&ran.outcome)), ran.unadmitted)
            })
            .collect();
        assert_eq!(
            ended,
            vec![
                (20, None),
                (11, None),
                (12, None),
                (10, None),
                (10, None),
                (20, None),
                (0, Some(Unadmission::AtTheBound)),
                (0, Some(Unadmission::Unasked)),
                (20, Some(Unadmission::Uncounted)),
            ],
            "the run keeps the outcome its exit code names, and the bound and an unasked pull request end it as legacy ends the sweep"
        );
    }
}
