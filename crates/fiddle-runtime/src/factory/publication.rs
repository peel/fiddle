use fiddle_core::{
    EffectName, ENSURE_BRANCH_PUBLISHED, ENSURE_CHECK_REQUESTED, ENSURE_PULL_REQUEST,
    JIRA_COMMENT_ADDED, JIRA_ISSUE_TRANSITIONED, JIRA_PULL_REQUEST_LINKED,
};
use serde_json::Value;

use super::claim::{Delivery, Inspection};
use super::effect_delivery::{Barrier, ByClaim, Fault, Grant, GrantView};
use super::legacy::{DestinationFacts, Held, Legacy, LegacyIdentity, ShortRef};
use super::runner::{ClaimedDestination, Delivered, DeliveryClass, TailEffect, TailStep};
use crate::effect::{
    AdapterError, EffectContext, EffectError, EffectOutcome, EffectPhase, IntegrationOperation,
    ObservedState, ReadRetry, RetryAdvice,
};
use crate::github::checks::EnsureCheckRequested;
use crate::github::pulls::EnsurePullRequest;
use crate::github::refs::EnsureBranchPublished;
use crate::github::{encode, GhError};
use crate::jira::canonical_revision;
use crate::jira::comment::carries_a_marker_fiddle_writes;
use crate::jira::{AddComment, JiraHttp, LinkPullRequest, TransitionIssue};
use std::time::Duration;

pub const BRANCH_SEGMENT: &str = "branch";

pub const PULL_REQUEST_SEGMENT: &str = "pull-request";

pub const CHECK_SEGMENT: &str = "check";

pub const LINK_SEGMENT: &str = "tracker-link";

pub const TRANSITION_SEGMENT: &str = "transition";

pub const NOTE_SEGMENT: &str = "tracker-note";

const OPEN: &str = "open";

const LINKED_BY_THIS_ACCOUNT: &str = "linked by the account this deployment configures";

const NOTED_BY_THIS_ACCOUNT: &str = "noted by the account this deployment configures";

const UNMOVED: &str = "new";

const PULL_PREFIX: &str = "pull/";

const COMMENT_PREFIX: &str = "comment/";

const RUN_PREFIX: &str = "run/";

const REQUESTED: &str = "requested";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TicketTarget {
    pub key: String,
    pub updated: String,
    pub reaching: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Publication {
    pub repo: String,
    pub head_owner: String,
    pub branch: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
    pub labels: Vec<String>,
    pub extends: Option<String>,
    pub ticket: Option<TicketTarget>,
    pub check_workflow: Option<String>,
    pub check_reads: Option<CheckReads>,
}

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct CheckReads {
    pub attempts: u32,
    pub initial_ms: u64,
    pub max_ms: u64,
}

impl CheckReads {
    pub const DOCUMENTED: CheckReads = CheckReads {
        attempts: 4,
        initial_ms: 1_000,
        max_ms: 4_000,
    };

    fn read_retry(&self) -> ReadRetry {
        ReadRetry::bounded(
            self.attempts,
            Duration::from_millis(self.initial_ms),
            Duration::from_millis(self.max_ms),
        )
    }
}

pub trait Publishes: Send + Sync + 'static {
    fn publication(delivered: &Delivered<'_>) -> Result<Publication, String>;

    fn requests_a_check(_output: &Value) -> bool {
        true
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackerNote {
    pub key: String,
    pub updated: String,
    pub text: String,
}

pub trait Notes: Send + Sync + 'static {
    fn note(delivered: &Delivered<'_>) -> Result<TrackerNote, String>;
}

pub fn note_tail<N: Notes>() -> Vec<TailStep<'static>> {
    vec![claimed(NOTE_SEGMENT, JIRA_COMMENT_ADDED, &note::<N>)]
}

pub fn tail<P: Publishes>() -> Vec<TailStep<'static>> {
    let mut steps = forge_tail::<P>();
    steps.push(claimed(LINK_SEGMENT, JIRA_PULL_REQUEST_LINKED, &link::<P>));
    steps.push(claimed(
        TRANSITION_SEGMENT,
        JIRA_ISSUE_TRANSITIONED,
        &transition::<P>,
    ));
    steps
}

pub fn checked_tail<P: Publishes>() -> Vec<TailStep<'static>> {
    let mut steps = forge_tail::<P>();
    steps.push(TailStep {
        segment: CHECK_SEGMENT,
        kind: EffectName::shipped(ENSURE_CHECK_REQUESTED),
        delivery: DeliveryClass::Claimed,
        effect: TailEffect::Guarded {
            when: &P::requests_a_check,
            build: &check::<P>,
        },
    });
    steps.push(claimed(LINK_SEGMENT, JIRA_PULL_REQUEST_LINKED, &link::<P>));
    steps.push(claimed(
        TRANSITION_SEGMENT,
        JIRA_ISSUE_TRANSITIONED,
        &transition::<P>,
    ));
    steps
}

