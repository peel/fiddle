use std::path::{Path, PathBuf};

use fiddle_core::decision::{render_marker, DecisionBinding};
use fiddle_core::{
    combine, Direction, EffectName, InvocationRef, Observation, PolicyDecision, ProposedEffect,
    Published, WorkItemComment, JIRA_COMMENT_ADDED,
};
use fiddle_runtime::agent::spend::SpendHook;
use fiddle_runtime::effect::{
    DeploymentPolicy, EffectContext, Executor, IntegrationOperation, ReadRetry,
};
use fiddle_runtime::factory::decision::{
    decide, ApprovalError, Current, Decision, InteractionSource, Interpreter, Pending, Question,
    Recorder, Response,
};
use fiddle_runtime::factory::gate::Gatekeeper;
use fiddle_runtime::factory::sources::{asked, responses, Facts};
use fiddle_runtime::gateway::GatewayModel;
use fiddle_runtime::human::interpret::InterpretationBounds;
use fiddle_runtime::human::validate::Decider;
use fiddle_runtime::jira::{AddComment, ConfiguredNames, JiraHttp, JiraWorkItemPort};
use fiddle_runtime::ports::WorkItemPort;
use fiddle_runtime::toil::factory::TICKET;
use fiddle_runtime::AttemptTrace;
use tokio_util::sync::CancellationToken;

use super::{unobservable, FactoryError, Observation as Observing};
use crate::config;

const MAX_REPLY_BYTES: usize = 4_096;

const GATE_QUESTION: &str = "May fiddle make the effect named below? Answer approve, reject with \
     a reason, or say what to do instead.";

fn closing(reason: &Published) -> String {
    format!(
        "fiddle will not make the effect it asked about: {}. Write a new comment to direct the \
         work again.",
        reason.as_str()
    )
}

fn asks_ungated(policy: &dyn DeploymentPolicy) -> Result<(), String> {
    let kind = EffectName::parse(JIRA_COMMENT_ADDED).map_err(|error| error.to_string())?;
    match combine(AddComment::descriptor().minimum, policy.rule_for(&kind)) {
        PolicyDecision::Allow => Ok(()),
        PolicyDecision::RequireHumanDecision { .. } | PolicyDecision::Deny { .. } => Err(format!(
            "the toil approval gate asks and closes its question with `{JIRA_COMMENT_ADDED}`, \
             and the deployment policy does not allow that effect, so every question would \
             wait on another question. Allow `{JIRA_COMMENT_ADDED}`, or remove the \
             `require_human` rule that needs the gate."
        )),
    }
}

pub(super) fn gate(
    observation: &Observing<'_>,
    facts: &Facts,
) -> Result<Box<dyn Gatekeeper>, FactoryError> {
    let config = observation.config;
    let jira = config
        .jira
        .as_ref()
        .ok_or_else(|| unobservable("the document names no [jira] table".to_string()))?;
    let http = observation
        .clients
        .jira()
        .map_err(FactoryError::ClientUnresolved)?;
    let gateway = observation
        .clients
        .model()
        .map_err(FactoryError::ClientUnresolved)?;
    let agent = config
        .agent
        .as_ref()
        .ok_or_else(|| unobservable("the document names no [agent] table".to_string()))?;
    let names = ConfiguredNames::new(
        jira.workflow.ready.clone(),
        jira.workflow.in_progress.clone(),
        jira.workflow.in_review.clone(),
        jira.workflow.blocked.clone(),
        jira.workflow.done.clone(),
    );
    let (policy, read_retry) = match config.github.as_ref() {
        Some(github) => (github.policy.clone(), github.read_retry.as_read_retry()),
        None => (
            config::PolicyTable::default(),
            config::ReadRetryTable::default().as_read_retry(),
        ),
    };
    let gate = TicketGate {
        port: JiraWorkItemPort::new(http.clone(), names, &jira.site),
        jira: http,
        key: observation.reference.value().to_string(),
        project: config.project.name.clone(),
        reference: observation.reference.clone(),
        policy,
        read_retry,
        actors: config::deciders(config),
        requirements: observation.input.to_string(),
        directions: facts
            .observations()
            .iter()
            .flat_map(|observed| observed.directions.iter().cloned())
            .collect(),
        model: gateway.model,
        bounds: InterpretationBounds {
            max_reply_bytes: MAX_REPLY_BYTES,
            max_tokens: agent.max_tokens,
            deadline: agent.deadline.as_duration(),
        },
        work: observation
            .path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
    };
    Ok(Box::new(gate.checked().map_err(unobservable)?))
}

pub struct TicketGate {
    jira: JiraHttp,
    port: JiraWorkItemPort,
    key: String,
    project: String,
    reference: InvocationRef,
    policy: config::PolicyTable,
    read_retry: ReadRetry,
    actors: Vec<Decider>,
    requirements: String,
    directions: Vec<Direction>,
    model: GatewayModel,
    bounds: InterpretationBounds,
    work: PathBuf,
}

struct Read {
    revision: String,
    comments: Vec<WorkItemComment>,
    fiddle: String,
}

