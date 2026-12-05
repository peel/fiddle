use std::path::{Path, PathBuf};

use fiddle_core::{ProjectedFinding, Published, RunOutcome, Severities};
use serde_json::Value;

use crate::capability::mitigate::{unposted_already_answered, UNPOSTED_WITHOUT_A_PULL_REQUEST};
use crate::cve::factory::{
    verdict_of, Disposition, Finding, Repaired, Unadmission, LEGACY_REFERENCE,
};
use crate::cve::project::project;
use crate::cve::verdict::{
    ticket_proposals, CompleteFindings, FiledTickets, Row, TicketFiled, TicketFiling, Verdict,
    FILINGS_FILE, FINDINGS_FILE, REPORT_FILE,
};
use crate::factory::runner::NEEDS_INPUT;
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Settled {
    Fixed,
    Open { row: Row, attempted: bool },
    Asked,
    InProgress,
    AtTheBound,
    Unclear,
}

impl Settled {
    pub fn as_str(&self) -> &'static str {
        match self {
            Settled::Fixed => "fixed",
            Settled::Open { .. } => "open",
            Settled::Asked => "asked",
            Settled::InProgress => "in_progress",
            Settled::AtTheBound => "at_the_bound",
            Settled::Unclear => "unclear",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Advisory {
    pub finding: ProjectedFinding,
    pub state: Settled,
    pub note: String,
    pub receipt: Option<String>,
}

impl Advisory {
    fn verdict(&self) -> Option<Result<Verdict, String>> {
        let Settled::Open { row, attempted } = &self.state else {
            return None;
        };
        Some(verdict_of(
            &Finding::of(&self.finding),
            &self.note,
            *attempted,
            row.clone(),
        ))
    }
}

pub struct Ended<'a> {
    pub outcome: &'a RunOutcome,
    pub output: Option<&'a Value>,
    pub unadmitted: Option<Unadmission>,
    pub receipts: Vec<(String, String)>,
}

fn outcome_text(outcome: &RunOutcome) -> String {
    match outcome {
        RunOutcome::Completed => "the run completed".to_string(),
        RunOutcome::Suspended { reason } | RunOutcome::Retryable { reason } => reason.to_string(),
        RunOutcome::Rejected { findings } => findings
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; "),
        RunOutcome::Failed { error } => error.to_string(),
    }
}

fn dispositions(output: &Value, outcome: &RunOutcome) -> Option<Vec<(Finding, Settled, String)>> {
    let open = |row: Row, disposed: &Disposition| {
        (
            disposed.finding.clone(),
            Settled::Open {
                row,
                attempted: disposed.attempted,
            },
            disposed.note.clone(),
        )
    };
    Some(
        match serde_json::from_value::<Repaired>(output.clone()).ok()? {
            Repaired::Finished(mitigation) => {
                let mixed = mitigation
                    .findings
                    .iter()
                    .any(|disposed| !disposed.attempted);
                match (outcome, mixed) {
                    (RunOutcome::Completed, false) => mitigation
                        .findings
                        .iter()
                        .map(|disposed| {
                            (
                                disposed.finding.clone(),
                                Settled::Fixed,
                                disposed.note.clone(),
                            )
                        })
                        .collect(),
                    (RunOutcome::Completed | RunOutcome::Rejected { .. }, _) => mitigation
                        .findings
                        .iter()
                        .map(|disposed| open(Row::UnsafeWithoutDirection, disposed))
                        .collect(),
                    (
                        RunOutcome::Suspended { .. }
                        | RunOutcome::Retryable { .. }
                        | RunOutcome::Failed { .. },
                        _,
                    ) => return None,
                }
            }
            Repaired::NoChange(declined) => declined
                .findings
                .iter()
                .map(|disposed| open(Row::UnsafeWithoutDirection, disposed))
                .collect(),
            Repaired::NeedsInput(questioned) => questioned
                .findings
                .into_iter()
                .map(|finding| (finding, Settled::Asked, questioned.question.clone()))
                .collect(),
            Repaired::Rejected(refused) => refused
                .findings
                .into_iter()
                .map(|finding| {
                    (
                        finding,
                        Settled::Open {
                            row: Row::UnsafeWithoutDirection,
                            attempted: true,
                        },
                        refused.reason.clone(),
                    )
                })
                .collect(),
        },
    )
}

pub fn settled(chosen: &[ProjectedFinding], ended: &Ended<'_>) -> Vec<Advisory> {
    let every = |state: Settled| -> Vec<(Settled, String)> {
        chosen
            .iter()
            .map(|_| (state.clone(), outcome_text(ended.outcome)))
            .collect()
    };
    let states = match ended.unadmitted {
        Some(Unadmission::Unasked) => every(Settled::InProgress),
        Some(Unadmission::AtTheBound) => every(Settled::AtTheBound),
        Some(Unadmission::OutsideThePushablePrefix | Unadmission::Uncounted) => {
            every(Settled::Unclear)
        }
        None => match ended
            .output
            .and_then(|output| dispositions(output, ended.outcome))
        {
            None => every(Settled::Unclear),
            Some(disposed) => chosen
                .iter()
                .map(|finding| {
                    disposed
                        .iter()
                        .find(|(named, _, _)| named.advisory == finding.cve.as_str())
                        .map(|(_, state, note)| (state.clone(), note.clone()))
                        .unwrap_or((Settled::Unclear, outcome_text(ended.outcome)))
                })
                .collect(),
        },
    };
    chosen
        .iter()
        .zip(states)
        .map(|(finding, (state, note))| Advisory {
            finding: finding.clone(),
            state,
            note,
            receipt: ended
                .receipts
                .iter()
                .find(|(cve, _)| cve == finding.cve.as_str())
                .map(|(_, receipt)| receipt.clone()),
        })
        .collect()
}

pub fn concluded(outcome: &RunOutcome, advisories: &[Advisory]) -> RunOutcome {
    let every = |state: fn(&Settled) -> bool| {
        !advisories.is_empty() && advisories.iter().all(|advisory| state(&advisory.state))
    };
    match outcome {
        RunOutcome::Rejected { .. } if every(|state| matches!(state, Settled::Open { .. })) => {
            RunOutcome::Completed
        }
        RunOutcome::Suspended { reason }
            if reason.to_string() == NEEDS_INPUT && every(|state| *state == Settled::Asked) =>
        {
            RunOutcome::Rejected {
                findings: advisories
                    .first()
                    .map(|advisory| Published::of(&advisory.note))
                    .into_iter()
                    .collect(),
            }
        }
        _ => outcome.clone(),
    }
}

pub fn questioned(findings: CompleteFindings, output: Option<&Value>) -> CompleteFindings {
    let Some(Repaired::NeedsInput(asked)) =
        output.and_then(|output| serde_json::from_value::<Repaired>(output.clone()).ok())
    else {
        return findings;
    };
    let unposted = match (&asked.answer, &asked.counted) {
        (Some(_), _) => Vec::new(),
        (None, None) => vec![UNPOSTED_WITHOUT_A_PULL_REQUEST.to_string()],
        (None, Some(counted)) => vec![unposted_already_answered(counted.pull_request)],
    };
    match findings {
        CompleteFindings::Scanned {
            projected,
            libraries,
            os_packages,
            findings,
            checks_unsettled,
            ignored_citation,
            checks_already_failing,
            checks_already_passing,
            ..
        } => CompleteFindings::Scanned {
            projected,
            libraries,
            os_packages,
            findings,
            checks_unsettled,
            ignored_citation,
            stopped_by_this_question: Some(asked.question.clone()),
            changed_with_the_question: asked.changed_files.clone(),
            question_unposted: unposted,
            checks_already_failing,
            checks_already_passing,
        },
        unusable => unusable,
    }
}

pub struct Sweep {
    pub findings: CompleteFindings,
    pub advisories: Vec<Advisory>,
    pub outcome: RunOutcome,
    pub filing: Option<(TicketFiling, String)>,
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
        self.advisories
            .iter()
            .filter_map(Advisory::verdict)
            .collect()
    }