pub fn forge_tail<P: Publishes>() -> Vec<TailStep<'static>> {
    vec![
        claimed(BRANCH_SEGMENT, ENSURE_BRANCH_PUBLISHED, &branch::<P>),
        claimed(
            PULL_REQUEST_SEGMENT,
            ENSURE_PULL_REQUEST,
            &pull_request::<P>,
        ),
    ]
}

pub fn branch_tail<P: Publishes>() -> Vec<TailStep<'static>> {
    vec![claimed(
        BRANCH_SEGMENT,
        ENSURE_BRANCH_PUBLISHED,
        &branch::<P>,
    )]
}

type Built = Result<Box<dyn ClaimedDestination>, EffectError>;

fn claimed(
    segment: &'static str,
    kind: &'static str,
    build: &'static (dyn Fn(&Delivered<'_>) -> Built + Send + Sync),
) -> TailStep<'static> {
    TailStep {
        segment,
        kind: EffectName::shipped(kind),
        delivery: DeliveryClass::Claimed,
        effect: TailEffect::Claimed(build),
    }
}

fn unbuilt(kind: &'static str, reason: String) -> EffectError {
    EffectError::Unbuildable {
        kind: EffectName::shipped(kind),
        reason,
    }
}

fn planned<P: Publishes>(
    delivered: &Delivered<'_>,
    kind: &'static str,
) -> Result<Publication, EffectError> {
    P::publication(delivered).map_err(|reason| unbuilt(kind, reason))
}

fn ticket_of(publication: &Publication, kind: &'static str) -> Result<TicketTarget, EffectError> {
    publication.ticket.clone().ok_or_else(|| {
        unbuilt(
            kind,
            "the publication names no ticket, so nothing on a tracker is written".to_string(),
        )
    })
}

fn branch<P: Publishes>(delivered: &Delivered<'_>) -> Built {
    let publication = planned::<P>(delivered, ENSURE_BRANCH_PUBLISHED)?;
    let checkout = delivered
        .checkout
        .ok_or_else(|| {
            "the tail holds no work tree at the accepted candidate, so no branch can carry it"
                .to_string()
        })
        .and_then(|tree| tree.path())
        .map_err(|reason| unbuilt(ENSURE_BRANCH_PUBLISHED, reason))?;
    let operation = EnsureBranchPublished::new(
        publication.repo.clone(),
        publication.branch.clone(),
        delivered.candidate.object.as_str().to_string(),
    );
    let mut context = delivered.context.clone();
    context.work = checkout.to_path_buf();
    let at = branch_at(&publication.branch, delivered.candidate.object.as_str());
    Ok(Box::new(Destination::new(
        operation,
        context,
        delivered,
        &at,
        Holding::Branch {
            repo: publication.repo,
            branch: publication.branch,
            extends: publication.extends,
        },
        "",
    )))
}

