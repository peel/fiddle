use std::collections::BTreeSet;
use std::sync::Arc;

use fiddle_core::{
    CapabilityId, Digest, EffectName, HumanDecisionRequirement, Observation, ProducerProfile,
    SourceRef, ENSURE_BRANCH_PUBLISHED, PULL_REQUEST_ANSWERED,
};
use rig_core::completion::message::AssistantContent;
use rig_core::completion::CompletionModel;
use tokio_util::sync::CancellationToken;

use super::answer::{reply, trusted, Answered};
use super::editor::Said;
use super::{classify, read_conversation, read_pull_request, GhCli};
use crate::agent::account::{Refused, RequestAccount};
use crate::effect::EffectError;
use crate::evaluate::{Check, Success};
use crate::factory::artifact::{ArtifactRef, ObjectId};
use crate::factory::claim::{Delivery, Inspection};
use crate::factory::completion::{
    assess, CheckRun, CheckRuns, Completion, DeclarationError, Declared, Evaluation, Evidence,
    Milestone, Publication, Verification,
};
use crate::factory::effect_delivery::{Barrier, ByClaim, Fault, Grant, GrantView};
use crate::factory::evaluation::{EvaluationBinding, SemanticReview, Validator, Verdict};
use crate::factory::legacy::{DestinationFacts, Held, Legacy, LegacyIdentity, ShortRef};
use crate::factory::plan::{step, Given, Plan, PlanError, PureStep, StepFailure};
use crate::factory::publication::{Publication as Branch, Publishes};
use crate::factory::registry::{
    CapabilityDefinition, CapabilityDescriptor, ContractRequirements, EffectAuthority,
};
use crate::factory::runner::{ClaimedDestination, Delivered, DeliveryClass, TailEffect, TailStep};
use crate::factory::sources::{FactSource, PullRequestConversation, GITHUB_CONVERSATION};
use crate::gateway::Gateway;
use crate::human::CONVERSATION_PAGES;

pub const PULL_REQUEST: &str = "github.pull_request";

pub const CONVERSATION: &str = GITHUB_CONVERSATION;

pub const MENTION: &str = "fiddle-ai";

pub const CHECKS_APP: &str = "github-actions";

pub const ANSWER_SEGMENT: &str = "answer";

const ANSWERED: &str = "answered";

const CHECKS_CONFIG: &str = "github.checks.config";

const CHECK_RUN_PAGE: usize = 100;

const CHECK_RUN_PAGES: usize = 10;

pub const ORACLE_CHECK: &str = "fiddle/acceptance/pull_request.sh";

const MAX_OUTPUT_TOKENS: u64 = 512;

pub const ACCEPTANCE: &str =
    "the answer states what the authorized directions on the pull request ask";

