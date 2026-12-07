use std::collections::{BTreeMap, BTreeSet};

use fiddle_core::{
    Digest, Direction, FactBinding, IdentityError, Observation, RequestKey, WorkItemComment,
    WorkItemState, WorkKey,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::plan::NodeDescriptor;
use crate::github::GhCli;
use crate::human::validate::Decider;
use crate::jira::{ConfiguredNames, JiraHttp, JiraWorkItemPort};
use crate::ports::WorkItemPort;

pub const JIRA_ISSUE: &str = "jira.issue";
pub const GITHUB_CONVERSATION: &str = "github.conversation";
pub const GITHUB_CHECKS: &str = "github.checks";

const DIRECTION: &str = "factory.direction";
const UNWRITTEN: &str = "unwritten";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Observed {
    pub binding: FactBinding,
    pub content: Value,
    pub directions: Vec<Direction>,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("the fact `{fact}` cannot be read now: {reason}")]
pub struct Unavailable {
    pub fact: String,
    pub reason: String,
    pub directs: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SourceError {
    #[error("the fact `{0}` is observed by more than one source")]
    Duplicate(String),

    #[error(
        "{} cannot be read now, so nothing that needs {} is bound or run",
        .0.iter().map(|unavailable| format!("`{}`", unavailable.fact)).collect::<Vec<_>>().join(", "),
        match .0.len() { 1 => "it", _ => "them" }
    )]
    Unavailable(Vec<Unavailable>),

    #[error(transparent)]
    Identity(#[from] IdentityError),
}

#[async_trait::async_trait]
pub trait FactSource: Send + Sync {
    fn fact(&self) -> &str;

    fn directs(&self) -> bool {
        false
    }

    async fn observe(&self, cancel: &CancellationToken) -> Result<Observed, Unavailable>;
}

pub struct JiraIssue {
    fact: String,
    port: JiraWorkItemPort,
    site: String,
    key: String,
    authorized: Vec<Decider>,
}

impl JiraIssue {
    pub fn new(fact: &str, http: JiraHttp, names: ConfiguredNames, site: &str, key: &str) -> Self {
        JiraIssue {
            fact: fact.to_string(),
            port: JiraWorkItemPort::new(http, names, site),
            site: site.to_string(),
            key: key.to_string(),
            authorized: Vec::new(),
        }
    }

    pub fn directed_by(self, authorized: Vec<Decider>) -> Self {
        JiraIssue { authorized, ..self }
    }

    fn unavailable(&self, reason: &str) -> Unavailable {
        let prefix = format!("{}: ", self.site);
        let reason = reason.strip_prefix(&prefix).unwrap_or(reason);
        Unavailable {
            fact: self.fact.clone(),
            reason: format!("the issue {} could not be read: {reason}", self.key),
            directs: self.directs(),
        }
    }
}

#[async_trait::async_trait]
impl FactSource for JiraIssue {
    fn fact(&self) -> &str {
        &self.fact
    }

    fn directs(&self) -> bool {
        !self.authorized.is_empty()
    }

    async fn observe(&self, cancel: &CancellationToken) -> Result<Observed, Unavailable> {
        let (state, revision) = match self.port.observe(&self.key, cancel).await {
            Observation::Available {
                value,
                revision: Some(revision),
                ..
            } => (value, revision),
            Observation::Available { revision: None, .. } => {
                return Err(self.unavailable("the site answered no revision"))
            }
            Observation::Unavailable { reason, .. } | Observation::NotApplicable { reason } => {
                return Err(self.unavailable(&reason))
            }
        };
        let comments = state.comments.as_deref().unwrap_or_default();
        let fiddle = match comments
            .iter()
            .any(|comment| crate::jira::comment::carries_a_marker_fiddle_writes(&comment.text))
        {
            true => Some(
                self.port
                    .myself(cancel)
                    .await
                    .map_err(|reason| self.unavailable(&reason))?,
            ),
            false => None,
        };
        let directions = jira_directions(&self.fact, comments, fiddle.as_deref(), &self.authorized);
        let content = issue_content(state, fiddle.as_deref());
        bound(&self.fact, &revision, content, directions, self.directs())
    }
}

pub fn split_at_question<'c>(
    comments: &'c [WorkItemComment],
    fiddle: Option<&str>,
) -> (&'c [WorkItemComment], &'c [WorkItemComment]) {
    let Some(fiddle) = fiddle else {
        return (comments, &[]);
    };
    let written = comments.iter().rposition(|comment| {
        comment.author == fiddle
            && crate::jira::comment::carries_a_marker_fiddle_writes(&comment.text)
    });
    match written {
        Some(at) if fiddle_core::decision::parse_marker(&comments[at].text).is_ok() => {
            comments.split_at(at + 1)
        }
        _ => (comments, &[]),
    }
}

