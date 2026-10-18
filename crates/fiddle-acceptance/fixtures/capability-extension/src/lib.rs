use fiddle_runtime::core::{EffectName, HumanDecisionRequirement, ProducerProfile};
use fiddle_runtime::effect::{
    AdapterError, AuthorizedEffect, DynEffect, EffectContext, EffectDescriptor, EffectError,
    EffectOutcome, EffectPhase, Executor, IntegrationOperation, ObservedState, StepParams,
};
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::evaluation::{
    Conclusion, Judgment, ReviewRequest, ReviewUnavailable, SemanticReview, SemanticReviewer,
    Validator,
};
use fiddle_runtime::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::registry::{
    Capability, ContractRequirements, EffectAuthority, Registration, ResourceClaim,
};
use fiddle_runtime::factory::runner::{Delivered, DeliveryClass, TailStep};

pub const PUBLISH: &str = "fixture.publish";

pub const PUBLISH_EFFECT: EffectDescriptor = EffectDescriptor {
    name: PUBLISH,
    minimum: HumanDecisionRequirement::Human,
    construct: unshipped,
};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct EchoInput {
    pub text: String,
    pub times: u32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct EchoOutput {
    pub echoed: Vec<String>,
}

struct Repeat;

impl PureStep for Repeat {
    type Input = EchoInput;
    type Output = EchoOutput;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "the text is repeated the requested number of times".to_string(),
        }
    }

    fn run(&self, input: EchoInput) -> Result<EchoOutput, StepFailure> {
        Ok(EchoOutput {
            echoed: (0..input.times).map(|_| input.text.clone()).collect(),
        })
    }
}

#[derive(Capability)]
#[capability(id = "fixture.echo", version = 1, input = EchoInput, output = EchoOutput)]
pub struct Echo;

impl Echo {
    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec!["fixture.text".to_string()],
            authority: vec![EffectAuthority {
                effect: EffectName::shipped(PUBLISH),
                minimum: HumanDecisionRequirement::Human,
            }],
            resources: vec![ResourceClaim {
                resource: "fixture.slot".to_string(),
                units: 1,
            }],
            acceptance: "the text is echoed the requested number of times".to_string(),
        }
    }

    fn compose(&self, input: EchoInput) -> Result<Plan<EchoOutput>, PlanError> {
        Ok(Plan::new(input, step("repeat", Repeat)?))
    }
}

pub fn registrations() -> Vec<Registration> {
    vec![
        Registration::new(|| Ok(Echo)),
        Registration::new(|| Ok(Answer)),
    ]
}

fn unshipped(
    _executor: &Executor<'_>,
    _params: &StepParams,
) -> Result<Box<dyn DynEffect>, EffectError> {
    Err(EffectError::Unbuildable {
        kind: EffectName::shipped(PUBLISH),
        reason: "the extension fixture declares this effect and performs no operation".to_string(),
    })
}

pub const TRACKER_LINK: &str = "fixture.tracker_link";

pub const TRACKER_EFFECT: EffectDescriptor = EffectDescriptor {
    name: TRACKER_LINK,
    minimum: HumanDecisionRequirement::Automatic,
    construct: unlinked,
};

pub const ANSWER: &str = "fixture.answer";

pub const MODEL_URL: &str = "CAPABILITY_EXTENSION_MODEL";

pub const REVIEWER_URL: &str = "CAPABILITY_EXTENSION_REVIEWER";

pub const TOKEN: &str = "CAPABILITY_EXTENSION_TOKEN";

pub const ORACLE_ROOT: &str = "tests/acceptance";

pub const ORACLE_CHECK: &str = "tests/acceptance/check.sh";

pub const TRACKER_SEGMENT: &str = "tracker-link";

pub const TRACKER_DIR: &str = "tracker";

pub const TRACKER_LINKS: &str = "links";

pub const TRACKER_ATTEMPTS: &str = "attempts";

pub const TRACKER_DOWN: &str = "down";

pub const TRACKER_HOLD: &str = "hold";

pub const SATISFIED: &str = "satisfied";

const HOLD_POLL: std::time::Duration = std::time::Duration::from_millis(50);

const HOLD_POLLS: u32 = 1200;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Brief {
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Draft {
    pub answer: String,
}

struct Implement;

impl PureStep for Implement {
    type Input = Brief;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "the draft answers the brief".to_string(),
        }
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: "a-model".to_string(),
            reasoning: "none".to_string(),
            prompt: "answer the brief".to_string(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".to_string(),
            feedback: "final_gate".to_string(),
        })
    }

    fn run(&self, input: Brief) -> Result<Draft, StepFailure> {
        let request = serde_json::json!({
            "model": "a-model",
            "messages": [{"role": "user", "content": input.text}],
        });
        let answer = ask(MODEL_URL, &request).map_err(StepFailure)?;
        Ok(Draft { answer })
    }
}

#[derive(Capability)]
#[capability(id = "fixture.answer", version = 1, input = Brief, output = Draft)]
pub struct Answer;

impl Answer {
    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![EffectAuthority {
                effect: EffectName::shipped(TRACKER_LINK),
                minimum: HumanDecisionRequirement::Automatic,
            }],
            resources: vec![],
            acceptance: "the draft answers the brief and the tracker links the candidate"
                .to_string(),
        }
    }

    fn compose(&self, input: Brief) -> Result<Plan<Draft>, PlanError> {
        Ok(Plan::new(input, step("implement", Implement)?))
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
            clauses: vec!["the draft answers the brief".to_string()],
        },
    }
}