const PROMPT: &str = "State in one paragraph what the directions below ask for on this pull \
     request. Do not carry them out.";

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct PullRequestInput {
    pub pull_request: u64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Addressed {
    pub repo: String,
    pub pull_request: u64,
    pub handle: String,
    pub account: Option<String>,
    pub directions: Vec<String>,
    pub reviews: Vec<u64>,
    pub comments: Vec<u64>,
    pub summary: String,
    #[serde(default)]
    pub committed: Option<Committed>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Committed {
    pub branch: String,
    pub head_sha: String,
    pub base: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Undirected {
    pub pull_request: u64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum Unchanged {
    Explained(Box<Addressed>),
    Undirected(Undirected),
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "terminal", content = "payload", rename_all = "snake_case")]
pub enum Assessment {
    Finished(Box<Addressed>),
    NoChange(Unchanged),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Forge {
    pub repo: String,
    pub handle: String,
    pub account: Option<String>,
    pub model: String,
}

pub type Connect = Arc<dyn Fn() -> Result<Gateway, String> + Send + Sync>;

pub struct PullRequestWork {
    forge: Arc<Forge>,
    connect: Connect,
}

impl PullRequestWork {
    pub fn new(forge: Forge, connect: Connect) -> PullRequestWork {
        PullRequestWork {
            forge: Arc::new(forge),
            connect,
        }
    }
}

fn requirements() -> ContractRequirements {
    ContractRequirements {
        facts: vec![CONVERSATION.to_string()],
        authority: [ENSURE_BRANCH_PUBLISHED, PULL_REQUEST_ANSWERED]
            .iter()
            .map(|effect| EffectAuthority {
                effect: EffectName::shipped(effect),
                minimum: HumanDecisionRequirement::Automatic,
            })
            .collect(),
        resources: vec![],
        acceptance: ACCEPTANCE.to_string(),
    }
}

pub struct Committing;

impl Committing {
    pub(crate) fn publication_of(output: &serde_json::Value) -> Result<Branch, String> {
        let addressed = match serde_json::from_value::<Assessment>(output.clone()) {
            Ok(Assessment::Finished(addressed)) => *addressed,
            Ok(Assessment::NoChange(Unchanged::Undirected(_))) => {
                return Err("an assessment with no direction commits nothing".to_string())
            }
            Ok(Assessment::NoChange(Unchanged::Explained(_))) => {
                return Err("the answer changed no file, so no branch is published".to_string())
            }
            Err(_) => return Err("the accepted output is not an assessment".to_string()),
        };
        let committed = addressed
            .committed
            .ok_or_else(|| "the answer committed nothing, so no branch is published".to_string())?;
        Ok(Branch {
            repo: addressed.repo,
            head_owner: String::new(),
            branch: committed.branch,
            base: committed.base,
            title: String::new(),
            body: String::new(),
            draft: false,
            labels: vec![],
            extends: Some(committed.head_sha),
            ticket: None,
            check_workflow: None,
            check_reads: None,
        })
    }
}

impl Publishes for Committing {
    fn publication(delivered: &Delivered<'_>) -> Result<Branch, String> {
        Committing::publication_of(delivered.output)
    }
}

impl CapabilityDefinition for PullRequestWork {
    type Input = PullRequestInput;
    type Output = Assessment;

    fn compose(&self, input: PullRequestInput) -> Result<Plan<Assessment>, PlanError> {
        if input.pull_request == 0 {
            return Err(PlanError::BoundaryInput(
                "the input names no pull request number".to_string(),
            ));
        }
        Ok(Plan::new(
            input,
            step(
                "assess",
                Assess {
                    forge: Arc::clone(&self.forge),
                    connect: Arc::clone(&self.connect),
                },
            )?,
        ))
    }

    fn descriptor() -> CapabilityDescriptor {
        CapabilityDescriptor::of::<PullRequestWork>(CapabilityId(PULL_REQUEST), 1, requirements())
    }
}

#[derive(serde::Deserialize)]
struct Conversation {
    directions: Vec<Said>,
}

struct Assess {
    forge: Arc<Forge>,
    connect: Connect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Review,
    Comment,
}

fn direction(reference: &str) -> Option<(Kind, u64)> {
    let rest = reference.strip_prefix(CONVERSATION)?.strip_prefix(':')?;
    let mut parts = rest.split('/');
    let kind = match parts.next()? {
        "review" => Kind::Review,
        "comment" => Kind::Comment,
        _ => return None,
    };
    let id = parts.next()?.parse().ok()?;
    let digest = parts.next()?;
    match (digest.is_empty(), parts.next()) {
        (false, None) => Some((kind, id)),
        _ => None,
    }
}

pub(crate) fn answered(directions: &[String]) -> Result<Answered, String> {
    let mut answered = Answered::default();
    for reference in directions {
        match direction(reference) {
            Some((Kind::Review, id)) => answered.reviews.insert(id),
            Some((Kind::Comment, id)) => answered.comments.insert(id),
            None => {
                return Err(format!(
                    "the direction `{reference}` names no review or comment of the conversation"
                ))
            }
        };
    }
    Ok(answered)
}

async fn summarized(
    connect: &Connect,
    account: &RequestAccount,
    prompt: String,
) -> Result<String, String> {
    let gateway = connect()?;
    let request = gateway
        .model
        .completion_request(prompt)
        .max_tokens(MAX_OUTPUT_TOKENS)
        .build();
    let answered = account
        .model(gateway.recorded(gateway.model.clone()))
        .completion(request)
        .await
        .map_err(|error| match Refused::of(&error) {
            Some(refused) => refused.to_string(),
            None => "the model request through [agent] failed".to_string(),
        })?;
    Ok(answered
        .choice
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect())
}

impl Assess {
    fn assessed(
        &self,
        input: &PullRequestInput,
        conversation: Conversation,
        account: &RequestAccount,
    ) -> Result<Assessment, StepFailure> {
        if conversation.directions.is_empty() {
            return Ok(Assessment::NoChange(Unchanged::Undirected(Undirected {
                pull_request: input.pull_request,
            })));
        }
        let directions: Vec<String> = conversation
            .directions
            .iter()
            .map(|said| said.id.clone())
            .collect();
        let marked = answered(&directions).map_err(StepFailure)?;
        let prompt = format!(
            "{PROMPT}\n\nPull request {}#{}:\n{}",
            self.forge.repo,
            input.pull_request,
            conversation
                .directions
                .iter()
                .map(|said| said.body.as_str())
                .collect::<Vec<_>>()
                .join("\n---\n")
        );
        let summary = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|_| "the assessment could not start a runtime".to_string())?
                        .block_on(summarized(&self.connect, account, prompt))
                })
                .join()
                .unwrap_or_else(|_| Err("the assessment did not finish".to_string()))
        })
        .map_err(StepFailure)?;
        Ok(Assessment::Finished(Box::new(Addressed {
            repo: self.forge.repo.clone(),
            pull_request: input.pull_request,
            handle: self.forge.handle.clone(),
            account: self.forge.account.clone(),
            directions,
            reviews: marked.reviews.into_iter().collect(),
            comments: marked.comments.into_iter().collect(),
            summary,
            committed: None,
        })))
    }
}

