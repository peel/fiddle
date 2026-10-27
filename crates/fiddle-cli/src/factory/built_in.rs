use std::sync::Arc;

use fiddle_core::{CapabilityId, ProducerProfile};
use fiddle_runtime::agent::account::{Refused, RequestAccount};
use fiddle_runtime::cve::factory::{repaired, Mitigate, Repairing};
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::evaluation::{
    Conclusion, Judgment, ReviewRequest, ReviewUnavailable, SemanticReview, SemanticReviewer,
    Validator,
};
use fiddle_runtime::factory::plan::{step, Given, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::registry::{
    CapabilityDefinition, CapabilityDescriptor, ContractRequirements, Registration,
};
use fiddle_runtime::factory::runner::{Edit, Editor};
use rig_core::completion::message::AssistantContent;
use rig_core::completion::CompletionModel;
use tokio_util::sync::CancellationToken;

use super::clients::{ClientRefusal, Clients};

pub const BRIEF: &str = "fiddle.brief";

pub const ORACLE_ROOT: &str = "fiddle/acceptance";

const ORACLE_CHECK: &str = "fiddle/acceptance/brief.sh";

const ACCEPTANCE: &str = "the brief states what the issue and its pull request conversation ask";

const PROMPT: &str = "Write a brief of one paragraph that states what the issue and the pull \
     request conversation below ask for.";

const MAX_OUTPUT_TOKENS: u64 = 512;

const VERDICT: &str = "Answer with the one word satisfied or unsatisfied.";

const SATISFIED: &str = "satisfied";

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct BriefInput {
    pub issue: String,
    pub pull_request: u64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Brief {
    pub text: String,
}

pub fn registrations(clients: &Arc<Clients>) -> Vec<Registration> {
    let briefed = Arc::clone(clients);
    let mitigated = Arc::clone(clients);
    let mut registrations = vec![
        Registration::new(move || Briefing::connected(&briefed)),
        super::pull_request::registration(clients),
        Registration::new(move || mitigation(&mitigated)),
    ];
    registrations.extend(super::toil::registrations(clients));
    registrations
}

fn mitigation(clients: &Clients) -> Result<Mitigate, String> {
    let refused = |refusal: ClientRefusal| refusal.to_string();
    let model = clients.model_name().map_err(refused)?;
    clients.repository().map_err(refused)?;
    clients.jira().map_err(refused)?;
    let deployment = clients.cve().map_err(refused)?;
    Ok(Mitigate::new(deployment.severities.clone(), model))
}

pub fn cve_editor(clients: &Arc<Clients>) -> Box<dyn Editor + Send> {
    Box::new(CveEditor {
        clients: Arc::clone(clients),
    })
}

struct CveEditor {
    clients: Arc<Clients>,
}

#[async_trait::async_trait]
impl Editor for CveEditor {
    fn debits_account(&self) -> bool {
        true
    }

    async fn edit(&self, edit: &Edit<'_>) -> Result<serde_json::Value, String> {
        let refused = |refusal: ClientRefusal| refusal.to_string();
        let deployment = self.clients.cve().map_err(refused)?;
        let gateway = self.clients.model().map_err(refused)?;
        let gh = self.clients.github().map_err(refused)?;
        let repository = self.clients.repository().map_err(refused)?;
        repaired(
            edit,
            Repairing {
                deployment,
                gateway,
                gh: &gh,
                repository,
            },
        )
        .await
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

pub fn reviewer(clients: &Arc<Clients>) -> Box<dyn SemanticReviewer + Send> {
    Box::new(ModelReviewer {
        clients: Arc::clone(clients),
    })
}

fn requirements() -> ContractRequirements {
    ContractRequirements {
        facts: vec![],
        authority: vec![],
        resources: vec![],
        acceptance: ACCEPTANCE.to_string(),
    }
}

struct Briefing {
    clients: Arc<Clients>,
}

impl Briefing {
    fn connected(clients: &Arc<Clients>) -> Result<Briefing, String> {
        let refused = |refusal: ClientRefusal| refusal.to_string();
        clients.model_name().map_err(refused)?;
        clients.repository().map_err(refused)?;
        clients.jira().map_err(refused)?;
        Ok(Briefing {
            clients: Arc::clone(clients),
        })
    }
}

impl CapabilityDefinition for Briefing {
    type Input = BriefInput;
    type Output = Brief;

    fn compose(&self, input: BriefInput) -> Result<Plan<Brief>, PlanError> {
        issue_key(&input.issue)?;
        Ok(Plan::new(
            input,
            step(
                "brief",
                BriefStep {
                    clients: Arc::clone(&self.clients),
                },
            )?,
        ))
    }

    fn descriptor() -> CapabilityDescriptor {
        CapabilityDescriptor::of::<Briefing>(CapabilityId(BRIEF), 1, requirements())
    }
}

struct BriefStep {
    clients: Arc<Clients>,
}

fn issue_key(key: &str) -> Result<(), PlanError> {
    let (project, number) = key.split_once('-').unwrap_or_default();
    let named = project.starts_with(|c: char| c.is_ascii_uppercase())
        && project
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit());
    match named {
        true => Ok(()),
        false => Err(PlanError::BoundaryInput(
            "the input names no Jira issue key such as PROJ-123".to_string(),
        )),
    }
}

async fn completed(
    clients: &Clients,
    account: &RequestAccount,
    prompt: String,
) -> Result<String, String> {
    let gateway = clients.model().map_err(|refusal| refusal.to_string())?;
    let request = gateway
        .model
        .completion_request(prompt)
        .max_tokens(MAX_OUTPUT_TOKENS)
        .build();
    let answered = account
        .model(gateway.model)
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

impl BriefStep {
    async fn brief(
        &self,
        input: &BriefInput,
        account: &RequestAccount,
    ) -> Result<Brief, StepFailure> {
        let failed = |reason: &str| StepFailure(reason.to_string());
        let refused = |refusal: ClientRefusal| StepFailure(refusal.to_string());
        let key = &input.issue;
        let cancel = CancellationToken::new();
        let issue = self
            .clients
            .jira()
            .map_err(refused)?
            .api(
                "GET",
                &format!("/rest/api/3/issue/{key}?fields=summary,description"),
                None,
                &cancel,
            )
            .await
            .map_err(|_| failed("the Jira site did not answer the issue read"))?;
        if !(200..300).contains(&issue.status) {
            return Err(StepFailure(format!(
                "the Jira site answered HTTP {} to the issue read",
                issue.status
            )));
        }
        let repository = self.clients.repository().map_err(refused)?;
        let conversation = self
            .clients
            .github()
            .map_err(refused)?
            .api(
                "GET",
                &format!("/repos/{repository}/issues/{}/comments", input.pull_request),
                None,
                &cancel,
            )
            .await
            .map_err(|_| failed("GitHub did not answer the conversation read"))?;
        if !(200..300).contains(&conversation.status) {
            return Err(StepFailure(format!(
                "GitHub answered HTTP {} to the conversation read",
                conversation.status
            )));
        }
        let comments: Vec<&str> = conversation
            .body
            .as_array()
            .map(|comments| {
                comments
                    .iter()
                    .filter_map(|comment| comment["body"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        let prompt = format!(
            "{PROMPT}\n\nIssue {key}: {}\n\nPull request #{} conversation:\n{}",
            issue.body["fields"],
            input.pull_request,
            comments.join("\n---\n")
        );
        let text = completed(&self.clients, account, prompt)
            .await
            .map_err(StepFailure)?;
        Ok(Brief { text })
    }
}

impl PureStep for BriefStep {
    type Input = BriefInput;
    type Output = Brief;

    fn requirements(&self) -> ContractRequirements {
        requirements()
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: self.clients.model_name().unwrap_or_default().to_string(),
            reasoning: "none".to_string(),
            prompt: PROMPT.to_string(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".to_string(),
            feedback: "final_gate".to_string(),
        })
    }

    fn run(&self, _input: BriefInput) -> Result<Brief, StepFailure> {
        Err(StepFailure(
            "the brief step runs only under an attempt envelope, so it sent no request".to_string(),
        ))
    }

    fn run_given(&self, input: BriefInput, given: &Given<'_>) -> Result<Brief, StepFailure> {
        let Some(account) = given.account() else {
            return self.run(input);
        };
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|_| {
                            StepFailure("the brief step could not start a runtime".to_string())
                        })?
                        .block_on(self.brief(&input, account))
                })
                .join()
                .unwrap_or_else(|_| Err(StepFailure("the brief step did not finish".to_string())))
        })
    }
}

struct ModelReviewer {
    clients: Arc<Clients>,
}

#[async_trait::async_trait]
impl SemanticReviewer for ModelReviewer {
    fn debits_account(&self) -> bool {
        true
    }

    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        let account = request.account.ok_or_else(|| {
            ReviewUnavailable(
                "the review runs only under an attempt envelope, so it sent no request".to_string(),
            )
        })?;
        let checks: Vec<String> = request
            .facts
            .checks
            .iter()
            .map(|check| serde_json::to_string(check).unwrap_or_default())
            .collect();
        let prompt = format!(
            "Review the candidate {} against each clause.\nClauses:\n{}\nChecks:\n{}\n{VERDICT}",
            request.binding.candidate.object,
            request.clauses.join("\n"),
            checks.join("\n")
        );
        let answer = completed(&self.clients, account, prompt)
            .await
            .map_err(ReviewUnavailable)?;
        Ok(Judgment {
            conclusion: match answer.trim().eq_ignore_ascii_case(SATISFIED) {
                true => Conclusion::Satisfied,
                false => Conclusion::Unsatisfied,
            },
            rationale: answer,
            uncertainty: "low".to_string(),
            dispositions: vec![],
        })
    }
}
