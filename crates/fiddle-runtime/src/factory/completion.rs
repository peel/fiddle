use std::collections::BTreeSet;

use fiddle_core::{Digest, Observation, Published, RunOutcome};

use super::artifact::{ArtifactRef, ObjectId};
use super::evaluation::{Evaluated, EvaluationBinding, Verdict};

#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    serde::Serialize,
    crate::effect::VariantCount,
)]
#[serde(rename_all = "snake_case")]
pub enum Milestone {
    Produced,
    Evaluated,
    Published,
    Verified,
    Integrated,
}

impl Milestone {
    pub const ALL: [Milestone; Milestone::VARIANT_COUNT] = [
        Milestone::Produced,
        Milestone::Evaluated,
        Milestone::Published,
        Milestone::Verified,
        Milestone::Integrated,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Milestone::Produced => "produced",
            Milestone::Evaluated => "evaluated",
            Milestone::Published => "published",
            Milestone::Verified => "verified",
            Milestone::Integrated => "integrated",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Verification {
    pub workflow: String,
    pub config: Digest,
    pub rules: Vec<String>,
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum DeclarationError {
    #[error(
        "a capability that completes at {} names no required checks, so no check could verify it",
        .0.as_str()
    )]
    Unverifiable(Milestone),

    #[error(
        "a capability that completes at {} names required checks it never waits for",
        .0.as_str()
    )]
    Unawaited(Milestone),

    #[error("the required check `{0}` is named more than once")]
    Duplicate(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Declared {
    milestone: Milestone,
    verification: Option<Verification>,
}

impl Declared {
    pub fn new(
        milestone: Milestone,
        verification: Option<Verification>,
    ) -> Result<Declared, DeclarationError> {
        let verifies = milestone >= Milestone::Verified;
        match &verification {
            None if verifies => return Err(DeclarationError::Unverifiable(milestone)),
            Some(_) if !verifies => return Err(DeclarationError::Unawaited(milestone)),
            Some(declared) if declared.rules.is_empty() => {
                return Err(DeclarationError::Unverifiable(milestone))
            }
            Some(declared) => {
                let mut seen = BTreeSet::new();
                if let Some(twice) = declared.rules.iter().find(|rule| !seen.insert(*rule)) {
                    return Err(DeclarationError::Duplicate(twice.clone()));
                }
            }
            None => {}
        }
        Ok(Declared {
            milestone,
            verification,
        })
    }

    pub fn milestone(&self) -> Milestone {
        self.milestone
    }

    pub fn verification(&self) -> Option<&Verification> {
        self.verification.as_ref()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunState {
    Passed,
    Pending,
    Interrupted,
    Unrecognized,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckRun {
    pub name: String,
    pub head: ObjectId,
    pub workflow: String,
    pub state: RunState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckRuns {
    pub config: Digest,
    pub runs: Vec<CheckRun>,
}

#[derive(Clone, Copy, Debug)]
pub struct Evaluation<'a> {
    pub binding: &'a EvaluationBinding,
    pub verdict: &'a Verdict,
}

impl<'a> From<&'a Evaluated> for Evaluation<'a> {
    fn from(evaluated: &'a Evaluated) -> Evaluation<'a> {
        Evaluation {
            binding: &evaluated.binding,
            verdict: &evaluated.verdict,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Publication {
    pub candidate: ArtifactRef,
    pub head: ObjectId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Integration {
    pub head: ObjectId,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Evidence<'a> {
    pub candidate: Option<&'a ArtifactRef>,
    pub evaluation: Option<Evaluation<'a>>,
    pub publication: Option<&'a Publication>,
    pub checks: Option<&'a Observation<CheckRuns>>,
    pub integration: Option<&'a Integration>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct Rules {
    pub passed: Vec<String>,
    pub pending: Vec<String>,
    pub stale: Vec<String>,
    pub missing: Vec<String>,
    pub interrupted: Vec<String>,
    pub unrecognized: Vec<String>,
    pub failed: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum Reason {
    NotProduced,
    NotEvaluated,
    EvaluationUnbound,
    CandidateRejected { failed: Vec<String> },
    ReviewUnsatisfied,
    NotPublished,
    PublicationUnbound,
    ChecksUnobserved,
    ChecksUnreadable,
    ChecksConfigChanged,
    ChecksFailed(Rules),
    ChecksUnrecognized(Rules),
    ChecksInterrupted(Rules),
    AwaitingChecks(Rules),
    ChecksStale(Rules),
    ChecksMissing(Rules),
    AwaitingIntegration,
    IntegrationUnbound,
}

impl Reason {
    pub fn code(&self) -> &'static str {
        match self {
            Reason::NotProduced => "not_produced",
            Reason::NotEvaluated => "not_evaluated",
            Reason::EvaluationUnbound => "evaluation_unbound",
            Reason::CandidateRejected { .. } => "candidate_rejected",
            Reason::ReviewUnsatisfied => "review_unsatisfied",
            Reason::NotPublished => "not_published",
            Reason::PublicationUnbound => "publication_unbound",
            Reason::ChecksUnobserved => "checks_unobserved",
            Reason::ChecksUnreadable => "checks_unreadable",
            Reason::ChecksConfigChanged => "checks_config_changed",
            Reason::ChecksFailed(_) => "checks_failed",
            Reason::ChecksUnrecognized(_) => "checks_unrecognized",
            Reason::ChecksInterrupted(_) => "checks_interrupted",
            Reason::AwaitingChecks(_) => "awaiting_checks",
            Reason::ChecksStale(_) => "checks_stale",
            Reason::ChecksMissing(_) => "checks_missing",
            Reason::AwaitingIntegration => "awaiting_integration",
            Reason::IntegrationUnbound => "integration_unbound",
        }
    }

    fn named(&self) -> &[String] {
        match self {
            Reason::CandidateRejected { failed } => failed,
            Reason::ChecksFailed(rules) => &rules.failed,
            Reason::ChecksUnrecognized(rules) => &rules.unrecognized,
            Reason::ChecksInterrupted(rules) => &rules.interrupted,
            Reason::AwaitingChecks(rules) => &rules.pending,
            Reason::ChecksStale(rules) => &rules.stale,
            Reason::ChecksMissing(rules) => &rules.missing,
            Reason::NotProduced
            | Reason::NotEvaluated
            | Reason::EvaluationUnbound
            | Reason::ReviewUnsatisfied
            | Reason::NotPublished
            | Reason::PublicationUnbound
            | Reason::ChecksUnobserved
            | Reason::ChecksUnreadable
            | Reason::ChecksConfigChanged
            | Reason::AwaitingIntegration
            | Reason::IntegrationUnbound => &[],
        }
    }

    fn published(&self) -> Published {
        match self.named() {
            [] => Published::of(self.code()),
            named => Published::of(format!("{}: {}", self.code(), named.join(", "))),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Completion {
    declared: Milestone,
    reached: Option<Milestone>,
    complete: bool,
    reason: Option<Reason>,
}

impl Completion {
    fn complete(declared: Milestone) -> Completion {
        Completion {
            declared,
            reached: Some(declared),
            complete: true,
            reason: None,
        }
    }

    fn incomplete(declared: Milestone, reached: Option<Milestone>, reason: Reason) -> Completion {
        Completion {
            declared,
            reached,
            complete: false,
            reason: Some(reason),
        }
    }

    pub fn declared(&self) -> Milestone {
        self.declared
    }

    pub fn reached(&self) -> Option<Milestone> {
        self.reached
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn reason(&self) -> Option<&Reason> {
        self.reason.as_ref()
    }

    pub fn outcome(&self) -> RunOutcome {
        let Some(reason) = &self.reason else {
            return RunOutcome::Completed;
        };
        let published = reason.published();
        match reason {
            Reason::AwaitingChecks(_)
            | Reason::ChecksInterrupted(_)
            | Reason::ChecksStale(_)
            | Reason::ChecksMissing(_)
            | Reason::AwaitingIntegration => RunOutcome::Suspended { reason: published },
            Reason::ChecksUnreadable => RunOutcome::Retryable { reason: published },
            Reason::CandidateRejected { .. }
            | Reason::ReviewUnsatisfied
            | Reason::ChecksFailed(_) => RunOutcome::Rejected {
                findings: vec![published],
            },
            Reason::NotProduced
            | Reason::NotEvaluated
            | Reason::EvaluationUnbound
            | Reason::NotPublished
            | Reason::PublicationUnbound
            | Reason::ChecksUnobserved
            | Reason::ChecksConfigChanged
            | Reason::ChecksUnrecognized(_)
            | Reason::IntegrationUnbound => RunOutcome::Failed { error: published },
        }
    }
}

pub fn assess(declared: &Declared, evidence: &Evidence<'_>) -> Completion {
    let milestone = declared.milestone();
    let stop = |reached: Option<Milestone>, reason: Reason| {
        Completion::incomplete(milestone, reached, reason)
    };

    let Some(candidate) = evidence.candidate else {
        return stop(None, Reason::NotProduced);
    };
    if milestone == Milestone::Produced {
        return Completion::complete(milestone);
    }

    let Some(evaluation) = evidence.evaluation else {
        return stop(Some(Milestone::Produced), Reason::NotEvaluated);
    };
    if &evaluation.binding.candidate != candidate {
        return stop(Some(Milestone::Produced), Reason::EvaluationUnbound);
    }
    match evaluation.verdict {
        Verdict::Accepted => {}
        Verdict::Rejected { failed } => {
            return stop(
                Some(Milestone::Produced),
                Reason::CandidateRejected {
                    failed: failed.clone(),
                },
            )
        }
        Verdict::Unsatisfied => return stop(Some(Milestone::Produced), Reason::ReviewUnsatisfied),
    }
    if milestone == Milestone::Evaluated {
        return Completion::complete(milestone);
    }

    let Some(publication) = evidence.publication else {
        return stop(Some(Milestone::Evaluated), Reason::NotPublished);
    };
    if &publication.candidate != candidate {
        return stop(Some(Milestone::Evaluated), Reason::PublicationUnbound);
    }
    if milestone == Milestone::Published {
        return Completion::complete(milestone);
    }

    let published = Some(Milestone::Published);
    let Some(verification) = declared.verification() else {
        return stop(published, Reason::ChecksUnobserved);
    };
    let observed = match evidence.checks {
        None | Some(Observation::NotApplicable { .. }) => {
            return stop(published, Reason::ChecksUnobserved)
        }
        Some(Observation::Unavailable { .. }) => return stop(published, Reason::ChecksUnreadable),
        Some(Observation::Available { value, .. }) => value,
    };
    if observed.config != verification.config {
        return stop(published, Reason::ChecksConfigChanged);
    }
    if let Some(reason) = unverified(required(verification, observed, &publication.head)) {
        return stop(published, reason);
    }
    if milestone == Milestone::Verified {
        return Completion::complete(milestone);
    }

    let verified = Some(Milestone::Verified);
    match evidence.integration {
        None => stop(verified, Reason::AwaitingIntegration),
        Some(integration) if integration.head != publication.head => {
            stop(verified, Reason::IntegrationUnbound)
        }
        Some(_) => Completion::complete(milestone),
    }
}

fn unverified(rules: Rules) -> Option<Reason> {
    let reason: fn(Rules) -> Reason = if !rules.failed.is_empty() {
        Reason::ChecksFailed
    } else if !rules.unrecognized.is_empty() {
        Reason::ChecksUnrecognized
    } else if !rules.interrupted.is_empty() {
        Reason::ChecksInterrupted
    } else if !rules.pending.is_empty() {
        Reason::AwaitingChecks
    } else if !rules.stale.is_empty() {
        Reason::ChecksStale
    } else if !rules.missing.is_empty() {
        Reason::ChecksMissing
    } else {
        return None;
    };
    Some(reason(rules))
}

fn required(verification: &Verification, observed: &CheckRuns, head: &ObjectId) -> Rules {
    let mut rules = Rules::default();
    for rule in &verification.rules {
        let named: Vec<&CheckRun> = observed
            .runs
            .iter()
            .filter(|run| &run.name == rule && run.workflow == verification.workflow)
            .collect();
        let exact: Vec<RunState> = named
            .iter()
            .filter(|run| &run.head == head)
            .map(|run| run.state)
            .collect();
        let bucket = match exact.as_slice() {
            [] if named.is_empty() => &mut rules.missing,
            [] => &mut rules.stale,
            states if states.contains(&RunState::Failed) => &mut rules.failed,
            states if states.contains(&RunState::Unrecognized) => &mut rules.unrecognized,
            states if states.contains(&RunState::Interrupted) => &mut rules.interrupted,
            states if states.contains(&RunState::Pending) => &mut rules.pending,
            _ => &mut rules.passed,
        };
        bucket.push(rule.clone());
    }
    rules
}