pub struct Asked {
    pub question: crate::factory::decision::Question,
    pub binding: fiddle_core::decision::DecisionBinding,
}

pub fn asked(fact: &str, comments: &[WorkItemComment], fiddle: Option<&str>) -> Option<Asked> {
    let (asked, _) = split_at_question(comments, fiddle);
    let question = asked.last()?;
    let binding = fiddle_core::decision::parse_marker(&question.text).ok()?;
    Some(Asked {
        question: crate::factory::decision::Question {
            reference: reference(fact, "comment", &question.author, question.text.trim()),
            ordinal: asked.len() as u64,
        },
        binding,
    })
}

pub fn responses(
    fact: &str,
    key: &str,
    comments: &[WorkItemComment],
    fiddle: Option<&str>,
    authorized: &[Decider],
) -> Vec<crate::factory::decision::Response> {
    let (asked, replies) = split_at_question(comments, fiddle);
    let source = crate::factory::decision::InteractionSource {
        channel: fact.to_string(),
        conversation: key.to_string(),
    };
    replies
        .iter()
        .enumerate()
        .filter(|(_, comment)| {
            Some(comment.author.as_str()) != fiddle
                && authorized.contains(&Decider::JiraAccount(comment.author.clone()))
        })
        .map(|(at, comment)| crate::factory::decision::Response {
            source: source.clone(),
            ordinal: (asked.len() + at + 1) as u64,
            reference: reference(fact, "comment", &comment.author, comment.text.trim()),
            author: Decider::JiraAccount(comment.author.clone()),
            body: comment.text.clone(),
        })
        .collect()
}

fn jira_directions(
    fact: &str,
    comments: &[WorkItemComment],
    fiddle: Option<&str>,
    authorized: &[Decider],
) -> Vec<Direction> {
    let mut directions: Vec<Direction> = split_at_question(comments, fiddle)
        .0
        .iter()
        .filter(|comment| !crate::jira::comment::carries_a_marker_fiddle_writes(&comment.text))
        .filter(|comment| !comment.text.trim().is_empty())
        .map(|comment| Direction {
            id: reference(fact, "comment", &comment.author, comment.text.trim()),
            authorized: !crate::toil::authorized_comments(
                Some(std::slice::from_ref(comment)),
                authorized,
            )
            .is_empty(),
        })
        .collect();
    directions.sort_by(|left, right| left.id.cmp(&right.id));
    directions.dedup();
    directions
}

fn issue_content(state: WorkItemState, fiddle: Option<&str>) -> Value {
    let held = state.comments.unwrap_or_default();
    let comments: Vec<Value> = split_at_question(&held, fiddle)
        .0
        .iter()
        .filter(|comment| !crate::jira::comment::carries_a_marker_fiddle_writes(&comment.text))
        .map(|comment| json!({"author": comment.author, "text": comment.text}))
        .collect();
    json!({
        "id": state.id,
        "summary": state.summary,
        "description": state.description,
        "issue_type": state.issue_type,
        "labels": state.labels,
        "comments": comments,
    })
}

pub struct PullRequestConversation<'a> {
    pub fact: &'a str,
    pub gh: &'a GhCli,
    pub repo: &'a str,
    pub pr: u64,
    pub handle: &'a str,
}

impl PullRequestConversation<'_> {
    fn unavailable(&self, reason: String) -> Unavailable {
        Unavailable {
            fact: self.fact.to_string(),
            reason,
            directs: true,
        }
    }
}