fn pull_request<P: Publishes>(delivered: &Delivered<'_>) -> Built {
    let publication = planned::<P>(delivered, ENSURE_PULL_REQUEST)?;
    let operation = EnsurePullRequest::new(
        publication.repo.clone(),
        publication.head_owner.clone(),
        publication.branch.clone(),
        publication.base.clone(),
        publication.title.clone(),
        publication.body.clone(),
        publication.draft,
    )
    .labelled(publication.labels.clone());
    let opened = opened_as(
        OPEN,
        &format!("{}:{}", publication.head_owner, publication.branch),
        &publication.base,
    );
    Ok(Box::new(Destination::new(
        operation,
        delivered.context.clone(),
        delivered,
        &opened,
        Holding::PullRequest {
            repo: publication.repo,
            head_owner: publication.head_owner,
            branch: publication.branch,
            base: publication.base,
            draft: publication.draft,
            labels: publication.labels,
        },
        PULL_PREFIX,
    )))
}

fn earned_pull_request(delivered: &Delivered<'_>) -> Result<u64, EffectError> {
    delivered
        .receipt(PULL_REQUEST_SEGMENT)
        .and_then(|receipt| receipt["receipt"].as_str())
        .and_then(|receipt| receipt.strip_prefix(PULL_PREFIX))
        .and_then(|number| number.parse().ok())
        .ok_or_else(|| {
            unbuilt(
                JIRA_PULL_REQUEST_LINKED,
                "no earlier step of this tail names the pull request it opened, so nothing \
                 can be linked"
                    .to_string(),
            )
        })
}

fn check<P: Publishes>(delivered: &Delivered<'_>) -> Built {
    let publication = planned::<P>(delivered, ENSURE_CHECK_REQUESTED)?;
    let workflow = publication.check_workflow.clone().ok_or_else(|| {
        unbuilt(
            ENSURE_CHECK_REQUESTED,
            "the publication names no workflow, so no check run is requested".to_string(),
        )
    })?;
    let operation = EnsureCheckRequested::new(
        publication.repo.clone(),
        workflow.clone(),
        publication.branch.clone(),
        delivered.project,
        delivered.invocation_ref,
    );
    Ok(Box::new(Destination::new(
        operation,
        delivered.context.clone(),
        delivered,
        REQUESTED,
        Holding::Check {
            repo: publication.repo,
            workflow,
            branch: publication.branch,
            project: delivered.project.to_string(),
            invocation_ref: delivered.invocation_ref.to_string(),
            reads: publication.check_reads.unwrap_or(CheckReads::DOCUMENTED),
        },
        RUN_PREFIX,
    )))
}

fn link<P: Publishes>(delivered: &Delivered<'_>) -> Built {
    let publication = planned::<P>(delivered, JIRA_PULL_REQUEST_LINKED)?;
    let ticket = ticket_of(&publication, JIRA_PULL_REQUEST_LINKED)?;
    let number = earned_pull_request(delivered)?;
    let operation = LinkPullRequest::new(
        ticket.key.clone(),
        &ticket.updated,
        publication.repo.clone(),
        number,
        delivered.project,
        delivered.invocation_ref,
    )
    .map_err(|error| unbuilt(JIRA_PULL_REQUEST_LINKED, error.to_string()))?;
    let marker = operation.marker();
    Ok(Box::new(Destination::new(
        operation,
        delivered.context.clone(),
        delivered,
        LINKED_BY_THIS_ACCOUNT,
        Holding::Link {
            repo: publication.repo,
            issue: ticket.key,
            updated: ticket.updated,
            marker,
            project: delivered.project.to_string(),
            invocation_ref: delivered.invocation_ref.to_string(),
        },
        COMMENT_PREFIX,
    )))
}

