use std::path::{Path, PathBuf};

use fiddle_core::{ProjectedFinding, RunOutcome, Severities};

use crate::cve::factory::{verdict_of, Finding, Unadmission, LEGACY_REFERENCE};
use crate::cve::project::project;
use crate::cve::verdict::{
    ticket_proposals, CompleteFindings, FiledTickets, Row, TicketFiled, TicketFiling, Verdict,
    FILINGS_FILE, FINDINGS_FILE, REPORT_FILE,
};
use crate::factory::agent_profile::TerminalKind;
use crate::scanner::ScanReport;

pub const SWEEP: &str = "fiddle.cve_sweep";

pub struct Selected {
    pub findings: CompleteFindings,
    pub chosen: Vec<ProjectedFinding>,
}

pub fn selected(
    report: &ScanReport,
    acted_on: &Severities,
    bound: usize,
) -> Result<Selected, String> {
    let projection = project(report, acted_on).map_err(|refused| refused.to_string())?;
    let all: Vec<ProjectedFinding> = projection.all().cloned().collect();
    Ok(Selected {
        findings: CompleteFindings::Scanned {
            projected: all.len(),
            libraries: projection.library_arm(),
            os_packages: projection.os_arm(),
            findings: all.clone(),
            checks_unsettled: None,
            ignored_citation: None,
            stopped_by_this_question: None,
            changed_with_the_question: Vec::new(),
            question_unposted: Vec::new(),
            checks_already_failing: Vec::new(),
            checks_already_passing: Vec::new(),
        },
        chosen: all.into_iter().take(bound).collect(),
    })
}

#[derive(Clone, Debug)]
pub struct Unit {
    pub finding: ProjectedFinding,
    pub outcome: RunOutcome,
    pub terminal: Option<TerminalKind>,
    pub unadmitted: Option<Unadmission>,
    pub note: String,
    pub receipt: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Settled {
    Fixed,
    Open { row: Row, attempted: bool },
    InProgress,
    AtTheBound,
    Unclear,
}

impl Settled {
    pub fn as_str(&self) -> &'static str {
        match self {
            Settled::Fixed => "fixed",
            Settled::Open { .. } => "open",
            Settled::InProgress => "in_progress",
            Settled::AtTheBound => "at_the_bound",
            Settled::Unclear => "unclear",
        }
    }
}

impl Unit {
    fn outcome_text(&self) -> String {
        match &self.outcome {
            RunOutcome::Completed => "the unit completed".to_string(),
            RunOutcome::Suspended { reason } | RunOutcome::Retryable { reason } => {
                reason.to_string()
            }
            RunOutcome::Rejected { findings } => findings
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
            RunOutcome::Failed { error } => error.to_string(),
        }
    }

    pub fn settled(&self) -> Settled {
        let open = |row, attempted| Settled::Open { row, attempted };
        match self.unadmitted {
            Some(Unadmission::Unasked) => return Settled::InProgress,
            Some(Unadmission::AtTheBound) => return Settled::AtTheBound,
            Some(Unadmission::OutsideThePushablePrefix | Unadmission::Uncounted) => {
                return Settled::Unclear
            }
            None => {}
        }
        match (self.terminal, &self.outcome) {
            (Some(TerminalKind::Finished), RunOutcome::Completed) => Settled::Fixed,
            (Some(TerminalKind::Finished), RunOutcome::Rejected { .. }) => {
                open(Row::UnsafeWithoutDirection, true)
            }
            (Some(TerminalKind::NoChange), _) => open(Row::UnsafeWithoutDirection, false),
            (Some(TerminalKind::Rejected), _) => open(Row::UnsafeWithoutDirection, true),
            (Some(TerminalKind::NeedsInput), _) => open(Row::NeedsInput, false),
            (
                Some(TerminalKind::Finished),
                RunOutcome::Suspended { .. }
                | RunOutcome::Retryable { .. }
                | RunOutcome::Failed { .. },
            )
            | (None, _) => Settled::Unclear,
        }
    }

    fn verdict(&self) -> Option<Result<Verdict, String>> {
        let Settled::Open { row, attempted } = self.settled() else {
            return None;
        };
        Some(verdict_of(
            &Finding::of(&self.finding),
            &self.note,
            attempted,
            row,
        ))
    }
}

pub struct Sweep {
    pub findings: CompleteFindings,
    pub units: Vec<Unit>,
    pub filing: Option<(TicketFiling, String)>,
    pub halted: Option<RunOutcome>,
}

