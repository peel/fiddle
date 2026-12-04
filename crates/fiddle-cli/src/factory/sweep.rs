use std::path::{Path, PathBuf};

use fiddle_core::{InvocationRef, ProjectedFinding, Published, RunOutcome};
use fiddle_runtime::cve::factory::Unadmission;
use fiddle_runtime::cve::factory::{DECLINED_FILING_SEGMENT, MITIGATE, REJECTED_FILING_SEGMENT};
use fiddle_runtime::cve::sweep::{selected, Settled, Sweep, Unit, SWEEP};
use fiddle_runtime::cve::verdict::CompleteFindings;
use fiddle_runtime::factory::agent_profile::TerminalKind;
use fiddle_runtime::factory::runner::Stage;
use fiddle_runtime::{ScanReport, Scanner, Wizcli};
use tokio_util::sync::CancellationToken;

use super::clients::Clients;
use super::{run, Application, FactoryError, RunReport};
use crate::config::Config;
use crate::exit::Exit;

const PUBLISHED: &str = "fiddle published a change for this advisory on the shared pull request";

const DECLINED: &str = "fiddle declined this advisory and filed it as blocked upstream";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SweepInput {
    scan: Option<PathBuf>,
}

pub struct SweepReport {
    pub sweep: Sweep,
    pub deferred: usize,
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

fn receipt(effects: &[Stage]) -> Option<String> {
    effects
        .iter()
        .find(|stage| {
            let node = stage.node.as_str();
            node.ends_with(DECLINED_FILING_SEGMENT) || node.ends_with(REJECTED_FILING_SEGMENT)
        })
        .and_then(|stage| stage.claim.as_ref())
        .and_then(|claim| claim.receipt.clone())
}

fn refused(finding: ProjectedFinding, refusal: FactoryError) -> Unit {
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
    let (terminal, receipt) = match &refusal {
        FactoryError::Rejected { effects, .. } => (Some(TerminalKind::Finished), receipt(effects)),
        _ => (None, None),
    };
    Unit {
        finding,
        unadmitted,
        outcome: match refusal.exit() {
            _ if stopping => RunOutcome::Completed,
            Exit::Waiting => RunOutcome::Suspended { reason },
            Exit::Retryable => RunOutcome::Retryable { reason },
            Exit::Rejected => RunOutcome::Rejected {
                findings: vec![reason],
            },
            Exit::Ran(_) | Exit::InvalidInput | Exit::Failed => {
                RunOutcome::Failed { error: reason }
            }
        },
        terminal,
        note,
        receipt,
    }
}

fn unit(finding: ProjectedFinding, report: RunReport) -> Unit {
    let outcome = report.outcome();
    let note = match report.terminal {
        Some(TerminalKind::Finished) => PUBLISHED.to_string(),
        Some(TerminalKind::NoChange) => DECLINED.to_string(),
        _ => report
            .suspended
            .as_ref()
            .map(|suspension| suspension.detail.clone())
            .or_else(|| report.rejection.clone())
            .unwrap_or_default(),
    };
    Unit {
        finding,
        unadmitted: None,
        terminal: report.terminal,
        receipt: receipt(&report.effects),
        outcome,
        note,
    }
}

pub async fn sweep(
    application: &Application,
    config: &Config,
    path: &Path,
    reference: &InvocationRef,
    input: Option<&str>,
) -> Result<SweepReport, FactoryError> {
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
                units: Vec::new(),
                filing,
                halted: Some(RunOutcome::Retryable {
                    reason: Published::of(&why),
                }),
            };
            return written(sweep, 0, config);
        }
    };
    let deferred = chosen
        .findings
        .projected()
        .unwrap_or(0)
        .saturating_sub(chosen.chosen.len());
    let mut findings = chosen.findings;
    let mut units = Vec::with_capacity(chosen.chosen.len());
    for finding in chosen.chosen {
        let asked = serde_json::json!({"scan": report.document, "advisory": finding.cve.as_str()})
            .to_string();
        let ran = run(
            application,
            config,
            path,
            reference,
            Some(MITIGATE),
            Some(&asked),
        )
        .await;
        let ended = match ran {
            Ok(report) => unit(finding, report),
            Err(refusal) => refused(finding, refusal),
        };
        let at_the_bound = ended.settled() == Settled::AtTheBound;
        if at_the_bound {
            findings = CompleteFindings::Unusable {
                why: ended.note.clone(),
            };
        }
        units.push(ended);
        if at_the_bound {
            break;
        }
    }
    let sweep = Sweep {
        findings,
        units,
        filing,
        halted: None,
    };
    written(sweep, deferred, config)
}