pub struct Reviewer;

#[async_trait::async_trait]
impl SemanticReviewer for Reviewer {
    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        let asked = serde_json::json!({
            "model": "a-reviewer",
            "messages": [{
                "role": "user",
                "content": format!(
                    "{} {}",
                    request.binding.candidate.object,
                    request.clauses.join("; ")
                ),
            }],
        });
        let answer = ask(REVIEWER_URL, &asked).map_err(ReviewUnavailable)?;
        Ok(Judgment {
            conclusion: match answer == SATISFIED {
                true => Conclusion::Satisfied,
                false => Conclusion::Unsatisfied,
            },
            rationale: answer,
            uncertainty: "low".to_string(),
            dispositions: vec![],
        })
    }
}

pub fn tail() -> Vec<TailStep<'static>> {
    vec![TailStep {
        segment: TRACKER_SEGMENT,
        kind: EffectName::shipped(TRACKER_LINK),
        delivery: DeliveryClass::Convergent,
        effect: &link,
    }]
}

fn link(delivered: &Delivered<'_>) -> Result<Box<dyn DynEffect>, EffectError> {
    Ok(Box::new(Link {
        payload: delivered.candidate.object.as_str().to_string(),
    }))
}

struct Link {
    payload: String,
}

#[derive(Debug)]
pub struct TrackerDown;

impl std::fmt::Display for TrackerDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the tracker did not answer")
    }
}

impl std::error::Error for TrackerDown {}

impl AdapterError for TrackerDown {
    fn outcome(&self, _phase: EffectPhase) -> EffectOutcome {
        EffectOutcome::NotCommitted
    }
}

pub struct Linked(String);

impl ObservedState for Linked {
    type Value = String;

    fn describe(&self) -> String {
        format!("the tracker links {}", self.0)
    }

    fn reference(&self) -> Option<String> {
        Some(self.0.clone())
    }

    fn into_value(self) -> String {
        self.0
    }
}

#[async_trait::async_trait]
impl IntegrationOperation for Link {
    type State = Linked;
    type Error = TrackerDown;

    fn kind(&self) -> EffectName {
        EffectName::shipped(TRACKER_LINK)
    }

    fn target(&self) -> String {
        "fixture:tracker".to_string()
    }

    fn minimum(&self) -> HumanDecisionRequirement {
        HumanDecisionRequirement::Automatic
    }

    fn payload(&self) -> String {
        self.payload.clone()
    }

    async fn inspect(&self, ctx: &EffectContext) -> Result<Option<Linked>, TrackerDown> {
        let links = std::fs::read_to_string(ctx.work.join(TRACKER_DIR).join(TRACKER_LINKS))
            .unwrap_or_default();
        Ok(links
            .lines()
            .any(|line| line == self.payload)
            .then(|| Linked(self.payload.clone())))
    }

    async fn apply(
        &self,
        ctx: &EffectContext,
        _authorized: &AuthorizedEffect<Self>,
    ) -> Result<(), TrackerDown> {
        let tracker = ctx.work.join(TRACKER_DIR);
        appended(&tracker.join(TRACKER_ATTEMPTS), &self.payload)?;
        let mut polls = 0;
        while tracker.join(TRACKER_HOLD).exists() {
            if polls == HOLD_POLLS {
                return Err(TrackerDown);
            }
            std::thread::sleep(HOLD_POLL);
            polls += 1;
        }
        if tracker.join(TRACKER_DOWN).exists() {
            return Err(TrackerDown);
        }
        appended(&tracker.join(TRACKER_LINKS), &self.payload)
    }
}

fn appended(path: &std::path::Path, line: &str) -> Result<(), TrackerDown> {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| writeln!(file, "{line}"))
        .map_err(|_| TrackerDown)
}

fn unlinked(
    _executor: &Executor<'_>,
    _params: &StepParams,
) -> Result<Box<dyn DynEffect>, EffectError> {
    Err(EffectError::Unbuildable {
        kind: EffectName::shipped(TRACKER_LINK),
        reason: "the runner builds this effect from the retained candidate".to_string(),
    })
}

fn ask(variable: &str, request: &serde_json::Value) -> Result<String, String> {
    use std::io::{Read, Write};
    let base = std::env::var(variable).map_err(|_| format!("{variable} names no endpoint"))?;
    let unreachable = |_| format!("the endpoint {variable} names did not answer");
    let rest = base
        .strip_prefix("http://")
        .ok_or_else(|| format!("{variable} is not an http endpoint"))?;
    let (authority, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    let token = std::env::var(TOKEN).map_err(|_| format!("{TOKEN} holds no token"))?;
    let body = request.to_string();
    let mut stream = std::net::TcpStream::connect(authority).map_err(unreachable)?;
    write!(
        stream,
        "POST /{prefix}/chat/completions HTTP/1.1\r\nhost: {authority}\r\n\
         authorization: Bearer {token}\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .map_err(unreachable)?;
    let mut response = String::new();
    stream.read_to_string(&mut response).map_err(unreachable)?;
    let (_, reply) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("the endpoint {variable} names gave no body"))?;
    let reply: serde_json::Value = serde_json::from_str(reply)
        .map_err(|_| format!("the endpoint {variable} names gave no JSON body"))?;
    reply["choices"][0]["message"]["content"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("the endpoint {variable} names gave no message content"))
}