fn transition<P: Publishes>(delivered: &Delivered<'_>) -> Built {
    let publication = planned::<P>(delivered, JIRA_ISSUE_TRANSITIONED)?;
    let ticket = ticket_of(&publication, JIRA_ISSUE_TRANSITIONED)?;
    let operation = TransitionIssue::new(&ticket.key, &ticket.updated, &ticket.reaching)
        .map_err(|error| unbuilt(JIRA_ISSUE_TRANSITIONED, error.to_string()))?;
    Ok(Box::new(Destination::new(
        operation,
        delivered.context.clone(),
        delivered,
        &ticket.reaching,
        Holding::Transition {
            issue: ticket.key,
            updated: ticket.updated,
            reaching: ticket.reaching.clone(),
        },
        "",
    )))
}

fn note<N: Notes>(delivered: &Delivered<'_>) -> Built {
    let note = N::note(delivered).map_err(|reason| unbuilt(JIRA_COMMENT_ADDED, reason))?;
    let operation = AddComment::new(
        note.key.clone(),
        &note.updated,
        note.text,
        delivered.project,
        delivered.invocation_ref,
    )
    .map_err(|error| unbuilt(JIRA_COMMENT_ADDED, error.to_string()))?;
    let marker = operation.marker();
    Ok(Box::new(Destination::new(
        operation,
        delivered.context.clone(),
        delivered,
        NOTED_BY_THIS_ACCOUNT,
        Holding::Note {
            issue: note.key,
            updated: note.updated,
            marker,
            project: delivered.project.to_string(),
            invocation_ref: delivered.invocation_ref.to_string(),
        },
        COMMENT_PREFIX,
    )))
}

enum Holding {
    Branch {
        repo: String,
        branch: String,
        extends: Option<String>,
    },
    Check {
        repo: String,
        workflow: String,
        branch: String,
        project: String,
        invocation_ref: String,
        reads: CheckReads,
    },
    PullRequest {
        repo: String,
        head_owner: String,
        branch: String,
        base: String,
        draft: bool,
        labels: Vec<String>,
    },
    Link {
        repo: String,
        issue: String,
        updated: String,
        marker: String,
        project: String,
        invocation_ref: String,
    },
    Transition {
        issue: String,
        updated: String,
        reaching: String,
    },
    Note {
        issue: String,
        updated: String,
        marker: String,
        project: String,
        invocation_ref: String,
    },
}

struct Destination<O> {
    operation: O,
    context: EffectContext,
    identity: LegacyIdentity,
    postcondition: String,
    holding: Holding,
    prefix: &'static str,
}

impl<O: IntegrationOperation + Clone + 'static> Destination<O> {
    fn new(
        operation: O,
        context: EffectContext,
        delivered: &Delivered<'_>,
        postcondition: &str,
        holding: Holding,
        prefix: &'static str,
    ) -> Destination<O> {
        Destination {
            identity: LegacyIdentity {
                project: delivered.project.to_string(),
                invocation_ref: delivered.invocation_ref.to_string(),
                effect: operation.kind(),
                target: operation.target(),
            },
            operation,
            context,
            postcondition: postcondition.to_string(),
            holding,
            prefix,
        }
    }

    fn receipt(&self, state: &O::State) -> String {
        format!("{}{}", self.prefix, state.reference().unwrap_or_default())
    }

    fn read_retry(&self) -> ReadRetry {
        match self.holding {
            Holding::Check { reads, .. } => reads.read_retry(),
            _ => ReadRetry::none(),
        }
    }

    async fn settled(&self) -> Result<Option<O::State>, O::Error> {
        let retry = self.read_retry();
        let effect = self.identity.effect_id();
        let mut reads = 0;
        loop {
            let observed = self.operation.inspect(&self.context).await;
            reads += 1;
            let advice = match &observed {
                Ok(Some(_)) => return observed,
                Ok(None) => RetryAdvice::default(),
                Err(error) if !error.is_worth_reading_again() => return observed,
                Err(error) => error.advice(),
            };
            if reads >= retry.attempts() {
                return observed;
            }
            tokio::select! {
                _ = self.context.cancel.cancelled() => return observed,
                _ = tokio::time::sleep(retry.delay(reads, advice, &effect)) => {}
            }
        }
    }

    async fn gone_head(&self) -> Option<Delivery> {
        let Holding::Branch {
            repo,
            branch,
            extends: Some(_),
        } = &self.holding
        else {
            return None;
        };
        let Ok(gh) = self.context.gh_client() else {
            return Some(Delivery::NotSent {
                proof: "the deployment configures no [github] client, so the head branch was \
                        not read and nothing was pushed"
                    .to_string(),
            });
        };
        let path = format!("/repos/{repo}/git/ref/heads/{branch}");
        match gh.api("GET", &path, None, &self.context.cancel).await {
            Ok(_) => None,
            Err(GhError::Http { status: 404, .. }) => Some(Delivery::Refused {
                proof: format!(
                    "the pull request's head branch `{branch}` no longer exists, and a \
                     pull-request run never creates a branch"
                ),
            }),
            Err(error) => Some(Delivery::NotSent {
                proof: format!(
                    "the head branch `{branch}` could not be read before the push, so nothing \
                     was pushed: {}",
                    unread(&error)
                ),
            }),
        }
    }
}