#[async_trait::async_trait]
impl FactSource for PullRequestConversation<'_> {
    fn fact(&self) -> &str {
        self.fact
    }

    fn directs(&self) -> bool {
        true
    }

    async fn observe(&self, cancel: &CancellationToken) -> Result<Observed, Unavailable> {
        if self.handle.trim().is_empty() {
            return Err(self.unavailable(
                "no mention handle is configured, so no direction can be selected".to_string(),
            ));
        }
        let reviews = crate::github::read_reviews(
            self.gh,
            self.repo,
            self.pr,
            crate::human::CONVERSATION_PAGES,
            cancel,
        )
        .await
        .map_err(|error| {
            self.unavailable(format!(
                "the reviews of {}#{} could not be read: {error}",
                self.repo, self.pr
            ))
        })?;
        let conversation = crate::github::read_conversation(
            self.gh,
            self.repo,
            self.pr,
            crate::human::CONVERSATION_PAGES,
            cancel,
        )
        .await
        .map_err(|error| {
            self.unavailable(format!(
                "the conversation of {}#{} could not be read: {error}",
                self.repo, self.pr
            ))
        })?;
        let (mentioning_reviews, mentioning_conversation) =
            crate::github::mentioning(reviews, conversation, self.handle);
        let mut said: Vec<Said> = mentioning_reviews
            .into_iter()
            .map(|review| Said {
                at: review.submitted_at.clone().unwrap_or_default(),
                reference: reference(self.fact, "review", &review.id.to_string(), &review.body),
                author: review.author.login,
                body: review.body,
                authorized: crate::capability::speaks(
                    review.author_kind,
                    &review.author_association,
                ),
            })
            .chain(mentioning_conversation.into_iter().map(|comment| Said {
                at: comment.updated_at.clone(),
                reference: reference(
                    self.fact,
                    "comment",
                    &comment.comment.to_string(),
                    &comment.body,
                ),
                authorized: crate::capability::speaks(
                    comment.author_kind,
                    &comment.author_association,
                ),
                author: comment.author.login,
                body: comment.body,
            }))
            .collect();
        said.sort_by(|left, right| left.reference.cmp(&right.reference));
        let revision = latest(&said);
        let directions = said
            .iter()
            .map(|it| Direction {
                id: it.reference.clone(),
                authorized: it.authorized,
            })
            .collect();
        let content = json!({
            "directions": said
                .iter()
                .filter(|it| it.authorized)
                .map(|it| json!({"id": it.reference, "author": it.author, "body": it.body}))
                .collect::<Vec<_>>(),
        });
        bound(self.fact, &revision, content, directions, true)
    }
}

struct Said {
    at: String,
    reference: String,
    author: String,
    body: String,
    authorized: bool,
}

fn reference(fact: &str, kind: &str, id: &str, body: &str) -> String {
    let digest = Digest::of_fields(DIRECTION, &[kind.as_bytes(), body.as_bytes()]);
    format!("{fact}:{kind}/{id}/{digest}")
}

fn latest(said: &[Said]) -> String {
    said.iter()
        .filter(|it| it.authorized)
        .map(|it| it.at.as_str())
        .filter(|at| !at.trim().is_empty())
        .max()
        .unwrap_or(UNWRITTEN)
        .to_string()
}

pub struct RequiredChecks<'a> {
    pub fact: &'a str,
    pub gh: &'a GhCli,
    pub repo: &'a str,
    pub head: &'a str,
    pub required: &'a [String],
}

#[async_trait::async_trait]
impl FactSource for RequiredChecks<'_> {
    fn fact(&self) -> &str {
        self.fact
    }

    async fn observe(&self, cancel: &CancellationToken) -> Result<Observed, Unavailable> {
        let observed =
            crate::github::observe_checks(self.gh, self.repo, self.head, self.required, cancel)
                .await;
        let state = match observed {
            Observation::Available { value, .. } => value,
            Observation::Unavailable { reason, .. } | Observation::NotApplicable { reason } => {
                return Err(Unavailable {
                    fact: self.fact.to_string(),
                    reason,
                    directs: false,
                })
            }
        };
        let content = json!({
            "head": state.head_sha,
            "required": self.required,
            "missing": state.required_missing,
            "failed": state.failed,
            "pending": state.pending,
        });
        bound(self.fact, self.head, content, Vec::new(), false)
    }
}