fn rank(outcome: &RunOutcome) -> u8 {
    match outcome {
        RunOutcome::Completed => 0,
        RunOutcome::Suspended { .. } => 1,
        RunOutcome::Retryable { .. } => 2,
        RunOutcome::Rejected { .. } => 3,
        RunOutcome::Failed { .. } => 4,
    }
}

fn written(
    dir: &Path,
    file: &str,
    value: &impl serde::Serialize,
) -> Result<PathBuf, std::io::Error> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(file);
    let mut document = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    document.push(b'\n');
    std::fs::write(&path, document)?;
    Ok(path)
}

impl Sweep {
    pub fn verdicts(&self) -> Result<Vec<Verdict>, String> {
        self.units.iter().filter_map(Unit::verdict).collect()
    }

    pub fn filed(&self) -> Result<FiledTickets, String> {
        let Some((filing, project)) = &self.filing else {
            return Ok(FiledTickets::NotConfigured);
        };
        let mut tickets = Vec::new();
        for unit in &self.units {
            let Some(verdict) = unit.verdict().transpose()? else {
                continue;
            };
            let Some(proposal) = ticket_proposals(
                std::slice::from_ref(&verdict),
                &filing.over(project, LEGACY_REFERENCE),
            )
            .into_iter()
            .next() else {
                continue;
            };
            let cve = verdict.cve.clone();
            let marker = proposal.marker().to_string();
            tickets.push(match &unit.receipt {
                Some(issue) => TicketFiled::Filed {
                    cve,
                    marker,
                    issue: issue.clone(),
                },
                None => TicketFiled::Refused {
                    cve,
                    marker,
                    why: format!(
                        "the unit wrote this row and returned no receipt for its ticket: {}",
                        unit.outcome_text()
                    ),
                },
            });
        }
        Ok(FiledTickets::Attempted { tickets })
    }

    pub fn write(&self, dir: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
        let verdicts = self.verdicts().map_err(std::io::Error::other)?;
        let filed = self.filed().map_err(std::io::Error::other)?;
        Ok(vec![
            written(dir, REPORT_FILE, &verdicts)?,
            written(dir, FINDINGS_FILE, &self.findings)?,
            written(dir, FILINGS_FILE, &filed)?,
        ])
    }