#[async_trait::async_trait]
impl<O: IntegrationOperation + Clone + 'static> ClaimedDestination for Destination<O> {
    fn barrier(&self) -> Barrier {
        Barrier::Unbarred
    }

    fn resource(&self) -> String {
        self.operation.target()
    }

    fn payload(&self) -> String {
        self.operation.payload()
    }

    async fn dispatch(&self, grant: &Grant<ByClaim>) -> Delivery {
        let authorized = match grant.authorize(self.operation.clone()) {
            Ok(authorized) => authorized,
            Err(refused) => {
                return Delivery::NotSent {
                    proof: refused.to_string(),
                }
            }
        };
        if let Some(gone) = self.gone_head().await {
            return gone;
        }
        if let Err(error) = self.operation.apply(&self.context, &authorized).await {
            return match error.outcome(EffectPhase::Apply) {
                EffectOutcome::NotCommitted => Delivery::NotSent {
                    proof: error.to_string(),
                },
                EffectOutcome::Committed | EffectOutcome::Unknown => Delivery::Unknown {
                    reason: error.to_string(),
                },
            };
        }
        match self.settled().await {
            Ok(Some(state)) => Delivery::Delivered {
                receipt: self.receipt(&state),
            },
            Ok(None) => Delivery::Unknown {
                reason: "the destination took the write and does not show its result yet"
                    .to_string(),
            },
            Err(error) => Delivery::Unknown {
                reason: match error.duplicates() {
                    Some(count) => format!(
                        "the destination took the write and then showed {}",
                        Fault::Duplicate { count }
                    ),
                    None => {
                        format!("the destination took the write and could not be read: {error}")
                    }
                },
            },
        }
    }

    async fn inspect(&self, _grant: &GrantView<'_>) -> Inspection {
        match self.operation.inspect(&self.context).await {
            Ok(Some(state)) => Inspection::Committed {
                receipt: self.receipt(&state),
            },
            Ok(None) => Inspection::Unresolved {
                reason: "the destination does not show the write, and that does not prove it \
                         never landed"
                    .to_string(),
            },
            Err(error) => Inspection::Unresolved {
                reason: format!("the destination could not be read: {error}"),
            },
        }
    }

    fn legacy(&self) -> Option<Legacy<'_>> {
        Some(Legacy {
            identity: self.identity.clone(),
            postcondition: self.postcondition.clone(),
            head: String::new(),
            approval: None,
            facts: self,
        })
    }
}

fn unread(error: &GhError) -> Fault {
    match error {
        GhError::Http { status, .. } => Fault::Rejected { status: *status },
        GhError::Duplicate { count } => Fault::Duplicate { count: *count },
        GhError::Malformed(_) => Fault::Unreadable,
        _ => Fault::Unreachable,
    }
}

