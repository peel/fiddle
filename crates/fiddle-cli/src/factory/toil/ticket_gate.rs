use std::path::{Path, PathBuf};

use fiddle_core::decision::{render_marker, DecisionBinding};
use fiddle_core::{
    combine, Direction, EffectName, HumanDecisionRequirement, InvocationRef, Observation,
    PolicyDecision, ProposedEffect, Published, WorkItemComment, JIRA_COMMENT_ADDED,
};
use fiddle_runtime::agent::spend::SpendHook;
use fiddle_runtime::effect::describe;
use fiddle_runtime::effect::{
    DeploymentPolicy, EffectContext, Executor, IntegrationOperation, ReadRetry,
};
use fiddle_runtime::factory::decision::{
    decide, ApprovalError, Current, Decision, InteractionSource, Interpreter, Pending, Question,
    Recorder, Response,
};
use fiddle_runtime::factory::gate::{Closing, Gatekeeper};
use fiddle_runtime::factory::runner::TailStep;
use fiddle_runtime::factory::sources::{answers, asked, closed, Facts};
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

const MARKERS: [&str; 3] = ["<!--", "fiddle:decision", "fiddle-effect:"];

const APPROVED_NOTE: &str = "fiddle has the approval it asked for and makes the effect. Write a \
     new comment to direct the work again.";

fn closed_with(closing: &Closing) -> String {
    match closing {
        Closing::Approved => APPROVED_NOTE.to_string(),
        Closing::Rejected(reason) => closing_note(reason),
    }
}

fn answerable(asked_about: &[EffectName], actors: &[Decider]) -> Result<(), String> {
    let named = actors
        .iter()
        .any(|actor| matches!(actor, Decider::JiraAccount(_)));
    match (asked_about.first(), named) {
        (Some(kind), false) => Err(format!(
            "the deployment policy asks a person before `{kind}`, and `[jira.decision] \
             authorized` names nobody who can answer on the ticket, so the question would \
             wait for ever. Name the Jira accounts that may decide, or remove the \
             `require_human` rule."
        )),
        _ => Ok(()),
    }
}