impl PureStep for Assess {
    type Input = PullRequestInput;
    type Output = Assessment;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![CONVERSATION.to_string()],
            authority: vec![],
            resources: vec![],
            acceptance: ACCEPTANCE.to_string(),
        }
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: self.forge.model.clone(),
            reasoning: "none".to_string(),
            prompt: PROMPT.to_string(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".to_string(),
            feedback: "final_gate".to_string(),
        })
    }

    fn run(&self, _input: PullRequestInput) -> Result<Assessment, StepFailure> {
        Err(StepFailure(
            "the assessment runs only under an attempt envelope, so it sent no request".to_string(),
        ))
    }

    fn run_given(
        &self,
        input: PullRequestInput,
        given: &Given<'_>,
    ) -> Result<Assessment, StepFailure> {
        let Some(account) = given.account() else {
            return self.run(input);
        };
        let conversation: Conversation = given.typed(CONVERSATION)?;
        self.assessed(&input, conversation, account)
    }
}

pub fn conversation<'a>(
    gh: &'a GhCli,
    repo: &'a str,
    pull_request: u64,
    handle: &'a str,
) -> PullRequestConversation<'a> {
    PullRequestConversation {
        fact: CONVERSATION,
        gh,
        repo,
        pr: pull_request,
        handle,
    }
}

pub fn answer_tail() -> Vec<TailStep<'static>> {
    vec![TailStep {
        segment: ANSWER_SEGMENT,
        kind: EffectName::shipped(PULL_REQUEST_ANSWERED),
        delivery: DeliveryClass::Claimed,
        effect: TailEffect::Claimed(&answering),
    }]
}

pub fn tail() -> Vec<TailStep<'static>> {
    let mut steps = crate::factory::publication::branch_tail::<Committing>();
    steps.extend(answer_tail());
    steps
}

fn unbuildable(reason: &str) -> EffectError {
    EffectError::Unbuildable {
        kind: EffectName::shipped(PULL_REQUEST_ANSWERED),
        reason: reason.to_string(),
    }
}

