use std::sync::Arc;

use fiddle_core::{CapabilityId, ProducerProfile};
use fiddle_runtime::agent::account::{Refused, RequestAccount};
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::evaluation::{
    Conclusion, Judgment, ReviewRequest, ReviewUnavailable, SemanticReview, SemanticReviewer,
    Validator,
};
use fiddle_runtime::factory::plan::{step, Given, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::registry::{
    CapabilityDefinition, CapabilityDescriptor, ContractRequirements, Registration,
};
use rig_core::completion::message::AssistantContent;
use rig_core::completion::{CompletionModel, CompletionRequest};
use tokio_util::sync::CancellationToken;

use super::clients::{ClientRefusal, Clients};

pub const BRIEF: &str = "fiddle.brief";

pub const ORACLE_ROOT: &str = "fiddle/acceptance";

const ORACLE_CHECK: &str = "fiddle/acceptance/brief.sh";

const ACCEPTANCE: &str = "the brief states what the issue and its pull request conversation ask";

const PROMPT: &str = "Write a brief of one paragraph that states what the issue and the pull \
     request conversation below ask for.";

const VERDICT: &str = "Answer with the one word satisfied or unsatisfied.";

const SATISFIED: &str = "satisfied";

const UNSATISFIED: &str = "unsatisfied";

const EMPHASIS: [&str; 5] = ["**", "__", "*", "_", "`"];

const UNANSWERED_TEXT: usize = 200;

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
    let mut registrations = vec![
        Registration::new(move || Briefing::connected(&briefed)),
        super::pull_request::registration(clients),
        super::cve::registration(clients),
    ];
    registrations.extend(super::toil::registrations(clients));
    registrations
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
) -> Result<Answered, String> {
    let max_tokens = output_limit(clients.agent_max_tokens())?;
    let gateway = clients.model().map_err(|refusal| refusal.to_string())?;
    asked(
        gateway.recorded(gateway.model.clone()),
        account,
        prompt,
        max_tokens,
    )
    .await
}

pub fn output_limit(configured: Option<u64>) -> Result<u64, String> {
    match configured {
        Some(0) | None => Err(
            "[agent] max_tokens is missing or 0, so the request has no output limit and was not \
             sent"
                .to_string(),
        ),
        Some(max_tokens) => Ok(max_tokens),
    }
}

fn review_request<M>(model: &M, prompt: String, max_tokens: u64) -> CompletionRequest
where
    M: rig_core::completion::CompletionModel,
{
    model
        .completion_request(prompt)
        .max_tokens(max_tokens)
        .build()
}

#[derive(Clone, Debug, Default)]
struct Answered {
    text: String,
    stop_reason: Option<String>,
    output_tokens: u64,
    thinking_tokens: u64,
    thinking_blocks: usize,
}

fn answered_of<R: serde::Serialize>(
    response: &rig_core::completion::CompletionResponse<R>,
) -> Answered {
    Answered {
        text: response
            .choice
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect(),
        stop_reason: serde_json::to_value(&response.raw_response)
            .ok()
            .and_then(|raw| raw.get("stop_reason")?.as_str().map(str::to_string)),
        output_tokens: response.usage.output_tokens,
        thinking_tokens: response.usage.reasoning_tokens,
        thinking_blocks: response
            .choice
            .iter()
            .filter(|block| matches!(block, AssistantContent::Reasoning(_)))
            .count(),
    }
}

async fn asked<M>(
    model: M,
    account: &RequestAccount,
    prompt: String,
    max_tokens: u64,
) -> Result<Answered, String>
where
    M: rig_core::completion::CompletionModel,
{
    let request = review_request(&model, prompt, max_tokens);
    let answered =
        account
            .model(model)
            .completion(request)
            .await
            .map_err(|error| match Refused::of(&error) {
                Some(refused) => refused.to_string(),
                None => "the model request through [agent] failed".to_string(),
            })?;
    Ok(answered_of(&answered))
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
            .map_err(StepFailure)?
            .text;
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
        let limit = self.clients.result_bytes().ok_or_else(|| {
            ReviewUnavailable(
                "the document names no [factory.context] max_result_bytes, so the candidate diff \
                 has no bound and was not sent"
                    .to_string(),
            )
        })?;
        let prompt = prompt_of(request, limit)?;
        let answer = completed(&self.clients, account, prompt)
            .await
            .map_err(ReviewUnavailable)?;
        judged(answer)
    }
}