    pub fn filed(&self) -> Result<FiledTickets, String> {
        let Some((filing, project)) = &self.filing else {
            return Ok(FiledTickets::NotConfigured);
        };
        let mut tickets: Vec<TicketFiled> = Vec::new();
        for advisory in &self.advisories {
            let Some(verdict) = advisory.verdict().transpose()? else {
                continue;
            };
            if tickets.iter().any(|ticket| ticket.cve() == &verdict.cve) {
                continue;
            }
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
            tickets.push(match &advisory.receipt {
                Some(issue) => TicketFiled::Filed {
                    cve,
                    marker,
                    issue: issue.clone(),
                },
                None => TicketFiled::Refused {
                    cve,
                    marker,
                    why: format!(
                        "the run wrote this row and returned no receipt for its ticket: {}",
                        outcome_text(&self.outcome)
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

    pub fn unclear(&self) -> impl Iterator<Item = &Advisory> + '_ {
        self.advisories
            .iter()
            .filter(|advisory| advisory.state == Settled::Unclear)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cve::factory::{Declined, Mitigation, Publishing, Questioned, Refused, Tracker};
    use fiddle_core::Severity;

    fn scanned(vulnerabilities: Value) -> ScanReport {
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

    fn advisory(name: &str) -> Value {
        serde_json::json!({"name": name, "severity": "HIGH", "fixedVersion": "v1.0.1", "hasExploit": false})
    }

    fn two() -> Selected {
        selected(
            &scanned(serde_json::json!([
                advisory("CVE-2026-0001"),
                advisory("CVE-2026-0002")
            ])),
            &high(),
            5,
        )
        .unwrap()
    }

    fn tracker() -> Tracker {
        Tracker {
            project_key: "SEC".to_string(),
            issue_type: "Task".to_string(),
            ledger_issue: "SEC-1".to_string(),
        }
    }

    fn disposed(chosen: &Selected, attempted: [bool; 2]) -> Vec<Disposition> {
        chosen
            .chosen
            .iter()
            .zip(attempted)
            .map(|(finding, attempted)| Disposition {
                finding: Finding::of(finding),
                attempted,
                note: "a note".to_string(),
            })
            .collect()
    }

    fn finished(chosen: &Selected, attempted: [bool; 2]) -> Value {
        serde_json::to_value(Repaired::Finished(Box::new(Mitigation {
            findings: disposed(chosen, attempted),
            summary: String::new(),
            changed_files: vec!["go.mod".to_string()],
            shared_pull_request: None,
            followed: None,
            tracker: tracker(),
            publishing: Publishing {
                repo: "acme/r".to_string(),
                head_owner: "acme".to_string(),
                branch: "security/cve-remediation-2026-12-05".to_string(),
                base: "main".to_string(),
                title: String::new(),
                body: String::new(),
                described: String::new(),
                draft: false,
                extends: None,
                pull_request: None,
            },
            counted: None,
        })))
        .unwrap()
    }

    fn read(dir: &Path, file: &str) -> Value {
        serde_json::from_slice(&std::fs::read(dir.join(file)).unwrap()).unwrap()
    }

    #[test]
    fn a_scan_with_no_selected_advisory_writes_the_three_reports() {
        let chosen = selected(&scanned(serde_json::json!([])), &high(), 5).unwrap();
        assert!(chosen.chosen.is_empty(), "a clean scan selects no advisory");
        let sweep = Sweep {
            findings: chosen.findings,
            advisories: vec![],
            outcome: RunOutcome::Completed,
            filing: None,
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
    }

    type Case<'a> = (
        RunOutcome,
        Option<&'a Value>,
        Option<Unadmission>,
        [Settled; 2],
    );

    #[test]
    fn each_advisory_of_the_one_run_settles_as_legacy_settles_its_group() {
        let chosen = two();
        let reason = || Published::of("a reason");
        let rejected = || RunOutcome::Rejected {
            findings: vec![reason()],
        };
        let declined = serde_json::to_value(Repaired::NoChange(Box::new(Declined {
            findings: disposed(&chosen, [false, false]),
            tracker: tracker(),
            counted: None,
        })))
        .unwrap();
        let questioned = serde_json::to_value(Repaired::NeedsInput(Box::new(Questioned {
            findings: disposed(&chosen, [false, false])
                .into_iter()
                .map(|disposed| disposed.finding)
                .collect(),
            question: "which release?".to_string(),
            changed_files: vec![],
            answer: None,
            counted: None,
        })))
        .unwrap();
        let breached = serde_json::to_value(Repaired::Rejected(Box::new(Refused {
            findings: disposed(&chosen, [true, true])
                .into_iter()
                .map(|disposed| disposed.finding)
                .collect(),
            reason: "an undeclared change".to_string(),
            tracker: tracker(),
            counted: None,
        })))
        .unwrap();
        let both = finished(&chosen, [true, true]);
        let mixed = finished(&chosen, [true, false]);
        let open = |row, attempted| Settled::Open { row, attempted };
        let unsafe_row = |attempted| open(Row::UnsafeWithoutDirection, attempted);
        let cases: Vec<Case<'_>> = vec![
            (
                RunOutcome::Completed,
                Some(&both),
                None,
                [Settled::Fixed, Settled::Fixed],
            ),
            (
                RunOutcome::Completed,
                Some(&mixed),
                None,
                [unsafe_row(true), unsafe_row(false)],
            ),
            (
                rejected(),
                Some(&both),
                None,
                [unsafe_row(true), unsafe_row(true)],
            ),
            (
                RunOutcome::Completed,
                Some(&declined),
                None,
                [unsafe_row(false), unsafe_row(false)],
            ),
            (
                RunOutcome::Suspended { reason: reason() },
                Some(&questioned),
                None,
                [Settled::Asked, Settled::Asked],
            ),
            (
                rejected(),
                Some(&breached),
                None,
                [unsafe_row(true), unsafe_row(true)],
            ),
            (
                RunOutcome::Retryable { reason: reason() },
                Some(&both),
                None,
                [Settled::Unclear, Settled::Unclear],
            ),
            (
                RunOutcome::Failed { error: reason() },
                None,
                None,
                [Settled::Unclear, Settled::Unclear],
            ),
            (
                RunOutcome::Completed,
                None,
                Some(Unadmission::Unasked),
                [Settled::InProgress, Settled::InProgress],
            ),
            (
                RunOutcome::Completed,
                None,
                Some(Unadmission::AtTheBound),
                [Settled::AtTheBound, Settled::AtTheBound],
            ),
            (
                RunOutcome::Failed { error: reason() },
                None,
                Some(Unadmission::Uncounted),
                [Settled::Unclear, Settled::Unclear],
            ),
        ];
        let measured: Vec<Vec<Settled>> = cases
            .iter()
            .map(|(outcome, output, unadmitted, _)| {
                settled(
                    &chosen.chosen,
                    &Ended {
                        outcome,
                        output: *output,
                        unadmitted: *unadmitted,
                        receipts: vec![],
                    },
                )
                .into_iter()
                .map(|advisory| advisory.state)
                .collect()
            })
            .collect();
        let expected: Vec<Vec<Settled>> = cases
            .into_iter()
            .map(|(_, _, _, states)| states.to_vec())
            .collect();
        assert_eq!(
            measured, expected,
            "a group that clears writes no row, a group still open writes a row for each advisory, and an unknown end writes none"
        );
    }

    #[test]
    fn every_labelled_row_is_in_filings_and_a_row_without_a_receipt_is_refused() {
        let chosen = two();
        let mixed = finished(&chosen, [true, false]);
        let advisories = settled(
            &chosen.chosen,
            &Ended {
                outcome: &RunOutcome::Completed,
                output: Some(&mixed),
                unadmitted: None,
                receipts: vec![("CVE-2026-0001".to_string(), "SEC-7".to_string())],
            },
        );
        let sweep = Sweep {
            findings: chosen.findings,
            advisories,
            outcome: RunOutcome::Completed,
            filing: Some((
                TicketFiling {
                    project_key: "SEC".to_string(),
                    issue_type: "Task".to_string(),
                    ledger_issue: "SEC-1".to_string(),
                },
                "icecube".to_string(),
            )),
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
            ],
            "2 rows of 2 advisories: each is in filings.json, and a missing receipt is refused"
        );
        assert_eq!(sweep.verdicts().unwrap().len(), 2);
    }

    #[test]
    fn a_refused_group_whose_every_advisory_has_its_row_and_ticket_concludes_as_legacy() {
        let chosen = two();
        let refused = RunOutcome::Rejected {
            findings: vec![Published::of("the review refused the candidate")],
        };
        let both = finished(&chosen, [true, true]);
        let ended = |receipts| Ended {
            outcome: &refused,
            output: Some(&both),
            unadmitted: None,
            receipts,
        };
        let recorded = settled(&chosen.chosen, &ended(vec![]));
        let partly = {
            let mut partly = recorded.clone();
            partly[1].state = Settled::Unclear;
            partly
        };
        let asked: Vec<Advisory> = recorded
            .iter()
            .cloned()
            .map(|mut advisory| {
                advisory.state = Settled::Asked;
                advisory.note = "which release?".to_string();
                advisory
            })
            .collect();
        let waiting = RunOutcome::Suspended {
            reason: Published::of("needs_input"),
        };
        let unresolved = RunOutcome::Suspended {
            reason: Published::of("unresolved_effect"),
        };
        assert_eq!(
            [
                concluded(&refused, &recorded),
                concluded(&refused, &partly),
                concluded(&refused, &[]),
                concluded(&RunOutcome::Completed, &partly),
                concluded(&waiting, &asked),
                concluded(&unresolved, &asked),
            ],
            [
                RunOutcome::Completed,
                refused.clone(),
                refused.clone(),
                RunOutcome::Completed,
                RunOutcome::Rejected {
                    findings: vec![Published::of("which release?")],
                },
                unresolved.clone(),
            ],
            "every advisory with its row concludes a refused sweep; one without keeps the rejection; a question ends the sweep rejected, as legacy"
        );
    }

    #[test]
    fn one_advisory_in_two_packages_writes_a_row_for_each_and_one_ticket() {
        let chosen = selected(
            &ScanReport {
                document: serde_json::json!({
                    "status": {"state": "SUCCESS"},
                    "result": {
                        "libraries": [
                            {"name": "example.com/lib", "version": "v1.0.0", "vulnerabilities": [advisory("CVE-2026-0001")]},
                            {"name": "example.com/other", "version": "v2.0.0", "vulnerabilities": [advisory("CVE-2026-0001")]},
                        ],
                        "osPackages": [],
                    },
                }),
                scanner_version: String::new(),
                image_digest: String::new(),
            },
            &high(),
            5,
        )
        .unwrap();
        assert_eq!(
            chosen.chosen.len(),
            2,
            "one advisory, two packages, two findings"
        );
        let refused = serde_json::to_value(Repaired::Rejected(Box::new(Refused {
            findings: chosen.chosen.iter().map(Finding::of).collect(),
            reason: "the check refused it".to_string(),
            tracker: tracker(),
            counted: None,
        })))
        .unwrap();
        let rejected = RunOutcome::Rejected {
            findings: vec![Published::of("the check refused it")],
        };
        let advisories = settled(
            &chosen.chosen,
            &Ended {
                outcome: &rejected,
                output: Some(&refused),
                unadmitted: None,
                receipts: vec![("CVE-2026-0001".to_string(), "SEC-9".to_string())],
            },
        );
        let sweep = Sweep {
            findings: chosen.findings,
            advisories,
            outcome: RunOutcome::Completed,
            filing: Some((
                TicketFiling {
                    project_key: "SEC".to_string(),
                    issue_type: "Task".to_string(),
                    ledger_issue: "SEC-1".to_string(),
                },
                "icecube".to_string(),
            )),
        };
        assert_eq!(
            sweep.verdicts().unwrap().len(),
            2,
            "a row for each finding, as legacy"
        );
        assert_eq!(
            sweep.filed().unwrap().attempted().map(<[TicketFiled]>::len),
            Some(1),
            "one ticket for the one advisory, as legacy"
        );
    }
}