impl TicketGate {
    fn checked(self) -> Result<TicketGate, String> {
        asks_ungated(&self.policy)?;
        Ok(self)
    }

    async fn read(&self, cancel: &CancellationToken) -> Result<Read, String> {
        let (revision, comments) = match self.port.observe(&self.key, cancel).await {
            Observation::Available {
                value,
                revision: Some(revision),
                ..
            } => (revision, value.comments.unwrap_or_default()),
            _ => return Err(format!("the issue {} could not be read", self.key)),
        };
        let fiddle = self.port.myself(cancel).await.map_err(|_| {
            format!(
                "the account fiddle writes {} as could not be read",
                self.key
            )
        })?;
        Ok(Read {
            revision,
            comments,
            fiddle,
        })
    }

    async fn post(
        &self,
        revision: &str,
        text: String,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let comment = AddComment::new(
            self.key.clone(),
            revision,
            text,
            &self.project,
            &self.reference.as_str(),
        )
        .map_err(|error| error.to_string())?;
        let context = EffectContext::tracking(self.jira.clone(), self.work.clone(), cancel.clone());
        let trace = AttemptTrace::new();
        let executor = Executor::new(
            fiddle_core::TOIL,
            self.project.clone(),
            self.reference.as_str(),
            &self.policy,
            &context,
            &trace,
            self.read_retry.clone(),
        );
        let proposed = ProposedEffect {
            capability: executor.capability(),
            kind: comment.kind(),
            target: comment.target(),
            payload: comment.payload(),
        };
        executor
            .execute(proposed, comment)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

#[async_trait::async_trait(?Send)]
impl Gatekeeper for TicketGate {
    fn source(&self) -> InteractionSource {
        InteractionSource {
            channel: TICKET.to_string(),
            conversation: self.key.clone(),
        }
    }

    fn actors(&self) -> Vec<Decider> {
        self.actors.clone()
    }

    fn requirements(&self) -> &str {
        &self.requirements
    }

    fn directions(&self) -> &[Direction] {
        &self.directions
    }

    async fn ask_or_reuse(
        &self,
        binding: &DecisionBinding,
        cancel: &CancellationToken,
    ) -> Result<Question, String> {
        let before = self.read(cancel).await?;
        if let Some(open) = asked(TICKET, &before.comments, Some(&before.fiddle)) {
            if open.binding == *binding {
                return Ok(open.question);
            }
        }
        let text = format!("{GATE_QUESTION}\n{}", render_marker(binding));
        self.post(&before.revision, text, cancel).await?;
        let after = self.read(cancel).await?;
        match asked(TICKET, &after.comments, Some(&after.fiddle)) {
            Some(open) if open.binding == *binding => Ok(open.question),
            _ => Err(format!(
                "the question was posted on {}, and it is not the open question there, so its \
                 position is unknown",
                self.key
            )),
        }
    }

    async fn responses(
        &self,
        question: &Question,
        cancel: &CancellationToken,
    ) -> Result<Vec<Response>, String> {
        let read = self.read(cancel).await?;
        match asked(TICKET, &read.comments, Some(&read.fiddle)) {
            Some(open) if open.question == *question => Ok(responses(
                TICKET,
                &self.key,
                &read.comments,
                Some(&read.fiddle),
                &self.actors,
            )),
            _ => Err(format!(
                "the question {} is no longer the open question on {}, so no reply on the \
                 ticket answers it",
                question.reference, self.key
            )),
        }
    }

    async fn decide(
        &self,
        pending: &Pending,
        current: &Current<'_>,
        responses: &[Response],
        recorder: &Recorder<'_>,
    ) -> Result<Decision, ApprovalError> {
        let spend = SpendHook::bounded_by(Some(self.bounds.max_tokens));
        decide(
            pending,
            current,
            responses,
            Interpreter {
                model: self.model.clone(),
                question: GATE_QUESTION,
                bounds: &self.bounds,
                spend: &spend,
            },
            recorder,
        )
        .await
    }

    async fn close(
        &self,
        question: &Question,
        reason: &Published,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let read = self.read(cancel).await?;
        match asked(TICKET, &read.comments, Some(&read.fiddle)) {
            Some(open) if open.question == *question => {
                self.post(&read.revision, closing(reason), cancel).await
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(document: &str) -> config::PolicyTable {
        toml::from_str(document).unwrap()
    }

    #[test]
    fn a_policy_that_gates_the_gate_comment_is_refused() {
        let held = |document: &str| {
            asks_ungated(&policy(document)).map_err(|refused| {
                refused.contains(JIRA_COMMENT_ADDED)
                    && refused.contains("every question would wait")
            })
        };
        assert_eq!(
            [
                held(""),
                held("\"ensure_branch_published\" = \"require_human\"\n"),
                held("\"jira.comment_added\" = \"require_human\"\n"),
                held("\"jira.comment_added\" = \"deny\"\n"),
            ],
            [Ok(()), Ok(()), Err(true), Err(true)],
            "only a policy that gates or denies the comment the gate asks with is refused"
        );
    }
}