fn reference(text: &str) -> Result<ShortRef, Fault> {
    ShortRef::parse(text).map_err(|_| Fault::Unreadable)
}

#[async_trait::async_trait]
impl<O: IntegrationOperation + Clone + 'static> DestinationFacts for Destination<O> {
    async fn held(&self, identity: &LegacyIdentity) -> Result<Vec<Held>, Fault> {
        let held = |payload: String, state: &str, at: &str| -> Result<Held, Fault> {
            Ok(Held {
                resource: identity.target.clone(),
                payload,
                state: state.to_string(),
                reference: reference(at)?,
            })
        };
        let context = &self.context;
        match &self.holding {
            Holding::Branch {
                repo,
                branch,
                extends,
            } => {
                let gh = context.gh_client().map_err(|_| Fault::Unreachable)?;
                let path = format!("/repos/{repo}/git/ref/heads/{branch}");
                match gh.api("GET", &path, None, &context.cancel).await {
                    Ok(answered) => {
                        let sha = answered.body["object"]["sha"]
                            .as_str()
                            .ok_or(Fault::Unreadable)?;
                        if extends.as_deref() == Some(sha) {
                            return Ok(vec![]);
                        }
                        let payload = EnsureBranchPublished::new(
                            repo.clone(),
                            branch.clone(),
                            sha.to_string(),
                        )
                        .payload();
                        Ok(vec![held(payload, &branch_at(branch, sha), sha)?])
                    }
                    Err(GhError::Http { status: 404, .. }) => Ok(vec![]),
                    Err(error) => Err(unread(&error)),
                }
            }
            Holding::PullRequest {
                repo,
                head_owner,
                branch,
                base,
                draft,
                labels,
            } => {
                let gh = context.gh_client().map_err(|_| Fault::Unreachable)?;
                let path = format!(
                    "/repos/{repo}/pulls?head={}&base={}&state=open",
                    encode(&format!("{head_owner}:{branch}")),
                    encode(base),
                );
                let answered = gh
                    .api("GET", &path, None, &context.cancel)
                    .await
                    .map_err(|error| unread(&error))?;
                let listed = answered.body.as_array().ok_or(Fault::Unreadable)?;
                listed
                    .iter()
                    .map(|open| {
                        let number = open["number"].as_u64().ok_or(Fault::Unreadable)?;
                        let text =
                            |field: &str| open[field].as_str().unwrap_or_default().to_string();
                        let carried: Vec<String> = labels
                            .iter()
                            .filter(|wanted| {
                                open["labels"].as_array().is_some_and(|held| {
                                    held.iter().any(|label| label["name"] == wanted.as_str())
                                })
                            })
                            .cloned()
                            .collect();
                        let payload = EnsurePullRequest::new(
                            repo.clone(),
                            head_owner.clone(),
                            branch.clone(),
                            base.clone(),
                            text("title"),
                            text("body"),
                            open["draft"].as_bool().unwrap_or(*draft),
                        )
                        .labelled(carried)
                        .payload();
                        let state = opened_as(
                            open["state"].as_str().unwrap_or_default(),
                            open["head"]["label"].as_str().unwrap_or_default(),
                            open["base"]["ref"].as_str().unwrap_or_default(),
                        );
                        held(payload, &state, &format!("{PULL_PREFIX}{number}"))
                    })
                    .collect()
            }
            Holding::Check {
                repo,
                workflow,
                branch,
                project,
                invocation_ref,
                ..
            } => {
                let requested = EnsureCheckRequested::new(
                    repo.clone(),
                    workflow.clone(),
                    branch.clone(),
                    project,
                    invocation_ref,
                );
                match requested.inspect(context).await {
                    Ok(Some(run)) => Ok(vec![held(
                        requested.payload(),
                        REQUESTED,
                        &format!("{RUN_PREFIX}{}", run.id),
                    )?]),
                    Ok(None) => Ok(vec![]),
                    Err(error) => Err(unread(&error)),
                }
            }
            Holding::Link {
                repo,
                issue,
                updated,
                marker,
                project,
                invocation_ref,
            } => {
                let jira = context.jira_client().map_err(|_| Fault::Unreachable)?;
                let account = myself(jira, &context.cancel).await?;
                let path = format!("/rest/api/3/issue/{issue}?fields=comment");
                let answered = jira
                    .api("GET", &path, None, &context.cancel)
                    .await
                    .map_err(|_| Fault::Unreachable)?;
                if !(200..300).contains(&answered.status) {
                    return Err(Fault::Rejected {
                        status: answered.status,
                    });
                }
                let comments = answered.body["fields"]["comment"]["comments"]
                    .as_array()
                    .ok_or(Fault::Unreadable)?;
                comments
                    .iter()
                    .filter(|comment| comment["body"].to_string().contains(marker.as_str()))
                    .map(|comment| {
                        let id = comment["id"].as_str().ok_or(Fault::Unreadable)?;
                        let said = paragraphs(&comment["body"]);
                        let payload = match said.as_slice() {
                            [text, carried] if carried == marker => linked_number(text, repo)
                                .and_then(|number| {
                                    LinkPullRequest::new(
                                        issue.clone(),
                                        updated,
                                        repo.clone(),
                                        number,
                                        project,
                                        invocation_ref,
                                    )
                                    .ok()
                                })
                                .filter(|link| link.text() == *text)
                                .map(|link| link.payload()),
                            _ => None,
                        }
                        .unwrap_or_else(|| said.join("\n"));
                        let author = comment["author"]["accountId"].as_str().unwrap_or_default();
                        let state = match author == account {
                            true => LINKED_BY_THIS_ACCOUNT.to_string(),
                            false => format!("linked by another account ({author})"),
                        };
                        held(payload, &state, &format!("{COMMENT_PREFIX}{id}"))
                    })
                    .collect()
            }
            Holding::Note {
                issue,
                updated,
                marker,
                project,
                invocation_ref,
            } => {
                let jira = context.jira_client().map_err(|_| Fault::Unreachable)?;
                let account = myself(jira, &context.cancel).await?;
                comments_of(jira, issue, &context.cancel)
                    .await?
                    .into_iter()
                    .filter(|comment| comment.said.last() == Some(marker))
                    .map(|comment| {
                        let payload = match comment.said.as_slice() {
                            [text, _] => AddComment::new(
                                issue.clone(),
                                updated,
                                text.clone(),
                                project,
                                invocation_ref,
                            )
                            .ok()
                            .filter(|noted| noted.marker() == *marker)
                            .map(|noted| noted.payload()),
                            _ => None,
                        }
                        .unwrap_or_else(|| comment.said.join("\n"));
                        let state = match comment.author == account {
                            true => NOTED_BY_THIS_ACCOUNT.to_string(),
                            false => format!("noted by another account ({})", comment.author),
                        };
                        held(payload, &state, &format!("{COMMENT_PREFIX}{}", comment.id))
                    })
                    .collect()
            }
            Holding::Transition {
                issue,
                updated,
                reaching,
            } => {
                let jira = context.jira_client().map_err(|_| Fault::Unreachable)?;
                let path = format!("/rest/api/3/issue/{issue}?fields=status,updated");
                let answered = jira
                    .api("GET", &path, None, &context.cancel)
                    .await
                    .map_err(|_| Fault::Unreachable)?;
                if !(200..300).contains(&answered.status) {
                    return Err(Fault::Rejected {
                        status: answered.status,
                    });
                }
                let status = &answered.body["fields"]["status"];
                let unmoved = status["statusCategory"]["key"].as_str() == Some(UNMOVED);
                let name = status["name"].as_str().ok_or(Fault::Unreadable)?;
                match unmoved && name != reaching {
                    true => Ok(vec![]),
                    false => {
                        let payload = TransitionIssue::new(issue, updated, name)
                            .map_err(|_| Fault::Unreadable)?
                            .payload();
                        let id = status["id"].as_str().unwrap_or_default();
                        Ok(vec![held(payload, name, &format!("status/{id}"))?])
                    }
                }
            }
        }
    }
}