fn answering(delivered: &Delivered<'_>) -> Result<Box<dyn ClaimedDestination>, EffectError> {
    let addressed = match serde_json::from_value::<Assessment>(delivered.output.clone()) {
        Ok(Assessment::Finished(addressed))
        | Ok(Assessment::NoChange(Unchanged::Explained(addressed))) => *addressed,
        Ok(Assessment::NoChange(Unchanged::Undirected(_))) => {
            return Err(unbuildable(
                "the assessment found no direction, so there is nothing to answer",
            ))
        }
        Err(_) => {
            return Err(unbuildable(
                "the accepted output is not an assessment of a pull request",
            ))
        }
    };
    let gh = delivered
        .context
        .gh_client()
        .map_err(|_| unbuildable("the deployment configures no [github] client"))?
        .clone();
    let marked = Answered {
        reviews: addressed.reviews.iter().copied().collect(),
        comments: addressed.comments.iter().copied().collect(),
    };
    let derived = answered(&addressed.directions).map_err(|reason| unbuildable(&reason))?;
    if derived != marked {
        return Err(unbuildable(
            "the accepted output marks other reviews or comments than its directions name",
        ));
    }
    let resource = format!(
        "{}#{} {}",
        addressed.repo,
        addressed.pull_request,
        marked.marker()
    );
    Ok(Box::new(Answer {
        gh,
        cancel: delivered.context.cancel.clone(),
        identity: LegacyIdentity {
            project: delivered.project.to_string(),
            invocation_ref: delivered.invocation_ref.to_string(),
            effect: EffectName::shipped(PULL_REQUEST_ANSWERED),
            target: resource.clone(),
        },
        resource,
        body: reply(&addressed.summary, &marked),
        directions: addressed.directions.iter().cloned().collect(),
        answered: marked,
        addressed,
    }))
}

struct Answer {
    gh: GhCli,
    cancel: CancellationToken,
    identity: LegacyIdentity,
    resource: String,
    body: String,
    directions: BTreeSet<String>,
    answered: Answered,
    addressed: Addressed,
}

impl Answer {
    async fn answering_comments(&self) -> Result<Vec<(u64, String)>, Fault> {
        let conversation = read_conversation(
            &self.gh,
            &self.addressed.repo,
            self.addressed.pull_request,
            CONVERSATION_PAGES,
            &self.cancel,
        )
        .await
        .map_err(|_| Fault::Unreadable)?;
        Ok(conversation
            .into_iter()
            .filter(|comment| trusted(comment, self.addressed.account.as_deref()))
            .filter(|comment| Answered::read_from(&comment.body).as_ref() == Some(&self.answered))
            .map(|comment| (comment.comment, comment.body))
            .collect())
    }

    async fn redirected(&self) -> Option<String> {
        let source = conversation(
            &self.gh,
            &self.addressed.repo,
            self.addressed.pull_request,
            &self.addressed.handle,
        );
        let observed = match source.observe(&self.cancel).await {
            Ok(observed) => observed,
            Err(_) => {
                return Some(
                    "the conversation could not be read again before the answer was posted, \
                     so nothing was posted"
                        .to_string(),
                )
            }
        };
        let current: BTreeSet<String> = observed
            .directions
            .into_iter()
            .filter(|direction| direction.authorized)
            .map(|direction| direction.id)
            .collect();
        (current != self.directions).then(|| {
            "the conversation changed its authorized directions after the assessment, so the \
             answer to the earlier directions was not posted"
                .to_string()
        })
    }
}

fn receipt(comment: u64) -> String {
    format!("comment/{comment}")
}

#[async_trait::async_trait]
impl ClaimedDestination for Answer {
    fn barrier(&self) -> Barrier {
        Barrier::Unbarred
    }

    fn resource(&self) -> String {
        self.resource.clone()
    }

    fn payload(&self) -> String {
        self.body.clone()
    }