fn written(sweep: Sweep, deferred: usize, config: &Config) -> Result<SweepReport, FactoryError> {
    let written = sweep
        .write(&config.report.dir)
        .map_err(|error| FactoryError::Failed {
            reason: format!("the sweep reports could not be written: {}", error.kind()),
        })?;
    Ok(SweepReport {
        sweep,
        deferred,
        written,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fiddle_core::{Severities, Severity};

    fn finding() -> ProjectedFinding {
        let scanned = ScanReport {
            document: serde_json::json!({
                "status": {"state": "SUCCESS"},
                "result": {
                    "libraries": [{
                        "name": "example.com/lib",
                        "version": "v1.0.0",
                        "vulnerabilities": [{"name": "CVE-2026-0001", "severity": "HIGH", "fixedVersion": "v1.0.1", "hasExploit": false}],
                    }],
                    "osPackages": [],
                },
            }),
            scanner_version: String::new(),
            image_digest: String::new(),
        };
        let high = Severities::of(&[Severity::High]).unwrap();
        selected(&scanned, &high, 1).unwrap().chosen.remove(0)
    }

    #[test]
    fn a_unit_that_ends_in_an_error_keeps_the_outcome_its_exit_code_names() {
        let reason = || "the unit stopped".to_string();
        let refusals = [
            FactoryError::Failed { reason: reason() },
            FactoryError::RecordUnavailable { reason: reason() },
            FactoryError::Rejected {
                reason: reason(),
                effects: Vec::new(),
            },
            FactoryError::RecordAwaiting { reason: reason() },
            FactoryError::BudgetExhausted { reason: reason() },
            FactoryError::InputUnreadable { reason: reason() },
        ];
        let unadmitted = |kind| FactoryError::Unadmitted {
            stated: reason(),
            remedy: reason(),
            kind,
        };
        let refusals = refusals.into_iter().chain([
            unadmitted(Unadmission::AtTheBound),
            unadmitted(Unadmission::Unasked),
            unadmitted(Unadmission::Uncounted),
        ]);
        let ended: Vec<(u8, &str)> = refusals
            .map(|refusal| {
                let unit = refused(finding(), refusal);
                (
                    crate::exit::code(Exit::Ran(&unit.outcome)),
                    unit.settled().as_str(),
                )
            })
            .collect();
        assert_eq!(
            ended,
            vec![
                (20, "unclear"),
                (11, "unclear"),
                (12, "open"),
                (10, "unclear"),
                (10, "unclear"),
                (20, "unclear"),
                (0, "at_the_bound"),
                (0, "in_progress"),
                (20, "unclear"),
            ],
            "each refused unit keeps its own outcome, a spent budget is unclear, and the bound and an unasked pull request end the unit as legacy ends the sweep"
        );
    }

    #[test]
    fn an_unclear_unit_writes_no_row_ends_the_sweep_non_zero_and_is_named() {
        let unclear = finding();
        let sweep = Sweep {
            findings: selected(
                &ScanReport {
                    document: serde_json::json!({
                        "status": {"state": "SUCCESS"},
                        "result": {"libraries": [], "osPackages": []},
                    }),
                    scanner_version: String::new(),
                    image_digest: String::new(),
                },
                &Severities::of(&[Severity::High]).unwrap(),
                1,
            )
            .unwrap()
            .findings,
            units: vec![Unit {
                finding: unclear.clone(),
                outcome: RunOutcome::Retryable {
                    reason: Published::of("the tail broke"),
                },
                terminal: Some(TerminalKind::Finished),
                unadmitted: None,
                note: String::new(),
                receipt: None,
            }],
            filing: None,
            halted: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let written = sweep.write(dir.path()).unwrap();
        let verdicts: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&written[0]).unwrap()).unwrap();
        let exit = crate::exit::code(Exit::Ran(&sweep.worst()));
        let report = SweepReport {
            sweep,
            deferred: 0,
            written,
        };
        let payload: serde_json::Value =
            serde_json::from_str(&crate::render::sweep_json(&report)).unwrap();
        let human = crate::render::sweep_human(&report);
        assert_eq!(
            verdicts,
            serde_json::json!([]),
            "an unclear unit writes no row"
        );
        assert_eq!(exit, 11, "the sweep ends with the unclear unit's outcome");
        assert_eq!(
            payload["unclear"],
            serde_json::json!([{
                "advisory": unclear.cve.as_str(),
                "outcome": {"retryable": {"reason": "the tail broke"}},
            }]),
            "{payload:#}"
        );
        assert_eq!(payload["units"][0]["settled"], serde_json::json!("unclear"));
        assert!(
            human.contains(&format!("wrote no row: {}", unclear.cve.as_str())),
            "{human}"
        );
    }
}