    pub fn unclear(&self) -> impl Iterator<Item = &Unit> + '_ {
        self.units
            .iter()
            .filter(|unit| unit.settled() == Settled::Unclear)
    }

    pub fn worst(&self) -> RunOutcome {
        self.units
            .iter()
            .map(|unit| &unit.outcome)
            .chain(self.halted.as_ref())
            .max_by_key(|outcome| rank(outcome))
            .cloned()
            .unwrap_or(RunOutcome::Completed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::agent_profile::TerminalKind;
    use crate::scanner::ScanReport;
    use fiddle_core::{Published, RunOutcome, Severities, Severity};

    fn scanned(vulnerabilities: serde_json::Value) -> ScanReport {
        ScanReport {
            document: serde_json::json!({
                "status": {"state": "SUCCESS"},
                "result": {
                    "libraries": [{
                        "name": "example.com/lib",
                        "version": "v1.0.0",
                        "vulnerabilities": vulnerabilities,
                    }],
                    "osPackages": [],
                },
            }),
            scanner_version: String::new(),
            image_digest: String::new(),
        }
    }

    fn high() -> Severities {
        Severities::of(&[Severity::Critical, Severity::High]).unwrap()
    }

    fn advisory(name: &str) -> serde_json::Value {
        serde_json::json!({"name": name, "severity": "HIGH", "fixedVersion": "v1.0.1", "hasExploit": false})
    }

    fn read(dir: &std::path::Path, file: &str) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(dir.join(file)).unwrap()).unwrap()
    }

    #[test]
    fn a_scan_with_no_selected_advisory_writes_the_three_reports_and_runs_no_unit() {
        let chosen = selected(&scanned(serde_json::json!([])), &high(), 5).unwrap();
        assert!(chosen.chosen.is_empty(), "a clean scan selects no advisory");
        let sweep = Sweep {
            findings: chosen.findings,
            units: vec![],
            filing: None,
            halted: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let written = sweep.write(dir.path()).unwrap();
        assert_eq!(written.len(), 3, "the sweep writes 3 of 3 reports");
        assert_eq!(read(dir.path(), REPORT_FILE), serde_json::json!([]));
        assert_eq!(
            read(dir.path(), FINDINGS_FILE)["scanned"]["projected"],
            serde_json::json!(0)
        );
        assert_eq!(
            read(dir.path(), FILINGS_FILE),
            serde_json::json!({"filing": "not_configured"})
        );
        assert_eq!(sweep.worst(), RunOutcome::Completed);
    }

    #[test]
    fn each_unit_keeps_its_own_verdict_and_the_sweep_ends_with_the_worst_outcome() {
        let names = [
            "CVE-2026-0001",
            "CVE-2026-0002",
            "CVE-2026-0003",
            "CVE-2026-0004",
        ];
        let chosen = selected(
            &scanned(serde_json::Value::Array(
                names.iter().map(|name| advisory(name)).collect(),
            )),
            &high(),
            5,
        )
        .unwrap();
        assert_eq!(
            chosen.chosen.len(),
            4,
            "four high advisories, bound five, four units"
        );
        let ended = [
            (RunOutcome::Completed, Some(TerminalKind::Finished)),
            (RunOutcome::Completed, Some(TerminalKind::NoChange)),
            (
                RunOutcome::Suspended {
                    reason: Published::of("needs_input"),
                },
                Some(TerminalKind::NeedsInput),
            ),
            (
                RunOutcome::Failed {
                    error: Published::of("the unit stopped"),
                },
                None,
            ),
        ];
        let units = chosen
            .chosen
            .iter()
            .zip(ended)
            .map(|(finding, (outcome, terminal))| Unit {
                finding: finding.clone(),
                outcome,
                terminal,
                unadmitted: None,
                note: "a note".to_string(),
                receipt: None,
            })
            .collect();
        let sweep = Sweep {
            findings: chosen.findings,
            units,
            filing: None,
            halted: None,
        };
        let verdicts = sweep.verdicts().unwrap();
        let labels: Vec<Option<&str>> = verdicts
            .iter()
            .map(|verdict| verdict.legacy_label)
            .collect();
        assert_eq!(
            labels,
            vec![Some("upstream-blocked"), None],
            "2 of 4 units carry a verdict: the fixed unit and the failed unit carry none and hide no other"
        );
        assert_eq!(
            sweep.worst(),
            RunOutcome::Failed {
                error: Published::of("the unit stopped")
            }
        );
    }

    #[test]
    fn the_worst_outcome_follows_the_exit_codes() {
        let chosen = selected(
            &scanned(serde_json::json!([advisory("CVE-2026-0001")])),
            &high(),
            1,
        )
        .unwrap();
        let reason = || Published::of("a reason");
        let ordered = [
            RunOutcome::Completed,
            RunOutcome::Suspended { reason: reason() },
            RunOutcome::Retryable { reason: reason() },
            RunOutcome::Rejected {
                findings: vec![reason()],
            },
            RunOutcome::Failed { error: reason() },
        ];
        let ended = |outcome: &RunOutcome| Unit {
            finding: chosen.chosen[0].clone(),
            outcome: outcome.clone(),
            terminal: None,
            unadmitted: None,
            note: String::new(),
            receipt: None,
        };
        let mut compared = 0;
        for (index, worse) in ordered.iter().enumerate() {
            for better in &ordered[..index] {
                for units in [
                    vec![ended(worse), ended(better)],
                    vec![ended(better), ended(worse)],
                ] {
                    let sweep = Sweep {
                        findings: chosen.findings.clone(),
                        units,
                        filing: None,
                        halted: None,
                    };
                    assert_eq!(&sweep.worst(), worse, "{worse:?} is worse than {better:?}");
                    compared += 1;
                }
            }
        }
        assert_eq!(compared, 20, "10 pairs of 5 outcomes, each in both orders");
    }

    type Written = Option<(Option<&'static str>, Option<bool>)>;

    #[test]
    fn a_fixed_advisory_writes_no_row_and_an_open_one_writes_the_legacy_row() {
        let chosen = selected(
            &scanned(serde_json::json!([advisory("CVE-2026-0001")])),
            &high(),
            1,
        )
        .unwrap();
        let reason = || Published::of("a reason");
        let rejected = || RunOutcome::Rejected {
            findings: vec![reason()],
        };
        let cases = [
            (Some(TerminalKind::Finished), RunOutcome::Completed, None),
            (Some(TerminalKind::Finished), rejected(), None),
            (Some(TerminalKind::NoChange), RunOutcome::Completed, None),
            (
                Some(TerminalKind::NeedsInput),
                RunOutcome::Suspended { reason: reason() },
                None,
            ),
            (None, RunOutcome::Completed, Some(Unadmission::Unasked)),
            (None, RunOutcome::Completed, Some(Unadmission::AtTheBound)),
            (
                None,
                RunOutcome::Suspended {
                    reason: Published::of("budget_exhausted"),
                },
                None,
            ),
            (
                Some(TerminalKind::Finished),
                RunOutcome::Suspended { reason: reason() },
                None,
            ),
            (Some(TerminalKind::Rejected), rejected(), None),
            (None, RunOutcome::Failed { error: reason() }, None),
            (
                None,
                RunOutcome::Failed { error: reason() },
                Some(Unadmission::Uncounted),
            ),
        ];
        let rows: Vec<(Settled, Written)> = cases
            .into_iter()
            .map(|(terminal, outcome, unadmitted)| {
                let sweep = Sweep {
                    findings: chosen.findings.clone(),
                    units: vec![Unit {
                        finding: chosen.chosen[0].clone(),
                        outcome,
                        terminal,
                        unadmitted,
                        note: String::new(),
                        receipt: None,
                    }],
                    filing: None,
                    halted: None,
                };
                let written = sweep.verdicts().unwrap().first().map(|verdict| {
                    (
                        verdict.legacy_label,
                        verdict.disposed.as_ref().map(|disposed| disposed.attempted),
                    )
                });
                (sweep.units[0].settled(), written)
            })
            .collect();
        let open = |row, attempted| Settled::Open { row, attempted };
        assert_eq!(
            rows,
            vec![
                (Settled::Fixed, None),
                (
                    open(Row::UnsafeWithoutDirection, true),
                    Some((Some("upstream-blocked"), Some(true)))
                ),
                (
                    open(Row::UnsafeWithoutDirection, false),
                    Some((Some("upstream-blocked"), Some(false)))
                ),
                (open(Row::NeedsInput, false), Some((None, Some(false)))),
                (Settled::InProgress, None),
                (Settled::AtTheBound, None),
                (Settled::Unclear, None),
                (Settled::Unclear, None),
                (
                    open(Row::UnsafeWithoutDirection, true),
                    Some((Some("upstream-blocked"), Some(true)))
                ),
                (Settled::Unclear, None),
                (Settled::Unclear, None),
            ],
            "a fix that landed writes no row, an advisory still open writes its legacy row, and an unclear end writes none"
        );
    }

    #[test]
    fn every_labelled_row_is_in_filings_and_a_row_without_a_receipt_is_refused() {
        let chosen = selected(
            &scanned(serde_json::Value::Array(
                [
                    "CVE-2026-0001",
                    "CVE-2026-0002",
                    "CVE-2026-0003",
                    "CVE-2026-0004",
                ]
                .iter()
                .map(|name| advisory(name))
                .collect(),
            )),
            &high(),
            5,
        )
        .unwrap();
        let ended = [
            (Some(TerminalKind::NoChange), Some("SEC-7")),
            (Some(TerminalKind::Finished), None),
            (Some(TerminalKind::NoChange), None),
            (Some(TerminalKind::NeedsInput), None),
        ];
        let units = chosen
            .chosen
            .iter()
            .zip(ended)
            .map(|(finding, (terminal, receipt))| Unit {
                finding: finding.clone(),
                outcome: match terminal {
                    Some(TerminalKind::Finished) => RunOutcome::Rejected {
                        findings: vec![Published::of("the check refused it")],
                    },
                    _ => RunOutcome::Completed,
                },
                terminal,
                unadmitted: None,
                note: "a note".to_string(),
                receipt: receipt.map(str::to_string),
            })
            .collect();
        let sweep = Sweep {
            findings: chosen.findings,
            units,
            filing: Some((
                TicketFiling {
                    project_key: "SEC".to_string(),
                    issue_type: "Task".to_string(),
                    ledger_issue: "SEC-1".to_string(),
                },
                "icecube".to_string(),
            )),
            halted: None,
        };
        let filed: Vec<(String, &str)> = sweep
            .filed()
            .unwrap()
            .attempted()
            .unwrap()
            .iter()
            .map(|ticket| {
                (
                    ticket.cve().as_str().to_string(),
                    match ticket {
                        TicketFiled::Filed { .. } => "filed",
                        TicketFiled::Refused { .. } => "refused",
                    },
                )
            })
            .collect();
        assert_eq!(
            filed,
            vec![
                ("CVE-2026-0001".to_string(), "filed"),
                ("CVE-2026-0002".to_string(), "refused"),
                ("CVE-2026-0003".to_string(), "refused"),
            ],
            "3 labelled rows of 4 units: each is in filings.json, a missing receipt is refused, and the needs_input row has no label and no ticket"
        );
    }
}