fn prompt_of(request: &ReviewRequest<'_>, limit: usize) -> Result<String, ReviewUnavailable> {
    Ok(review_prompt(
        &request.binding.candidate.object.to_string(),
        request.subject,
        request.clauses,
        &request.facts.checks,
        bounded(request.diff, limit)?,
    ))
}

fn review_prompt(
    candidate: &str,
    subject: Option<&str>,
    clauses: &[String],
    checks: &[fiddle_runtime::factory::evaluation::CheckFact],
    diff: &str,
) -> String {
    let checks: Vec<String> = checks
        .iter()
        .map(|check| serde_json::to_string(check).unwrap_or_default())
        .collect();
    let selected = match subject {
        Some(subject) => format!("The selected advisory: {subject}."),
        None => "The work names no selected advisory for this review.".to_string(),
    };
    format!(
        "Review the candidate {candidate} against each clause.\n{selected}\nClauses:\n{}\nChecks:\n{}\n\
         The candidate's diff against its base:\n{diff}\n{VERDICT}",
        clauses.join("\n"),
        checks.join("\n")
    )
}

fn bounded(diff: &str, limit: usize) -> Result<&str, ReviewUnavailable> {
    match diff.len() <= limit {
        true => Ok(diff),
        false => Err(ReviewUnavailable(format!(
            "the candidate diff is {} bytes, above the {limit}-byte result limit of \
             [factory.context], so it was not sent for review",
            diff.len()
        ))),
    }
}

fn judged(answered: Answered) -> Result<Judgment, ReviewUnavailable> {
    let verdict = answered
        .text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(unwrapped)
        .map(str::trim)
        .unwrap_or_default();
    let conclusion = match verdict {
        verdict if verdict.eq_ignore_ascii_case(SATISFIED) => Conclusion::Satisfied,
        verdict if verdict.eq_ignore_ascii_case(UNSATISFIED) => Conclusion::Unsatisfied,
        _ => return Err(ReviewUnavailable(unanswered(&answered))),
    };
    Ok(Judgment {
        conclusion,
        rationale: answered.text,
        uncertainty: "low".to_string(),
        dispositions: vec![],
    })
}

fn unwrapped(line: &str) -> &str {
    EMPHASIS
        .iter()
        .find(|mark| {
            line.len() >= 2 * mark.len() && line.starts_with(**mark) && line.ends_with(**mark)
        })
        .map_or(line, |mark| &line[mark.len()..line.len() - mark.len()])
}

fn unanswered(answered: &Answered) -> String {
    let thinking = match answered.thinking_tokens {
        0 => String::new(),
        tokens => format!(" ({tokens} of them thinking)"),
    };
    let said = match answered.text.trim() {
        "" => format!(
            "the answer held {} thinking block{} and no text",
            answered.thinking_blocks,
            if answered.thinking_blocks == 1 {
                ""
            } else {
                "s"
            }
        ),
        text => format!(
            "the answer was: {}",
            text.chars().take(UNANSWERED_TEXT).collect::<String>()
        ),
    };
    format!(
        "the reviewer gave no verdict: stop reason {}, {} output tokens{thinking}; {said}",
        answered.stop_reason.as_deref().unwrap_or("unknown"),
        answered.output_tokens
    )
}

pub fn reviewer_over<M>(model: M, limit: usize, max_tokens: u64) -> Box<dyn SemanticReviewer + Send>
where
    M: rig_core::completion::CompletionModel + Clone + Send + Sync + 'static,
{
    Box::new(ReviewerOver {
        model,
        limit,
        max_tokens,
    })
}

struct ReviewerOver<M> {
    model: M,
    limit: usize,
    max_tokens: u64,
}