    async fn dispatch(&self, _grant: &Grant<ByClaim>) -> Delivery {
        if let Some(proof) = self.redirected().await {
            return Delivery::NotSent { proof };
        }
        let path = format!(
            "/repos/{}/issues/{}/comments",
            self.addressed.repo, self.addressed.pull_request
        );
        let body = serde_json::json!({ "body": self.body });
        match self.gh.api("POST", &path, Some(&body), &self.cancel).await {
            Ok(response) => match response.body["id"].as_u64() {
                Some(comment) => Delivery::Delivered {
                    receipt: receipt(comment),
                },
                None => Delivery::Unknown {
                    reason: "GitHub accepted the answer and named no comment id".to_string(),
                },
            },
            Err(_) => Delivery::Unknown {
                reason: "the answer post did not answer, so it is not known whether it landed"
                    .to_string(),
            },
        }
    }

    async fn inspect(&self, _grant: &GrantView<'_>) -> Inspection {
        match self.answering_comments().await {
            Ok(found) => match found.first() {
                Some((comment, _)) => Inspection::Committed {
                    receipt: receipt(*comment),
                },
                None => Inspection::Unresolved {
                    reason: "no trusted comment carries the answer's marker, and that does not \
                             prove the post never landed"
                        .to_string(),
                },
            },
            Err(_) => Inspection::Unresolved {
                reason: "the conversation could not be read".to_string(),
            },
        }
    }

    fn legacy(&self) -> Option<Legacy<'_>> {
        Some(Legacy {
            identity: self.identity.clone(),
            postcondition: ANSWERED.to_string(),
            head: String::new(),
            approval: None,
            facts: self,
        })
    }
}

#[async_trait::async_trait]
impl DestinationFacts for Answer {
    async fn held(&self, identity: &LegacyIdentity) -> Result<Vec<Held>, Fault> {
        self.answering_comments()
            .await?
            .into_iter()
            .map(|(comment, body)| {
                Ok(Held {
                    resource: identity.target.clone(),
                    payload: body,
                    state: ANSWERED.to_string(),
                    reference: ShortRef::parse(&receipt(comment)).map_err(|_| Fault::Unreadable)?,
                })
            })
            .collect()
    }
}

pub fn validator() -> Validator {
    Validator {
        checks: vec![Check {
            program: "sh".to_string(),
            args: vec![ORACLE_CHECK.to_string()],
            success: Success::ExitZero,
        }],
        review: SemanticReview::Required {
            clauses: vec![ACCEPTANCE.to_string()],
        },
    }
}

fn checks_config(rules: &[String]) -> Digest {
    let mut fields: Vec<&[u8]> = vec![CHECKS_APP.as_bytes()];
    let sorted: BTreeSet<&str> = rules.iter().map(String::as_str).collect();
    fields.extend(sorted.iter().map(|rule| rule.as_bytes()));
    Digest::of_fields(CHECKS_CONFIG, &fields)
}

pub fn declared(required: &[String]) -> Result<Declared, DeclarationError> {
    match required.is_empty() {
        true => Declared::new(Milestone::Published, None),
        false => Declared::new(
            Milestone::Verified,
            Some(Verification {
                workflow: CHECKS_APP.to_string(),
                config: checks_config(required),
                rules: required.to_vec(),
            }),
        ),
    }
}

pub async fn check_runs(
    gh: &GhCli,
    repo: &str,
    head: &ObjectId,
    required: &[String],
    cancel: &CancellationToken,
) -> Observation<CheckRuns> {
    let source = SourceRef(format!("github:{repo}/commits/{head}/check-runs"));
    let unavailable = |reason: &str| Observation::Unavailable {
        source: SourceRef(source.0.clone()),
        reason: reason.to_string(),
    };
    let mut runs = Vec::new();
    for page in 1..=CHECK_RUN_PAGES {
        let path = format!(
            "/repos/{repo}/commits/{head}/check-runs?per_page={CHECK_RUN_PAGE}&page={page}"
        );
        let Ok(response) = gh.api("GET", &path, None, cancel).await else {
            return unavailable("the check runs of the published head could not be read");
        };
        let Some(listed) = response.body["check_runs"].as_array() else {
            return unavailable("the check runs answer holds no check_runs list");
        };
        let Some(total) = response.body["total_count"].as_u64() else {
            return unavailable("the check runs answer holds no total_count");
        };
        for run in listed {
            match check_run(run) {
                Ok(read) => runs.push(read),
                Err(reason) => return unavailable(reason),
            }
        }
        if runs.len() as u64 >= total {
            return Observation::Available {
                value: CheckRuns {
                    config: checks_config(required),
                    runs,
                },
                source,
                revision: Some(head.to_string()),
            };
        }
        if listed.is_empty() {
            return unavailable("a page of check runs ended before the total_count it named");
        }
    }
    unavailable("the published head holds more check runs than fiddle reads")
}

