use crate::effect::{build, DynEffect, EffectError, Executor, StepParams};
use crate::factory::record_authority::UpdateRecord;
use crate::github::{
    EnsureBranchPublished, EnsureCheckRequested, EnsurePullRequest, EnsurePullRequestBody,
    EnsurePullRequestReady,
};
use crate::human::PublishDecisionRequest;
use crate::jira::file_verdict::FileVerdict;
use crate::jira::{AddComment, LinkPullRequest, TransitionIssue};
use crate::ledger::AppendRecords;
use fiddle_core::{
    EffectName, HumanDecisionRequirement, ENSURE_CHECK_REQUESTED, ENSURE_PULL_REQUEST,
    ENSURE_PULL_REQUEST_BODY, ENSURE_PULL_REQUEST_READY, PUBLISH_DECISION_REQUEST,
    PULL_REQUEST_ANSWERED,
};
use std::sync::OnceLock;

pub type Construct = fn(&Executor<'_>, &StepParams) -> Result<Box<dyn DynEffect>, EffectError>;

#[derive(Clone, Copy, Debug)]
pub struct EffectDescriptor {
    pub name: &'static str,
    pub minimum: HumanDecisionRequirement,
    pub construct: Construct,
}

impl PartialEq for EffectDescriptor {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.minimum == other.minimum
            && std::ptr::fn_addr_eq(self.construct, other.construct)
    }
}

impl Eq for EffectDescriptor {}

#[derive(Clone, Debug, thiserror::Error, Eq, PartialEq)]
pub enum RegistryError {
    #[error("`{name}` is already an effect this build performs")]
    Duplicate { name: String },
    #[error("`{name}` is not an effect name, so no document could spell it")]
    Unspellable { name: String },
    #[error("the registry already holds {held} installed effects and is closed")]
    AlreadyInstalled { held: usize },
}

pub const BUILT_IN: &[EffectDescriptor] = &[
    EnsureBranchPublished::descriptor(),
    EffectDescriptor {
        name: ENSURE_PULL_REQUEST,
        minimum: HumanDecisionRequirement::Automatic,
        construct: build::<EnsurePullRequest>,
    },
    EffectDescriptor {
        name: ENSURE_CHECK_REQUESTED,
        minimum: HumanDecisionRequirement::Automatic,
        construct: build::<EnsureCheckRequested>,
    },
    EffectDescriptor {
        name: PUBLISH_DECISION_REQUEST,
        minimum: HumanDecisionRequirement::Automatic,
        construct: build::<PublishDecisionRequest>,
    },
    EffectDescriptor {
        name: ENSURE_PULL_REQUEST_READY,
        minimum: HumanDecisionRequirement::Human,
        construct: build::<EnsurePullRequestReady>,
    },
    EffectDescriptor {
        name: ENSURE_PULL_REQUEST_BODY,
        minimum: HumanDecisionRequirement::Automatic,
        construct: build::<EnsurePullRequestBody>,
    },
    EffectDescriptor {
        name: PULL_REQUEST_ANSWERED,
        minimum: HumanDecisionRequirement::Automatic,
        construct: build::<crate::github::AnswerPullRequest>,
    },
    FileVerdict::descriptor(),
    AddComment::descriptor(),
    TransitionIssue::descriptor(),
    LinkPullRequest::descriptor(),
    AppendRecords::descriptor(),
    UpdateRecord::descriptor(),
];

static EXTRA: OnceLock<&'static [EffectDescriptor]> = OnceLock::new();

pub fn install(extra: &'static [EffectDescriptor]) -> Result<(), RegistryError> {
    admissible(extra)?;
    EXTRA
        .set(extra)
        .map_err(|_| RegistryError::AlreadyInstalled {
            held: extension().len(),
        })
}

pub fn registered() -> Vec<&'static EffectDescriptor> {
    all(extension()).collect()
}

pub fn describe(name: &EffectName) -> Option<&'static EffectDescriptor> {
    find(name, extension())
}

pub fn resolve(name: &EffectName) -> Option<Construct> {
    describe(name).map(|descriptor| descriptor.construct)
}

fn extension() -> &'static [EffectDescriptor] {
    EXTRA.get().copied().unwrap_or(&[])
}

fn all(extra: &'static [EffectDescriptor]) -> impl Iterator<Item = &'static EffectDescriptor> {
    BUILT_IN.iter().chain(extra.iter())
}

fn find(
    name: &EffectName,
    extra: &'static [EffectDescriptor],
) -> Option<&'static EffectDescriptor> {
    all(extra).find(|descriptor| descriptor.name == name.as_str())
}