#[async_trait::async_trait]
impl<M> SemanticReviewer for ReviewerOver<M>
where
    M: rig_core::completion::CompletionModel + Clone + Send + Sync + 'static,
{
    fn debits_account(&self) -> bool {
        true
    }

    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        let account = request.account.ok_or_else(|| {
            ReviewUnavailable(
                "the review runs only under an attempt envelope, so it sent no request".to_string(),
            )
        })?;
        let prompt = prompt_of(request, self.limit)?;
        let answer = asked(self.model.clone(), account, prompt, self.max_tokens)
            .await
            .map_err(ReviewUnavailable)?;
        judged(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fiddle_runtime::factory::evaluation::CheckFact;

    const DIFF: &str = "diff --git a/go.mod b/go.mod\n-require golang.org/x/crypto v0.31.0\n+require golang.org/x/crypto v0.35.0\n";

    #[test]
    fn the_review_prompt_carries_the_candidate_diff() {
        let checks = vec![CheckFact {
            name: "fiddle/acceptance/cve.sh".to_string(),
            passed: true,
            exit_code: Some(0),
            outcome: "passed",
        }];
        let prompt = review_prompt(
            "b7075758",
            None,
            &["the change clears the advisory".to_string()],
            &checks,
            DIFF,
        );
        assert!(prompt.contains(DIFF), "{prompt}");
        assert!(prompt.contains("b7075758") && prompt.contains("clears the advisory"));
        assert!(prompt.contains(VERDICT));
    }

    #[test]
    fn a_diff_over_the_result_limit_is_refused_not_cut() {
        assert_eq!(bounded(DIFF, DIFF.len()), Ok(DIFF));
        let refused = bounded(DIFF, DIFF.len() - 1).unwrap_err();
        assert!(refused.0.contains(&DIFF.len().to_string()), "{}", refused.0);
    }

    #[test]
    fn a_thinking_only_reply_cut_by_max_tokens_is_refused_with_its_stop_reason() {
        let raw: rig_core::providers::anthropic::completion::CompletionResponse =
            serde_json::from_value(serde_json::json!({
                "model": "claude-sonnet-5-5",
                "id": "msg_review",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "thinking", "thinking": "", "signature": "c2lnbmF0dXJl"}],
                "stop_reason": "max_tokens",
                "stop_sequence": null,
                "usage": {"input_tokens": 1800, "output_tokens": 512},
            }))
            .unwrap();
        let response = rig_core::completion::CompletionResponse::try_from(raw).unwrap();
        let refused = judged(answered_of(&response)).unwrap_err();
        assert!(
            refused.0.contains("stop reason max_tokens"),
            "{}",
            refused.0
        );
        assert!(refused.0.contains("512 output tokens"), "{}", refused.0);
        assert!(refused.0.contains("1 thinking block"), "{}", refused.0);
        assert!(!refused.0.trim_end().ends_with(':'), "{}", refused.0);
    }

    #[test]
    fn the_review_request_carries_the_configured_output_limit() {
        let model = rig_core::test_utils::MockCompletionModel::new([]);
        assert_eq!(
            review_request(&model, "prompt".to_string(), 8192).max_tokens,
            Some(8192)
        );
        assert!(output_limit(Some(0)).is_err());
        assert!(output_limit(None).is_err());
        assert_eq!(output_limit(Some(8192)), Ok(8192));
    }

    const RUN_5: &str = "satisfied\n\nThe diff only bumps `golang.org/x/crypto` from v0.31.0 to v0.35.0 in `go.mod` and updates the matching `go.sum` entries. v0.35.0 appears to be the fix version for the x/crypto SSH denial-of-service advisory (CVE-2025-22869), though I'm going from memory because the selected advisory isn't named in the prompt. The bump is the minimum that clears it, nothing unrelated is touched, and the acceptance check `fiddle/acceptance/cve.sh` passed.\n\nOne thing looks odd but doesn't change the verdict: the `/go.mod` hash line is identical for v0.31.0 and v0.35.0. The two versions' `go.mod` files probably differ, so that hash may not be genuine. The original `go.sum` was already incomplete for a real module, so this is likely a fixture.";

    const RUN_6: &str = "**unsatisfied**\n\nThe version bump to v0.35.0 is the right target for CVE-2025-22869, and the acceptance check passed. The `go.sum` changes are the problem.\n\n- **Unchanged `/go.mod` hash:** the `golang.org/x/crypto v0.35.0/go.mod` line carries the same hash as v0.31.0 (`SNAjjKjl…`). Two different releases with different `go.mod` contents should not share one. v0.35.0 declares a newer Go version and newer `x/sys` and `x/term` requirements.\n- **Wrong source hash:** from memory, the real v0.35.0 source hash starts `b15kiHdr…`, not the `w6Rb9jHr…` in the diff. I could not verify this against a checksum database.\n- **Missing transitive entries:** the dependency bump would normally also touch `go.sum` entries for `x/sys` and similar modules, and possibly the `go` directive. The diff has neither.\n\nThe `go.sum` entries therefore look wrong or hand-edited, so I can't call the change a clean fix. The passing check may not validate checksums.";

    #[test]
    fn one_wrapping_of_markdown_emphasis_is_lifted_from_the_verdict() {
        let said = |text: &str| Answered {
            text: text.to_string(),
            ..Answered::default()
        };
        let judgment = judged(said(RUN_6)).unwrap();
        assert_eq!(judgment.conclusion, Conclusion::Unsatisfied);
        assert_eq!(judgment.rationale, RUN_6);
        for wrapped in [
            "**satisfied**",
            "__satisfied__",
            "*satisfied*",
            "_satisfied_",
            "`satisfied`",
            "** Satisfied **",
        ] {
            assert_eq!(
                judged(said(wrapped)).map(|judgment| judgment.conclusion),
                Ok(Conclusion::Satisfied),
                "{wrapped}"
            );
        }
        for refused in [
            "**satisfied**, mostly",
            "**satisfied",
            "satisfied.",
            "***satisfied***",
            "*_satisfied_*",
            "The change is fine.\n**satisfied**",
        ] {
            assert!(judged(said(refused)).is_err(), "{refused}");
        }
    }

    #[test]
    fn the_verdict_is_the_first_line_and_the_whole_text_is_the_rationale() {
        let said = |text: &str| Answered {
            text: text.to_string(),
            ..Answered::default()
        };
        let judgment = judged(said(RUN_5)).unwrap();
        assert_eq!(judgment.conclusion, Conclusion::Satisfied);
        assert_eq!(judgment.rationale, RUN_5);
        assert_eq!(
            judged(said("\n  Unsatisfied\nthe pin is wrong")).map(|judgment| judgment.conclusion),
            Ok(Conclusion::Unsatisfied)
        );
        assert!(judged(said("The change looks right.\nsatisfied")).is_err());
        assert!(judged(said("   \n  ")).is_err());
        assert!(judged(said("satisfied, mostly\nsee below")).is_err());
    }

    #[test]
    fn the_review_prompt_names_the_selected_advisory_or_says_there_is_none() {
        let named = review_prompt(
            "b7075758",
            Some("CVE-2025-22869 in golang.org/x/crypto v0.31.0, fixed in v0.35.0"),
            &["the change clears the selected advisory".to_string()],
            &[],
            DIFF,
        );
        assert!(named.contains("CVE-2025-22869"), "{named}");
        assert!(named.contains("fixed in v0.35.0"), "{named}");
        let unnamed = review_prompt("b7075758", None, &[], &[], DIFF);
        assert!(unnamed.contains("names no selected advisory"), "{unnamed}");
    }

    #[test]
    fn only_an_exact_verdict_is_a_judgment() {
        assert_eq!(
            judged(Answered {
                text: " Satisfied \n".to_string(),
                ..Answered::default()
            })
            .map(|judgment| judgment.conclusion),
            Ok(Conclusion::Satisfied)
        );
        assert_eq!(
            judged(Answered {
                text: "UNSATISFIED".to_string(),
                ..Answered::default()
            })
            .map(|judgment| judgment.conclusion),
            Ok(Conclusion::Unsatisfied)
        );
        let unavailable = judged(Answered {
            text: "I can't give a verdict, because I don't have the diff".to_string(),
            ..Answered::default()
        })
        .unwrap_err();
        assert!(
            unavailable.0.contains("I can't give a verdict"),
            "{}",
            unavailable.0
        );
        assert!(judged(Answered {
            text: "satisfied, mostly".to_string(),
            ..Answered::default()
        })
        .is_err());
    }
}