fn check_run(run: &serde_json::Value) -> Result<CheckRun, &'static str> {
    let (Some(name), Some(at)) = (run["name"].as_str(), run["head_sha"].as_str()) else {
        return Err("a listed check run names no name or head");
    };
    let at = ObjectId::parse(at)
        .map_err(|_| "a listed check run names a head that is not a commit id")?;
    Ok(CheckRun {
        name: name.to_string(),
        head: at,
        workflow: run["app"]["slug"].as_str().unwrap_or_default().to_string(),
        state: classify(
            run["status"].as_str().unwrap_or_default(),
            run["conclusion"].as_str(),
        )
        .run_state(),
    })
}

pub struct Settled<'a> {
    pub candidate: &'a ArtifactRef,
    pub evaluation: Option<(&'a EvaluationBinding, &'a Verdict)>,
    pub published: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum CompletionRefused {
    #[error("the required checks do not declare a completion: {0}")]
    Declaration(#[from] DeclarationError),

    #[error("the pull request {repo}#{pull_request} could not be read to name its published head")]
    Unread { repo: String, pull_request: u64 },
}

pub async fn completion(
    gh: &GhCli,
    repo: &str,
    pull_request: u64,
    required: &[String],
    settled: &Settled<'_>,
    cancel: &CancellationToken,
) -> Result<Completion, CompletionRefused> {
    let declared = declared(required)?;
    let unread = || CompletionRefused::Unread {
        repo: repo.to_string(),
        pull_request,
    };
    let facts = read_pull_request(gh, repo, pull_request, cancel)
        .await
        .map_err(|_| unread())?;
    let head = ObjectId::parse(&facts.head_sha).map_err(|_| unread())?;
    let checks = check_runs(gh, repo, &head, required, cancel).await;
    let publication = settled.published.then(|| Publication {
        candidate: settled.candidate.clone(),
        head,
    });
    Ok(assess(
        &declared,
        &Evidence {
            candidate: Some(settled.candidate),
            evaluation: settled
                .evaluation
                .map(|(binding, verdict)| Evaluation { binding, verdict }),
            publication: publication.as_ref(),
            checks: Some(&checks),
            integration: None,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fiddle_core::ENSURE_BRANCH_PUBLISHED;

    fn addressed(committed: Option<Committed>) -> serde_json::Value {
        serde_json::to_value(Assessment::Finished(Box::new(Addressed {
            repo: "acme/icecube".to_string(),
            pull_request: 7,
            handle: MENTION.to_string(),
            account: None,
            directions: vec!["github.conversation:comment/4401/abc".to_string()],
            reviews: vec![],
            comments: vec![4401],
            summary: "renamed the helper".to_string(),
            committed,
        })))
        .unwrap()
    }

    #[test]
    fn a_committed_answer_publishes_its_head_branch_extending_the_head() {
        let committed = Committed {
            branch: "feature/rename".to_string(),
            head_sha: "1111111111111111111111111111111111111111".to_string(),
            base: "main".to_string(),
        };
        let output = addressed(Some(committed));
        let publication = Committing::publication_of(&output).unwrap();
        assert_eq!(publication.branch, "feature/rename");
        assert_eq!(
            publication.extends.as_deref(),
            Some("1111111111111111111111111111111111111111"),
            "the push names the pull request's head as the commit it extends"
        );
        assert_eq!(publication.ticket, None);
        assert!(Committing::publication_of(&addressed(None)).is_err());
        let steps = tail();
        let kinds: Vec<&str> = steps.iter().map(|step| step.kind.as_str()).collect();
        assert_eq!(kinds, vec![ENSURE_BRANCH_PUBLISHED, PULL_REQUEST_ANSWERED]);
        assert!(
            requirements()
                .authority
                .iter()
                .any(|entry| entry.effect.as_str() == ENSURE_BRANCH_PUBLISHED),
            "the capability declares the push it makes"
        );
        let explained = serde_json::to_value(Assessment::NoChange(Unchanged::Explained(
            serde_json::from_value::<Assessment>(addressed(None))
                .map(|assessed| match assessed {
                    Assessment::Finished(addressed) => addressed,
                    Assessment::NoChange(_) => unreachable!(),
                })
                .unwrap(),
        )))
        .unwrap();
        assert!(matches!(
            serde_json::from_value::<Assessment>(explained.clone()).unwrap(),
            Assessment::NoChange(Unchanged::Explained(_))
        ));
        assert!(
            Committing::publication_of(&explained).is_err(),
            "an unchanged answer pushes nothing"
        );
        let undirected =
            serde_json::json!({"terminal": "no_change", "payload": {"pull_request": 7}});
        assert!(matches!(
            serde_json::from_value::<Assessment>(undirected).unwrap(),
            Assessment::NoChange(Unchanged::Undirected(_))
        ));
        assert_eq!(answer_tail().len(), 1);
    }

    fn explained() -> serde_json::Value {
        let Ok(Assessment::Finished(addressed)) =
            serde_json::from_value::<Assessment>(addressed(None))
        else {
            unreachable!()
        };
        serde_json::to_value(Assessment::NoChange(Unchanged::Explained(addressed))).unwrap()
    }

    #[test]
    fn an_unchanged_assessment_is_refused_for_its_own_reason() {
        let explained = Committing::publication_of(&explained()).unwrap_err();
        assert!(explained.contains("changed no file"), "{explained}");
        assert!(!explained.contains("no direction"), "{explained}");
        let undirected = Committing::publication_of(
            &serde_json::json!({"terminal": "no_change", "payload": {"pull_request": 7}}),
        )
        .unwrap_err();
        assert!(undirected.contains("no direction"), "{undirected}");
    }

    #[test]
    fn an_explained_answer_missing_a_field_is_not_an_assessment() {
        let mut malformed = explained();
        malformed["payload"]
            .as_object_mut()
            .unwrap()
            .remove("handle");
        assert!(
            serde_json::from_value::<Assessment>(malformed.clone()).is_err(),
            "{malformed}"
        );
        assert_eq!(
            Committing::publication_of(&malformed).unwrap_err(),
            "the accepted output is not an assessment"
        );
    }

    #[test]
    fn a_direction_reference_names_its_kind_and_number_and_nothing_else() {
        assert_eq!(
            direction("github.conversation:comment/4401/abc"),
            Some((Kind::Comment, 4401))
        );
        assert_eq!(
            direction("github.conversation:review/9/abc"),
            Some((Kind::Review, 9))
        );
        for refused in [
            "github.conversation:comment/4401/",
            "github.conversation:comment/4401/abc/extra",
            "github.conversation:reaction/4401/abc",
            "github.conversation:comment/x/abc",
            "jira.issue:comment/4401/abc",
        ] {
            assert_eq!(direction(refused), None, "{refused}");
        }
    }

    #[test]
    fn required_checks_declare_verified_and_none_declare_published() {
        assert_eq!(declared(&[]).unwrap().milestone(), Milestone::Published);
        let verified = declared(&["build".to_string()]).unwrap();
        assert_eq!(verified.milestone(), Milestone::Verified);
        assert_eq!(
            verified.verification().map(|it| it.workflow.as_str()),
            Some(CHECKS_APP)
        );
    }
}