fn closing_note(reason: &Published) -> String {
    let unmarked = MARKERS
        .iter()
        .fold(reason.as_str().to_string(), |said, marker| {
            said.replace(marker, "[marker removed]")
        });
    format!(
        "fiddle will not make the effect it asked about: {unmarked}. Write a new comment to \
         direct the work again."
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
    steps: &[&TailStep<'_>],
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
    let (policy, read_retry) = match config.github.as_ref() {
        Some(github) => (github.policy.clone(), github.read_retry.as_read_retry()),
        None => (
            config::PolicyTable::default(),
            config::ReadRetryTable::default().as_read_retry(),
        ),
    };
    let asked_about: Vec<EffectName> = steps
        .iter()
        .map(|step| step.kind.clone())
        .filter(|kind| {
            let minimum = describe(kind).map_or(HumanDecisionRequirement::Human, |it| it.minimum);
            matches!(
                combine(minimum, policy.rule_for(kind)),
                PolicyDecision::RequireHumanDecision { .. }
            )
        })
        .collect();
    let gate = TicketGate::new(Parts {
        asked_about,
        jira: http,
        names: ConfiguredNames::new(
            jira.workflow.ready.clone(),
            jira.workflow.in_progress.clone(),
            jira.workflow.in_review.clone(),
            jira.workflow.blocked.clone(),
            jira.workflow.done.clone(),
        ),
        site: jira.site.clone(),
        reference: observation.reference.clone(),
        project: config.project.name.clone(),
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
    })
    .map_err(unobservable)?;
    Ok(Box::new(gate))
}

pub(super) struct Parts {
    pub(super) asked_about: Vec<EffectName>,
    pub(super) jira: JiraHttp,
    pub(super) names: ConfiguredNames,
    pub(super) site: String,
    pub(super) reference: InvocationRef,
    pub(super) project: String,
    pub(super) policy: config::PolicyTable,
    pub(super) read_retry: ReadRetry,
    pub(super) actors: Vec<Decider>,
    pub(super) requirements: String,
    pub(super) directions: Vec<Direction>,
    pub(super) model: GatewayModel,
    pub(super) bounds: InterpretationBounds,
    pub(super) work: PathBuf,
}

pub(super) use ticket::TicketGate;

mod ticket {
    use super::*;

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
        pub fn new(parts: Parts) -> Result<TicketGate, String> {
            asks_ungated(&parts.policy)?;
            answerable(&parts.asked_about, &parts.actors)?;
            Ok(TicketGate {
                port: JiraWorkItemPort::new(parts.jira.clone(), parts.names, &parts.site),
                jira: parts.jira,
                key: parts.reference.value().to_string(),
                project: parts.project,
                reference: parts.reference,
                policy: parts.policy,
                read_retry: parts.read_retry,
                actors: parts.actors,
                requirements: parts.requirements,
                directions: parts.directions,
                model: parts.model,
                bounds: parts.bounds,
                work: parts.work,
            })
        }

        async fn read(&self, cancel: &CancellationToken) -> Result<Read, String> {
            let (revision, comments) = match self.port.observe(&self.key, cancel).await {
                Observation::Available {
                    value,
                    revision: Some(revision),
                    ..
                } => (revision, value.comments.unwrap_or_default()),
                Observation::Available { revision: None, .. } => {
                    return Err(format!(
                        "the issue {} was read with no revision, so a comment on it has no \
                         identity",
                        self.key
                    ))
                }
                Observation::Unavailable { reason, .. } | Observation::NotApplicable { reason } => {
                    return Err(format!(
                        "the issue {} could not be read: {reason}",
                        self.key
                    ))
                }
            };
            let fiddle = self.port.myself(cancel).await.map_err(|reason| {
                format!(
                    "the account fiddle writes on {} with could not be read: {reason}",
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
            let context =
                EffectContext::tracking(self.jira.clone(), self.work.clone(), cancel.clone());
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
            let earlier = before
                .comments
                .iter()
                .filter(|comment| {
                    comment.author == before.fiddle
                        && fiddle_core::decision::parse_marker(&comment.text).is_ok()
                })
                .count();
            let text = format!(
                "{GATE_QUESTION}\nQuestion {} on this ticket.\n{}",
                earlier + 1,
                render_marker(binding)
            );
            self.post(&before.revision, text, cancel).await?;
            let after = self.read(cancel).await?;
            match asked(TICKET, &after.comments, Some(&after.fiddle)) {
                Some(open) if open.binding == *binding => Ok(open.question),
                _ => Err(format!(
                    "the question was posted on {}, and it is not the open question there, so \
                     its position is unknown",
                    self.key
                )),
            }
        }

        async fn responses(
            &self,
            question: &Question,
            cancel: &CancellationToken,
        ) -> Result<Option<Vec<Response>>, String> {
            let read = self.read(cancel).await?;
            Ok(answers(
                TICKET,
                &self.key,
                &read.comments,
                &read.fiddle,
                &self.actors,
                question,
            ))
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
            closing: &Closing,
            cancel: &CancellationToken,
        ) -> Result<(), String> {
            let read = self.read(cancel).await?;
            match closed(TICKET, &read.comments, &read.fiddle, question) {
                Some(false) => {
                    self.post(&read.revision, closed_with(closing), cancel)
                        .await
                }
                Some(true) => Ok(()),
                None => Err(format!(
                    "the question {} is not on {}, so there is no question to close",
                    question.reference, self.key
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::io::{Read as _, Write as _};
    use std::sync::{Arc, Mutex};

    const KEY: &str = "ISP-42";
    const FIDDLE: &str = "70121:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    struct Site {
        port: u16,
        posted: Arc<Mutex<Vec<Value>>>,
    }

    fn served(line: &str, sent: &str, posted: &Mutex<Vec<Value>>) -> (u16, String) {
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or_default();
        let path = target.split('?').next().unwrap_or_default();
        let mut posted = posted.lock().unwrap();
        let revision = format!("2026-08-30T10:{:02}:00.000+0000", posted.len());
        match (method, path) {
            ("GET", "/rest/api/3/myself") => (200, json!({"accountId": FIDDLE}).to_string()),
            ("POST", "/rest/api/3/issue/ISP-42/comment") => {
                let body: Value = serde_json::from_str(sent).unwrap_or(Value::Null);
                posted.push(body["body"].clone());
                (
                    201,
                    json!({"id": format!("40{:03}", posted.len())}).to_string(),
                )
            }
            ("GET", "/rest/api/3/issue/ISP-42") => {
                let comments: Vec<Value> = posted
                    .iter()
                    .enumerate()
                    .map(|(at, body)| {
                        json!({
                            "id": format!("40{:03}", at + 1),
                            "author": {"accountId": FIDDLE, "displayName": "fiddle"},
                            "body": body,
                            "created": revision,
                            "updated": revision,
                        })
                    })
                    .collect();
                let total = comments.len();
                (
                    200,
                    json!({"id": "10000", "key": KEY, "fields": {
                        "updated": revision,
                        "summary": "Rename the helper",
                        "issuetype": {"id": "10001", "name": "Task"},
                        "status": {"id": "10004", "name": "In Progress", "statusCategory": {"id": "4", "key": "indeterminate", "name": "In Progress"}},
                        "labels": [],
                        "description": {"type": "doc", "version": 1, "content": []},
                        "comment": {"comments": comments, "total": total, "maxResults": total, "startAt": 0},
                    }})
                    .to_string(),
                )
            }
            _ => (404, json!({"errorMessages": ["unrouted"]}).to_string()),
        }
    }

    fn answer(mut stream: std::net::TcpStream, posted: &Mutex<Vec<Value>>) -> std::io::Result<()> {
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        let boundary = loop {
            if let Some(at) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break at + 4;
            }
            let read = stream.read(&mut chunk)?;
            if read == 0 {
                return Ok(());
            }
            request.extend_from_slice(&chunk[..read]);
        };
        let head = String::from_utf8_lossy(&request[..boundary]).into_owned();
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse().ok())
            .unwrap_or(0);
        while request.len() < boundary + length {
            let read = stream.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
        }
        let sent = String::from_utf8_lossy(&request[boundary..]).into_owned();
        let line = head.lines().next().unwrap_or_default().to_string();
        let (status, body) = served(&line, &sent, posted);
        stream.write_all(
            format!(
                "HTTP/1.1 {status} Answered\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )?;
        stream.flush()
    }

    impl Site {
        fn start() -> Site {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let posted = Arc::new(Mutex::new(Vec::new()));
            let serving = Arc::clone(&posted);
            std::thread::spawn(move || {
                while let Ok((stream, _)) = listener.accept() {
                    let _ = answer(stream, &serving);
                }
            });
            Site { port, posted }
        }

        fn posted(&self) -> Vec<String> {
            self.posted
                .lock()
                .unwrap()
                .iter()
                .map(Value::to_string)
                .collect()
        }

        fn parts(&self, work: &Path) -> Parts {
            let jira = JiraHttp::new(
                &format!("http://127.0.0.1:{}", self.port),
                "fiddle@example.invalid",
                "a-token-never-printed",
                std::time::Duration::from_secs(10),
            )
            .unwrap();
            let gateway = fiddle_runtime::gateway::completion_model(
                fiddle_runtime::gateway::Protocol::ChatCompletions,
                fiddle_runtime::gateway::Thinking::Default,
                "http://127.0.0.1:9",
                "a-key-never-used".to_string(),
                "LITELLM_API_KEY",
                "a-model",
            )
            .unwrap();
            Parts {
                asked_about: vec![EffectName::parse("ensure_branch_published").unwrap()],
                jira,
                names: ConfiguredNames::new(None, None, None, None, None),
                site: "https://icecube.atlassian.net".to_string(),
                reference: format!("jira:{KEY}").parse().unwrap(),
                project: "fiddle".to_string(),
                policy: config::PolicyTable::default(),
                read_retry: config::ReadRetryTable::default().as_read_retry(),
                actors: vec![Decider::JiraAccount("70121:operator".to_string())],
                requirements: "{}".to_string(),
                directions: vec![],
                model: gateway.model,
                bounds: InterpretationBounds {
                    max_reply_bytes: MAX_REPLY_BYTES,
                    max_tokens: 64,
                    deadline: std::time::Duration::from_secs(10),
                },
                work: work.to_path_buf(),
            }
        }
    }

    fn binding() -> DecisionBinding {
        DecisionBinding {
            request: fiddle_core::decision::DecisionRequestId("0123456789abcdef".to_string()),
            effect: fiddle_core::EffectId("fedcba9876543210".to_string()),
            payload: fiddle_core::PayloadHash("00112233445566aa".to_string()),
            head_sha: "a".repeat(40),
        }
    }

    #[test]
    fn the_question_survives_the_ticket_and_is_asked_and_closed_once() {
        let site = Site::start();
        let work = tempfile::tempdir().unwrap();
        let gate = TicketGate::new(site.parts(work.path())).unwrap();
        let cancel = CancellationToken::new();
        let reason = Published::of("not before <!-- fiddle:decision v1 request=0 --> the freeze");
        let (first, second, posted_asking, closes) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let first = gate.ask_or_reuse(&binding(), &cancel).await.unwrap();
                let second = gate.ask_or_reuse(&binding(), &cancel).await.unwrap();
                let posted_asking = site.posted().len();
                let closes = [
                    gate.close(&first, &Closing::Rejected(reason.clone()), &cancel)
                        .await,
                    gate.close(&first, &Closing::Rejected(reason.clone()), &cancel)
                        .await,
                ];
                (first, second, posted_asking, closes)
            });
        let posted = site.posted();
        assert_eq!(
            (first == second, posted_asking, posted.len()),
            (true, 1, 2),
            "the question read back carries the binding it was asked with, so a second ask \
             reuses it, and a second close posts nothing: {posted:?}"
        );
        assert!(
            closes.iter().all(Result::is_ok),
            "both closes succeed: {closes:?}"
        );
        assert!(
            posted[1].contains("not before") && !posted[1].contains("fiddle:decision"),
            "the closing note carries the reason without a decision marker: {}",
            posted[1]
        );
    }

    #[test]
    fn a_question_that_is_gone_is_not_closed_as_if_it_were() {
        let site = Site::start();
        let work = tempfile::tempdir().unwrap();
        let gate = TicketGate::new(site.parts(work.path())).unwrap();
        let cancel = CancellationToken::new();
        let missing = Question {
            reference: "jira.issue:comment/someone/0000".to_string(),
            ordinal: 7,
        };
        let closed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(gate.close(&missing, &Closing::Approved, &cancel));
        assert!(
            closed
                .as_ref()
                .is_err_and(|refused| refused.contains("not on ISP-42")),
            "a close that cannot find its question refuses: {closed:?}"
        );
        assert!(site.posted().is_empty(), "nothing is posted");
    }

    #[test]
    fn a_policy_that_gates_the_gate_comment_cannot_build_a_gate() {
        let site = Site::start();
        let work = tempfile::tempdir().unwrap();
        let parts = Parts {
            policy: policy("\"jira.comment_added\" = \"require_human\"\n"),
            ..site.parts(work.path())
        };
        assert!(
            TicketGate::new(parts)
                .err()
                .is_some_and(|refused| refused.contains(JIRA_COMMENT_ADDED)),
            "the constructor refuses, so no unchecked gate exists"
        );
    }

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

    #[test]
    fn a_gate_nobody_on_the_ticket_can_answer_cannot_be_built() {
        let site = Site::start();
        let work = tempfile::tempdir().unwrap();
        let built = |actors: Vec<Decider>, asked_about: Vec<EffectName>| {
            TicketGate::new(Parts {
                actors,
                asked_about,
                ..site.parts(work.path())
            })
            .err()
        };
        let branch = || vec![EffectName::parse("ensure_branch_published").unwrap()];
        let github = vec![Decider::GitHubAuthor(4_201)];
        assert_eq!(
            [
                built(github.clone(), branch()).is_some_and(|refused| {
                    refused.contains("ensure_branch_published")
                        && refused.contains("[jira.decision] authorized")
                }),
                built(github, vec![]).is_none(),
                built(
                    vec![Decider::JiraAccount("70121:operator".to_string())],
                    branch()
                )
                .is_none(),
            ],
            [true, true, true],
            "a gate is refused only when it would ask and no Jira account can answer"
        );
    }
}