fn bound(
    fact: &str,
    revision: &str,
    content: Value,
    directions: Vec<Direction>,
    directs: bool,
) -> Result<Observed, Unavailable> {
    let refused = |reason: String| Unavailable {
        fact: fact.to_string(),
        reason,
        directs,
    };
    let bytes = serde_json::to_vec(&content)
        .map_err(|error| refused(format!("the observed content does not serialize: {error}")))?;
    let binding = FactBinding::observe(fact, revision, &bytes)
        .map_err(|error| refused(format!("the observation cannot be bound: {error}")))?;
    Ok(Observed {
        binding,
        content,
        directions,
    })
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Facts {
    observed: Vec<Observed>,
    unavailable: Vec<Unavailable>,
}

pub async fn observe(
    sources: &[&dyn FactSource],
    cancel: &CancellationToken,
) -> Result<Facts, SourceError> {
    let mut named = BTreeSet::new();
    for source in sources {
        if !named.insert(source.fact()) {
            return Err(SourceError::Duplicate(source.fact().to_string()));
        }
    }
    let mut facts = Facts::default();
    for source in sources {
        match source.observe(cancel).await {
            Ok(observed) => facts.observed.push(observed),
            Err(unavailable) => facts.unavailable.push(Unavailable {
                directs: source.directs(),
                ..unavailable
            }),
        }
    }
    Ok(facts)
}

impl Facts {
    pub fn observations(&self) -> &[Observed] {
        &self.observed
    }

    pub fn observed(&self, fact: &str) -> Option<&Observed> {
        self.observed
            .iter()
            .find(|observed| observed.binding.source == fact)
    }

    pub fn unavailable(&self) -> &[Unavailable] {
        &self.unavailable
    }

    pub fn bindings(&self) -> Vec<FactBinding> {
        self.observed
            .iter()
            .map(|observed| observed.binding.clone())
            .collect()
    }

    pub fn required(&self, nodes: &[NodeDescriptor]) -> Result<Vec<FactBinding>, SourceError> {
        let needed: BTreeSet<&str> = nodes
            .iter()
            .flat_map(|node| node.requirements.facts.iter().map(String::as_str))
            .collect();
        let missing: Vec<Unavailable> = self
            .unavailable
            .iter()
            .filter(|unavailable| needed.contains(unavailable.fact.as_str()))
            .cloned()
            .collect();
        match missing.is_empty() {
            true => Ok(self.bindings()),
            false => Err(SourceError::Unavailable(missing)),
        }
    }

    pub fn request(&self, work: &WorkKey, requirements: &str) -> Result<RequestKey, SourceError> {
        let undirected: Vec<Unavailable> = self
            .unavailable
            .iter()
            .filter(|unavailable| unavailable.directs)
            .cloned()
            .collect();
        if !undirected.is_empty() {
            return Err(SourceError::Unavailable(undirected));
        }
        let observed: Vec<Direction> = self
            .observed
            .iter()
            .flat_map(|observed| observed.directions.iter().cloned())
            .collect();
        let selected: Vec<&str> = observed
            .iter()
            .filter(|direction| direction.authorized)
            .map(|direction| direction.id.as_str())
            .collect();
        Ok(RequestKey::derive(
            work,
            requirements,
            &observed,
            &selected,
        )?)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FactContents(BTreeMap<String, Value>);

impl FactContents {
    pub fn bound(bindings: &[FactBinding], observed: &[Observed]) -> Result<Self, Vec<String>> {
        let mut contents = BTreeMap::new();
        let mut reasons = Vec::new();
        for observed in observed {
            let source = observed.binding.source.as_str();
            let recomputed = serde_json::to_vec(&observed.content)
                .ok()
                .and_then(|bytes| {
                    FactBinding::observe(source, &observed.binding.revision, &bytes).ok()
                });
            let keyed = bindings.iter().find(|binding| binding.source == source);
            match (keyed, recomputed) {
                (None, _) => reasons.push(format!(
                    "the content of the fact `{source}` has no binding in this run"
                )),
                (Some(keyed), Some(recomputed)) if *keyed == recomputed => {
                    if contents
                        .insert(source.to_string(), observed.content.clone())
                        .is_some()
                    {
                        reasons.push(format!(
                            "the content of the fact `{source}` is given more than once"
                        ));
                    }
                }
                (Some(_), _) => reasons.push(format!(
                    "the content of the fact `{source}` does not match the binding the run is \
                     keyed on"
                )),
            }
        }
        match reasons.is_empty() {
            true => Ok(FactContents(contents)),
            false => Err(reasons),
        }
    }

    pub fn content(&self, fact: &str) -> Option<&Value> {
        self.0.get(fact)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(at: &str, authorized: bool) -> Said {
        Said {
            at: at.to_string(),
            reference: format!("github.conversation:comment/{at}"),
            author: "someone".to_string(),
            body: "@fiddle-ai please rename it".to_string(),
            authorized,
        }
    }

    fn binding() -> fiddle_core::decision::DecisionBinding {
        fiddle_core::decision::DecisionBinding {
            request: fiddle_core::decision::DecisionRequestId("0123456789abcdef".to_string()),
            effect: fiddle_core::EffectId("0123456789abcdef".to_string()),
            payload: fiddle_core::PayloadHash("0123456789abcdef".to_string()),
            head_sha: "0".repeat(40),
        }
    }

    const FIDDLE: &str = "70121:fiddle";

    fn by(author: &str, text: &str) -> WorkItemComment {
        WorkItemComment {
            author: author.to_string(),
            text: text.to_string(),
        }
    }

    fn comment(text: &str) -> WorkItemComment {
        by("70121:operator", text)
    }

    fn asking() -> String {
        format!(
            "May fiddle publish the change?\n{}",
            fiddle_core::decision::render_marker(&binding())
        )
    }

    fn linking() -> String {
        format!(
            "linked {}",
            crate::jira::comment::marker_for(&fiddle_core::EffectId("e".to_string()))
        )
    }

    fn content(comments: &[WorkItemComment]) -> Value {
        issue_content(
            WorkItemState {
                id: "ISP-42".to_string(),
                status: "Ready".to_string(),
                projected_status: None,
                revision: None,
                labels: None,
                description: Some("rename the helper".to_string()),
                comments: Some(comments.to_vec()),
                issue_type: None,
                summary: None,
            },
            Some(FIDDLE),
        )
    }

    fn ids(comments: &[WorkItemComment]) -> Vec<String> {
        let authorized = vec![Decider::JiraAccount("70121:operator".to_string())];
        jira_directions(JIRA_ISSUE, comments, Some(FIDDLE), &authorized)
            .into_iter()
            .map(|direction| direction.id)
            .collect()
    }

    #[test]
    fn a_reply_to_an_open_decision_question_is_no_direction() {
        let before = comment("Keep the old name as an alias.");
        let question = by(FIDDLE, &asking());
        let reply = comment("approve");
        let open = [before.clone(), question.clone(), reply.clone()];
        assert_eq!(
            ids(&open),
            ids(std::slice::from_ref(&before)),
            "a reply to the open question changes no direction"
        );
        assert_eq!(
            content(&open),
            content(std::slice::from_ref(&before)),
            "a reply to the open question changes no ticket content"
        );
        assert_eq!(
            split_at_question(&open, Some(FIDDLE)).1,
            std::slice::from_ref(&reply),
            "the reply is read as a response to the question"
        );
        let written = by(FIDDLE, &linking());
        let closed = [before.clone(), question, written, reply.clone()];
        assert_eq!(
            ids(&closed),
            ids(&[before.clone(), reply.clone()]),
            "once fiddle writes again the question is closed, and a later comment directs again"
        );
        assert_eq!(
            content(&closed),
            content(&[before, reply]),
            "once the question is closed, a later comment is ticket content again"
        );
    }

    #[test]
    fn only_a_question_fiddle_wrote_opens_and_only_fiddle_closes_it() {
        let before = comment("Keep the old name as an alias.");
        let entitled = comment("Rename the module too.");
        let forged_open = [
            before.clone(),
            by("70121:stranger", &asking()),
            entitled.clone(),
        ];
        assert_eq!(
            split_at_question(&forged_open, Some(FIDDLE)).1,
            &[] as &[WorkItemComment],
            "a question another account writes opens nothing"
        );
        assert_eq!(
            ids(&forged_open),
            ids(&[before.clone(), entitled.clone()]),
            "the comments after a forged question are still directions"
        );
        let unparsed = [
            before.clone(),
            by(FIDDLE, "<!-- fiddle:decision v1 request=x -->"),
            entitled.clone(),
        ];
        assert_eq!(
            split_at_question(&unparsed, Some(FIDDLE)).1,
            &[] as &[WorkItemComment],
            "a marker that does not parse opens nothing, even from fiddle"
        );
        let reply = comment("approve");
        let forged_close = [
            before.clone(),
            by(FIDDLE, &asking()),
            by("70121:stranger", &linking()),
            reply.clone(),
        ];
        assert_eq!(
            split_at_question(&forged_close, Some(FIDDLE)).1,
            &forged_close[2..],
            "a marker another account writes does not close fiddle's question"
        );
        assert_eq!(
            ids(&forged_close),
            ids(std::slice::from_ref(&before)),
            "the reply after a forged close is still no direction"
        );
        let unknown = [before.clone(), by(FIDDLE, &asking()), reply];
        assert_eq!(
            split_at_question(&unknown, None).1,
            &[] as &[WorkItemComment],
            "with no account known to be fiddle's, no comment opens a question"
        );
    }

    #[test]
    fn the_responses_are_the_entitled_replies_after_the_open_question_in_order() {
        let operator = Decider::JiraAccount("70121:operator".to_string());
        let authorized = [operator.clone(), Decider::JiraAccount(FIDDLE.to_string())];
        let held = [
            comment("Keep the old name as an alias."),
            by(FIDDLE, &asking()),
            by("70121:stranger", "approve"),
            by(FIDDLE, "approve"),
            comment("approve"),
        ];
        let read = responses(JIRA_ISSUE, "ISP-42", &held, Some(FIDDLE), &authorized);
        let named: Vec<(u64, String, String)> = read
            .iter()
            .map(|response| {
                (
                    response.ordinal,
                    response.author.to_string(),
                    response.body.clone(),
                )
            })
            .collect();
        assert_eq!(
            named,
            vec![(5, operator.to_string(), "approve".to_string())],
            "only an entitled reply after the question is read, numbered by its position; a \
             stranger is not read, and fiddle's own comment is never read as an answer, even \
             when its account is entitled"
        );
        let open = asked(JIRA_ISSUE, &held, Some(FIDDLE)).unwrap();
        assert_eq!(
            (open.question.ordinal, open.binding),
            (2, binding()),
            "the open question is read back at its position with the binding it asked about"
        );
        let closed = [held.to_vec(), vec![by(FIDDLE, &linking())]].concat();
        assert!(
            asked(JIRA_ISSUE, &closed, Some(FIDDLE)).is_none()
                && responses(JIRA_ISSUE, "ISP-42", &closed, Some(FIDDLE), &authorized).is_empty(),
            "a question fiddle wrote past is no longer open and has no responses"
        );
    }

    #[test]
    fn the_conversation_revision_moves_only_with_an_authorized_direction() {
        let directed = [said("2026-10-27T10:00:00Z", true)];
        let with_a_stranger = [
            said("2026-10-27T10:00:00Z", true),
            said("2026-10-27T11:00:00Z", false),
        ];
        let redirected = [
            said("2026-10-27T10:00:00Z", true),
            said("2026-10-27T12:00:00Z", true),
        ];
        assert_eq!(latest(&directed), "2026-10-27T10:00:00Z");
        assert_eq!(latest(&with_a_stranger), latest(&directed));
        assert_eq!(latest(&redirected), "2026-10-27T12:00:00Z");
        assert_eq!(latest(&[said("2026-10-27T11:00:00Z", false)]), UNWRITTEN);
    }
}