fn branch_at(branch: &str, sha: &str) -> String {
    format!("refs/heads/{branch} at {sha}")
}

fn opened_as(state: &str, head: &str, base: &str) -> String {
    format!("{state} from {head} into {base}")
}

async fn myself(
    jira: &crate::jira::JiraHttp,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, Fault> {
    let answered = jira
        .api("GET", "/rest/api/3/myself", None, cancel)
        .await
        .map_err(|_| Fault::Unreachable)?;
    if !(200..300).contains(&answered.status) {
        return Err(Fault::Rejected {
            status: answered.status,
        });
    }
    answered.body["accountId"]
        .as_str()
        .map(str::to_string)
        .ok_or(Fault::Unreadable)
}

struct Commented {
    id: String,
    author: String,
    updated: Option<String>,
    said: Vec<String>,
}

struct Thread {
    updated: Option<String>,
    comments: Vec<Commented>,
}

async fn thread_of(
    jira: &JiraHttp,
    issue: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Thread, Fault> {
    let path = format!("/rest/api/3/issue/{issue}?fields=comment,updated");
    let answered = jira
        .api("GET", &path, None, cancel)
        .await
        .map_err(|_| Fault::Unreachable)?;
    if !(200..300).contains(&answered.status) {
        return Err(Fault::Rejected {
            status: answered.status,
        });
    }
    let fields = &answered.body["fields"];
    let comments = fields["comment"]["comments"]
        .as_array()
        .ok_or(Fault::Unreadable)?
        .iter()
        .map(|comment| {
            Ok(Commented {
                id: comment["id"].as_str().ok_or(Fault::Unreadable)?.to_string(),
                author: comment["author"]["accountId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                updated: comment["updated"].as_str().and_then(canonical_revision),
                said: paragraphs(&comment["body"]),
            })
        })
        .collect::<Result<Vec<Commented>, Fault>>()?;
    Ok(Thread {
        updated: fields["updated"].as_str().and_then(canonical_revision),
        comments,
    })
}

async fn comments_of(
    jira: &JiraHttp,
    issue: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<Commented>, Fault> {
    Ok(thread_of(jira, issue, cancel).await?.comments)
}

pub struct Noting<'a> {
    pub note: &'a TrackerNote,
    pub project: &'a str,
    pub invocation_ref: &'a str,
}

pub async fn noted_already(
    jira: &JiraHttp,
    noting: &Noting<'_>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<bool, Fault> {
    let note = noting.note;
    let marker = AddComment::new(
        note.key.clone(),
        &note.updated,
        note.text.clone(),
        noting.project,
        noting.invocation_ref,
    )
    .map_err(|_| Fault::Unreadable)?
    .marker();
    let account = myself(jira, cancel).await?;
    let thread = thread_of(jira, &note.key, cancel).await?;
    let ours = |comment: &Commented| match comment.said.as_slice() {
        [said, carried] => {
            comment.author == account
                && *said == note.text
                && carries_a_marker_fiddle_writes(carried)
        }
        _ => false,
    };
    let identical = thread
        .comments
        .iter()
        .any(|comment| ours(comment) && comment.said.last() == Some(&marker));
    let unchanged_since = thread.comments.last().is_some_and(|comment| {
        ours(comment) && comment.updated.is_some() && comment.updated == thread.updated
    });
    Ok(identical || unchanged_since)
}

fn paragraphs(body: &Value) -> Vec<String> {
    body["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|paragraph| {
            paragraph["content"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(|node| node["text"].as_str())
                .collect::<String>()
        })
        .collect()
}

fn linked_number(text: &str, repo: &str) -> Option<u64> {
    text.strip_prefix(&format!("pull request {repo}#"))?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}