fn admissible(extra: &[EffectDescriptor]) -> Result<(), RegistryError> {
    let mut seen = std::collections::BTreeSet::new();
    for descriptor in extra {
        if EffectName::parse(descriptor.name).is_err() {
            return Err(RegistryError::Unspellable {
                name: descriptor.name.to_string(),
            });
        }
        let taken = BUILT_IN.iter().any(|held| held.name == descriptor.name);
        if taken || !seen.insert(descriptor.name) {
            return Err(RegistryError::Duplicate {
                name: descriptor.name.to_string(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::IntegrationOperation;
    use crate::github::{
        EnsureBranchPublished, EnsureCheckRequested, EnsurePullRequest, EnsurePullRequestBody,
        EnsurePullRequestReady,
    };
    use crate::human::PublishDecisionRequest;
    use fiddle_core::{
        DecisionBinding, DecisionRequestId, EffectId, EffectName, HumanDecisionRequest,
        HumanDecisionRequirement, PayloadHash, ENSURE_BRANCH_PUBLISHED, ENSURE_CHECK_REQUESTED,
        ENSURE_PULL_REQUEST, ENSURE_PULL_REQUEST_BODY, ENSURE_PULL_REQUEST_READY,
        JIRA_COMMENT_ADDED, JIRA_ISSUE_FILED, JIRA_ISSUE_TRANSITIONED, JIRA_PULL_REQUEST_LINKED,
        PUBLISH_CHANGE, PUBLISH_DECISION_REQUEST,
    };

    fn unshipped(
        _executor: &Executor<'_>,
        _params: &StepParams,
    ) -> Result<Box<dyn DynEffect>, EffectError> {
        Err(EffectError::Unbuildable {
            kind: EffectName::shipped("jira.transition"),
            reason: "an extension in this test declares a name and ships no operation".to_string(),
        })
    }

    fn branch_op() -> EnsureBranchPublished {
        EnsureBranchPublished::new(
            "acme/widget".to_string(),
            "fiddle/abc".to_string(),
            "deadbeef".to_string(),
        )
    }

    fn pull_op() -> EnsurePullRequest {
        EnsurePullRequest::new(
            "acme/widget".to_string(),
            "acme".to_string(),
            "fiddle/abc".to_string(),
            "main".to_string(),
            "a title".to_string(),
            "a body".to_string(),
            false,
        )
    }

    fn check_op() -> EnsureCheckRequested {
        EnsureCheckRequested::new(
            "acme/widget".to_string(),
            "ci.yml".to_string(),
            "fiddle/abc".to_string(),
            "acme/widget",
            "beans:w-1",
        )
    }

    fn request_op() -> PublishDecisionRequest {
        PublishDecisionRequest::new(
            "acme/widget".to_string(),
            7,
            HumanDecisionRequest {
                invocation_ref: "beans:w-1".to_string(),
                work_ref: None,
                capability: PUBLISH_CHANGE,
                binding: DecisionBinding {
                    request: DecisionRequestId("0000000000000000".to_string()),
                    effect: EffectId("0000000000000000".to_string()),
                    payload: PayloadHash("0000000000000000".to_string()),
                    head_sha: "deadbeef".to_string(),
                },
                question: "may this proceed".to_string(),
                rationale: "because".to_string(),
                risks: Vec::new(),
                alternatives: Vec::new(),
                evidence: Vec::new(),
            },
        )
    }

    fn ready_op() -> EnsurePullRequestReady {
        EnsurePullRequestReady::new("acme/widget".to_string(), 7, "deadbeef".to_string())
    }

    fn body_op() -> EnsurePullRequestBody {
        EnsurePullRequestBody::new("acme/widget".to_string(), 7, "a body".to_string())
    }

    fn answer_op() -> crate::github::AnswerPullRequest {
        crate::github::AnswerPullRequest::new(
            "acme/widget".to_string(),
            7,
            crate::github::answer::reply("already here", &crate::github::Answered::default()),
        )
        .expect("a reply that carries its marker builds")
    }

    fn append_op() -> AppendRecords {
        AppendRecords::new(
            "http://127.0.0.1:9",
            crate::ledger::WriteBatch::new(Vec::new()).unwrap(),
            std::sync::Arc::new(
                crate::ledger::LedgerClient::new(
                    "http://127.0.0.1:9",
                    "a-token",
                    std::time::Duration::from_secs(1),
                )
                .unwrap(),
            ),
            None,
        )
        .unwrap()
    }

    fn record_op() -> UpdateRecord {
        let invocation = "jira:ACME-7"
            .parse::<fiddle_core::InvocationRef>()
            .expect("the fixture invocation parses");
        let work = fiddle_core::WorkKey::derive("acme", &invocation)
            .expect("the fixture work key derives");
        UpdateRecord::bound(
            format!("refs/fiddle/records/fiddle/meta/{}", work.as_str()),
            &work,
            None,
            "0".repeat(64),
            "fiddle/meta",
            std::path::Path::new("/work/acme"),
            "/remotes/acme.git".to_string(),
        )
    }

    const OBSERVED_REVISION: &str = "2026-08-26T09:15:00Z";

    fn verdict_op() -> FileVerdict {
        FileVerdict::new(
            "CVE-2025-1".to_string(),
            "high".to_string(),
            "libwidget".to_string(),
            "no upstream fix".to_string(),
            "legacy".to_string(),
            "ACME".to_string(),
            "Task".to_string(),
            "ACME-1".to_string(),
            "fx-abc123".to_string(),
        )
    }

    fn comment_op() -> AddComment {
        AddComment::new(
            "ACME-7".to_string(),
            OBSERVED_REVISION,
            "a comment".to_string(),
            "acme/widget",
            "beans:w-1",
        )
        .expect("the fixture revision is one this build can read")
    }

    fn transition_op() -> TransitionIssue {
        TransitionIssue::new("ACME-7", OBSERVED_REVISION, "In Review")
            .expect("the fixture revision is one this build can read")
    }

    fn link_op() -> LinkPullRequest {
        LinkPullRequest::new(
            "ACME-7".to_string(),
            OBSERVED_REVISION,
            "acme/widget".to_string(),
            7,
            "acme/widget",
            "beans:w-1",
        )
        .expect("the fixture revision is one this build can read")
    }

    #[test]
    fn every_registered_name_is_unique_and_parses() {
        let mut seen = std::collections::BTreeSet::new();
        for descriptor in BUILT_IN {
            assert!(
                EffectName::parse(descriptor.name).is_ok(),
                "{} is unspellable",
                descriptor.name
            );
            assert!(
                seen.insert(descriptor.name),
                "{} is registered twice",
                descriptor.name
            );
        }
        assert_eq!(seen.len(), BUILT_IN.len());
    }

    const PINNED_MINIMUMS: &[(&str, HumanDecisionRequirement)] = &[
        (
            "ensure_branch_published",
            HumanDecisionRequirement::Automatic,
        ),
        ("ensure_pull_request", HumanDecisionRequirement::Automatic),
        (
            "ensure_check_requested",
            HumanDecisionRequirement::Automatic,
        ),
        (
            "publish_decision_request",
            HumanDecisionRequirement::Automatic,
        ),
        ("ensure_pull_request_ready", HumanDecisionRequirement::Human),
        (
            "ensure_pull_request_body",
            HumanDecisionRequirement::Automatic,
        ),
        ("pull_request_answered", HumanDecisionRequirement::Automatic),
        ("jira.issue_filed", HumanDecisionRequirement::Automatic),
        ("jira.comment_added", HumanDecisionRequirement::Automatic),
        (
            "jira.issue_transitioned",
            HumanDecisionRequirement::Automatic,
        ),
        (
            "jira.pull_request_linked",
            HumanDecisionRequirement::Automatic,
        ),
        (
            "ledger.records_appended",
            HumanDecisionRequirement::Automatic,
        ),
        (
            "factory.record_updated",
            HumanDecisionRequirement::Automatic,
        ),
    ];

    fn pinned(name: &str) -> HumanDecisionRequirement {
        PINNED_MINIMUMS
            .iter()
            .find(|(spelled, _)| *spelled == name)
            .map(|(_, minimum)| *minimum)
            .unwrap_or_else(|| panic!("`{name}` is a spelling PINNED_MINIMUMS does not hold"))
    }

    #[test]
    fn the_registry_holds_exactly_the_thirteen_this_build_ships() {
        let held: Vec<(&str, HumanDecisionRequirement)> =
            BUILT_IN.iter().map(|d| (d.name, d.minimum)).collect();
        assert_eq!(
            held,
            PINNED_MINIMUMS.to_vec(),
            "the spelling and the judgment are written as literal data in PINNED_MINIMUMS and \
             nowhere near the `#[effect(...)]` attribute that generates both, so a changed \
             attribute reds here rather than migrating an identity in silence"
        );
    }

    #[test]
    fn lookup_refuses_a_name_no_descriptor_holds() {
        assert!(describe(&EffectName::parse("jira.transition").unwrap()).is_none());
        assert!(describe(&EffectName::parse(ENSURE_PULL_REQUEST).unwrap()).is_some());
    }

    #[test]
    fn with_nothing_installed_the_registry_is_exactly_the_built_ins() {
        assert_eq!(registered().len(), BUILT_IN.len());
        assert!(
            !BUILT_IN.is_empty(),
            "an empty built-in list satisfies the line above vacuously"
        );
    }

    #[test]
    fn an_extra_effect_reusing_a_built_in_name_is_refused() {
        static CLASH: &[EffectDescriptor] = &[EffectDescriptor {
            name: ENSURE_PULL_REQUEST,
            minimum: HumanDecisionRequirement::Automatic,
            construct: unshipped,
        }];
        assert_eq!(
            install(CLASH),
            Err(RegistryError::Duplicate {
                name: ENSURE_PULL_REQUEST.to_string()
            })
        );
    }

    static JIRA: &[EffectDescriptor] = &[
        EffectDescriptor {
            name: "jira.transition",
            minimum: HumanDecisionRequirement::Human,
            construct: unshipped,
        },
        EffectDescriptor {
            name: "jira.comment",
            minimum: HumanDecisionRequirement::Automatic,
            construct: unshipped,
        },
    ];

    #[test]
    fn an_admissible_extension_is_answered_beside_the_built_ins() {
        assert_eq!(admissible(JIRA), Ok(()));
        assert_eq!(all(JIRA).count(), BUILT_IN.len() + JIRA.len());
        let found = find(&EffectName::parse("jira.transition").unwrap(), JIRA)
            .expect("an admitted extra is answered");
        assert_eq!(found.minimum, HumanDecisionRequirement::Human);
        assert!(
            find(&EffectName::parse(ENSURE_PULL_REQUEST).unwrap(), JIRA).is_some(),
            "and an extension does not displace a built-in"
        );
        assert!(find(&EffectName::parse("jira.assign").unwrap(), JIRA).is_none());
    }

    #[test]
    fn an_extension_that_repeats_itself_is_refused() {
        static TWICE: &[EffectDescriptor] = &[
            EffectDescriptor {
                name: "jira.comment",
                minimum: HumanDecisionRequirement::Automatic,
                construct: unshipped,
            },
            EffectDescriptor {
                name: "jira.comment",
                minimum: HumanDecisionRequirement::Human,
                construct: unshipped,
            },
        ];
        assert_eq!(
            admissible(TWICE),
            Err(RegistryError::Duplicate {
                name: "jira.comment".to_string()
            })
        );
    }

    #[test]
    fn an_extension_no_document_could_spell_is_refused() {
        static SHOUTED: &[EffectDescriptor] = &[EffectDescriptor {
            name: "Jira.Transition",
            minimum: HumanDecisionRequirement::Automatic,
            construct: unshipped,
        }];
        assert_eq!(
            admissible(SHOUTED),
            Err(RegistryError::Unspellable {
                name: "Jira.Transition".to_string()
            })
        );
    }

    #[test]
    fn no_operation_declares_a_minimum_its_descriptor_does_not() {
        let cases: Vec<(&str, HumanDecisionRequirement)> = vec![
            (ENSURE_BRANCH_PUBLISHED, branch_op().minimum()),
            (ENSURE_PULL_REQUEST, pull_op().minimum()),
            (ENSURE_CHECK_REQUESTED, check_op().minimum()),
            (PUBLISH_DECISION_REQUEST, request_op().minimum()),
            (ENSURE_PULL_REQUEST_READY, ready_op().minimum()),
            (ENSURE_PULL_REQUEST_BODY, body_op().minimum()),
            (PULL_REQUEST_ANSWERED, answer_op().minimum()),
            (JIRA_ISSUE_FILED, verdict_op().minimum()),
            (JIRA_COMMENT_ADDED, comment_op().minimum()),
            (JIRA_ISSUE_TRANSITIONED, transition_op().minimum()),
            (JIRA_PULL_REQUEST_LINKED, link_op().minimum()),
            (crate::ledger::RECORDS_APPENDED, append_op().minimum()),
            (
                crate::factory::record_authority::RECORD_UPDATED,
                record_op().minimum(),
            ),
        ];
        assert_eq!(
            cases.len(),
            BUILT_IN.len(),
            "an effect was added without a case here"
        );
        assert_eq!(
            PINNED_MINIMUMS.len(),
            BUILT_IN.len(),
            "an effect was added without a pinned minimum"
        );
        for (name, declared) in cases {
            let descriptor =
                describe(&EffectName::parse(name).unwrap()).expect("a shipped name is registered");
            let pinned = pinned(name);
            assert_eq!(
                declared, pinned,
                "{name} answers a minimum PINNED_MINIMUMS does not hold. PINNED_MINIMUMS is \
                 hand-written, and no `#[effect(...)]` attribute writes it. A derived operation \
                 answers `Self::descriptor().minimum`, so it cannot pass this line by agreeing \
                 with itself."
            );
            assert_eq!(
                descriptor.minimum, pinned,
                "{name} has a descriptor minimum PINNED_MINIMUMS does not hold"
            );
        }
    }
}
