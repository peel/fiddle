use fiddle_cli::factory::Approved;
use fiddle_runtime::agent::ProjectRules;
use fiddle_runtime::core::{EffectName, HumanDecisionRequirement, ProducerProfile};
use fiddle_runtime::effect::{
    AdapterError, AuthorizedEffect, DynEffect, EffectContext, EffectDescriptor, EffectError,
    EffectOutcome, EffectPhase, Executor, IntegrationOperation, ObservedState, StepParams,
};
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::agent_profile::{
    AgentProfile, AgentProfileId, Approval, DevelopmentFeedback, Sensor,
};
use fiddle_runtime::factory::claim::{Delivery, Inspection};
use fiddle_runtime::factory::context::{
    source_digest, ContextInputs, DeclaredCommands, RequestShape, SourceText,
};
use fiddle_runtime::factory::effect_delivery::{Barrier, ByClaim, Grant, GrantView};
use fiddle_runtime::factory::evaluation::{
    Conclusion, Draft as Drafting, Drafter, Judgment, ReviewRequest, ReviewUnavailable,
    SemanticReview, SemanticReviewer, SensorRefused, Validator,
};
use fiddle_runtime::factory::plan::{fan_out, step, Given, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::registry::{
    Capability, ContractRequirements, EffectAuthority, Registration, ResourceClaim,
};
use fiddle_runtime::factory::runner::{
    ClaimedDestination, Delivered, DeliveryClass, TailEffect, TailStep,
};
use fiddle_runtime::factory::tool_cache::{CacheKey, Observed, VisibilityGrant};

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
        Registration::new(|| Ok(Release)),
        Registration::new(|| Ok(Metered)),
        Registration::new(|| Ok(Lookup)),
        Registration::new(|| Ok(Census)),
        Registration::new(|| Ok(Overreach)),
        Registration::new(|| Ok(Checked)),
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
        effect: TailEffect::Applied(&link),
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

pub const RELEASE: &str = "fixture.release";

pub const SINK_PUBLISH: &str = "fixture.sink_publish";

pub const SINK_EFFECT: EffectDescriptor = EffectDescriptor {
    name: SINK_PUBLISH,
    minimum: HumanDecisionRequirement::Automatic,
    construct: unsunk,
};

pub const SINK_SEGMENT: &str = "sink-publish";

pub const SINK_URL: &str = "CAPABILITY_EXTENSION_SINK";

pub const BARRIER: &str = "CAPABILITY_EXTENSION_BARRIER";

pub const BARRIER_PARTIES: &str = "parties";

pub const BARRIER_ARRIVED: &str = "arrived-";

const SINK_RESOURCE: &str = "fixture:sink";

#[derive(Capability)]
#[capability(id = "fixture.release", version = 1, input = Brief, output = Draft)]
pub struct Release;

impl Release {
    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![EffectAuthority {
                effect: EffectName::shipped(SINK_PUBLISH),
                minimum: HumanDecisionRequirement::Automatic,
            }],
            resources: vec![],
            acceptance:
                "the draft answers the brief and the sink takes the accepted candidate once"
                    .to_string(),
        }
    }

    fn compose(&self, input: Brief) -> Result<Plan<Draft>, PlanError> {
        Ok(Plan::new(input, step("implement", Implement)?))
    }
}

pub fn release_tail() -> Vec<TailStep<'static>> {
    vec![TailStep {
        segment: SINK_SEGMENT,
        kind: EffectName::shipped(SINK_PUBLISH),
        delivery: DeliveryClass::Claimed,
        effect: TailEffect::Claimed(&sink),
    }]
}

fn sink(delivered: &Delivered<'_>) -> Result<Box<dyn ClaimedDestination>, EffectError> {
    arrive().map_err(|reason| EffectError::Unbuildable {
        kind: EffectName::shipped(SINK_PUBLISH),
        reason,
    })?;
    Ok(Box::new(SinkPublish {
        payload: serde_json::json!({
            "candidate": delivered.candidate.object,
            "digest": delivered.candidate.digest,
        })
        .to_string(),
    }))
}

fn arrive() -> Result<(), String> {
    let Ok(barrier) = std::env::var(BARRIER) else {
        return Ok(());
    };
    let barrier = std::path::PathBuf::from(barrier);
    let unreadable = |_| format!("the barrier {BARRIER} names cannot be read");
    let parties: usize = std::fs::read_to_string(barrier.join(BARRIER_PARTIES))
        .map_err(unreadable)?
        .trim()
        .parse()
        .map_err(|_| format!("the barrier {BARRIER} names holds no party count"))?;
    std::fs::write(
        barrier.join(format!("{BARRIER_ARRIVED}{}", std::process::id())),
        "",
    )
    .map_err(unreadable)?;
    for _ in 0..HOLD_POLLS {
        let arrived = std::fs::read_dir(&barrier)
            .map_err(unreadable)?
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(BARRIER_ARRIVED)
            })
            .count();
        if arrived >= parties {
            return Ok(());
        }
        std::thread::sleep(HOLD_POLL);
    }
    Err(format!("the barrier {BARRIER} names did not fill"))
}

struct SinkPublish {
    payload: String,
}

#[async_trait::async_trait]
impl ClaimedDestination for SinkPublish {
    fn barrier(&self) -> Barrier {
        Barrier::Unbarred
    }

    fn resource(&self) -> String {
        SINK_RESOURCE.to_string()
    }

    fn payload(&self) -> String {
        self.payload.clone()
    }

    async fn dispatch(&self, grant: &Grant<ByClaim>) -> Delivery {
        match exchange("/publish", grant.payload()) {
            Exchanged::Refused => Delivery::NotSent {
                proof: "the sink refused the connection before any byte was sent".to_string(),
            },
            Exchanged::Broken => Delivery::Unknown {
                reason: "the sink took the request and gave no receipt".to_string(),
            },
            Exchanged::Answered(receipt) => Delivery::Delivered { receipt },
        }
    }

    async fn inspect(&self, grant: &GrantView<'_>) -> Inspection {
        match exchange("/inspect", grant.payload()) {
            Exchanged::Answered(answer) => match answer.strip_prefix("received ") {
                Some(receipt) => Inspection::Committed {
                    receipt: receipt.to_string(),
                },
                None => Inspection::Unresolved {
                    reason: "the sink cannot say whether it took the payload".to_string(),
                },
            },
            Exchanged::Refused | Exchanged::Broken => Inspection::Unresolved {
                reason: "the sink did not answer the inspection".to_string(),
            },
        }
    }
}

enum Exchanged {
    Refused,
    Broken,
    Answered(String),
}

fn exchange(path: &str, body: &str) -> Exchanged {
    use std::io::{Read, Write};
    let Some(authority) = std::env::var(SINK_URL)
        .ok()
        .and_then(|base| base.strip_prefix("http://").map(str::to_string))
    else {
        return Exchanged::Refused;
    };
    let Ok(mut stream) = std::net::TcpStream::connect(&authority) else {
        return Exchanged::Refused;
    };
    let sent = write!(
        stream,
        "POST {path} HTTP/1.1\r\nhost: {authority}\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut response = String::new();
    if sent.is_err() || stream.read_to_string(&mut response).is_err() {
        return Exchanged::Broken;
    }
    match response.split_once("\r\n\r\n") {
        Some((head, answer)) if head.starts_with("HTTP/1.1 200") => {
            Exchanged::Answered(answer.to_string())
        }
        _ => Exchanged::Broken,
    }
}

fn unsunk(
    _executor: &Executor<'_>,
    _params: &StepParams,
) -> Result<Box<dyn DynEffect>, EffectError> {
    Err(EffectError::Unbuildable {
        kind: EffectName::shipped(SINK_PUBLISH),
        reason: "the runner builds this effect from the retained candidate".to_string(),
    })
}

pub const METERED: &str = "fixture.metered";

pub const WORKING: &str = "working";

const METERED_TURNS: u32 = 8;

const MAX_OUTPUT_TOKENS: u64 = 64;

const METERED_MODEL: &str = "a-model";

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Note {
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "terminal", content = "payload", rename_all = "snake_case")]
pub enum Concluded {
    Finished(Draft),
    NoChange(Note),
    NeedsInput(Note),
    Rejected(Note),
}

struct Develop;

impl PureStep for Develop {
    type Input = Brief;
    type Output = Concluded;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "the step returns one terminal value".to_string(),
        }
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: METERED_MODEL.to_string(),
            reasoning: "none".to_string(),
            prompt: "answer the brief or say why not".to_string(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".to_string(),
            feedback: "final_gate".to_string(),
        })
    }

    fn run(&self, _input: Brief) -> Result<Concluded, StepFailure> {
        Err(StepFailure(
            "the metered step runs only under an attempt envelope, so it sent no request"
                .to_string(),
        ))
    }

    fn run_given(&self, input: Brief, given: &Given<'_>) -> Result<Concluded, StepFailure> {
        let Some(account) = given.account() else {
            return self.run(input);
        };
        for _ in 0..METERED_TURNS {
            let answer = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| "the step could not start a runtime".to_string())?
                            .block_on(metered_answer(MODEL_URL, account, &input.text))
                    })
                    .join()
                    .unwrap_or_else(|_| Err("the model request did not finish".to_string()))
            })
            .map_err(StepFailure)?;
            if answer == WORKING {
                continue;
            }
            return serde_json::from_str(&answer)
                .map_err(|_| StepFailure("the model answered no terminal value".to_string()));
        }
        Err(StepFailure(format!(
            "the model returned no terminal value in {METERED_TURNS} turns"
        )))
    }
}

async fn metered_answer(
    variable: &str,
    account: &fiddle_runtime::agent::account::RequestAccount,
    text: &str,
) -> Result<String, String> {
    use fiddle_runtime::agent::account::Refused;
    use rig_core::completion::message::AssistantContent;
    use rig_core::completion::CompletionModel;
    let base = std::env::var(variable).map_err(|_| format!("{variable} names no endpoint"))?;
    let token = std::env::var(TOKEN).map_err(|_| format!("{TOKEN} holds no token"))?;
    let gateway = fiddle_runtime::completion_model(
        fiddle_runtime::Protocol::ChatCompletions,
        fiddle_runtime::Thinking::Default,
        &base,
        token,
        TOKEN,
        METERED_MODEL,
    )
    .map_err(|_| format!("no model client could be built for {variable}"))?;
    let request = gateway
        .model
        .completion_request(text)
        .max_tokens(MAX_OUTPUT_TOKENS)
        .build();
    let answered = account
        .model(gateway.model)
        .completion(request)
        .await
        .map_err(|error| match Refused::of(&error) {
            Some(refused) => refused.to_string(),
            None => format!("the model request to {variable} failed"),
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

#[derive(Capability)]
#[capability(id = "fixture.metered", version = 1, input = Brief, output = Concluded)]
pub struct Metered;

impl Metered {
    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![EffectAuthority {
                effect: EffectName::shipped(TRACKER_LINK),
                minimum: HumanDecisionRequirement::Automatic,
            }],
            resources: vec![],
            acceptance: "a finished draft passes the gate and the tracker links the candidate"
                .to_string(),
        }
    }

    fn compose(&self, input: Brief) -> Result<Plan<Concluded>, PlanError> {
        Ok(Plan::new(input, step("develop", Develop)?))
    }
}

pub const CHECKED: &str = "fixture.checked";

#[derive(Capability)]
#[capability(id = "fixture.checked", version = 1, input = Brief, output = Concluded)]
pub struct Checked;

impl Checked {
    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![EffectAuthority {
                effect: EffectName::shipped(TRACKER_LINK),
                minimum: HumanDecisionRequirement::Automatic,
            }],
            resources: vec![],
            acceptance: "a finished draft passes the checks and the tracker links the candidate"
                .to_string(),
        }
    }

    fn compose(&self, input: Brief) -> Result<Plan<Concluded>, PlanError> {
        Ok(Plan::new(input, step("develop", Develop)?))
    }
}

pub fn checked_validator() -> Validator {
    Validator {
        checks: vec![Check {
            program: "sh".to_string(),
            args: vec![ORACLE_CHECK.to_string()],
            success: Success::ExitZero,
        }],
        review: SemanticReview::NotDeclared,
    }
}

pub const DRAFT_CHECK: &str = "draft-check";

pub const STYLE_CHECK: &str = "style-check";

pub fn metered_profiles(acceptance: fiddle_runtime::core::DefinitionDigest) -> Approved {
    let sensor = |name: &str| Sensor {
        name: name.to_string(),
        clauses: vec![format!("the {name} reads the draft")],
        check: Check {
            program: "sh".to_string(),
            args: vec![format!("{ORACLE_ROOT}/sense-{name}.sh")],
            success: Success::ExitZero,
        },
    };
    let profile = |id: &str, feedback, sensors: Vec<String>, repairs| AgentProfile {
        id: AgentProfileId(id.to_string()),
        model: METERED_MODEL.to_string(),
        reasoning: "none".to_string(),
        guides: vec!["answer with the number alone".to_string()],
        context_policy: "bounded".to_string(),
        feedback,
        tools: vec![],
        sensors,
        repairs,
        acceptance,
    };
    Approved {
        approval: Approval {
            tools: vec![],
            sensors: vec![sensor(DRAFT_CHECK), sensor(STYLE_CHECK)],
            acceptance,
            repairs: 1,
        },
        profiles: vec![
            profile("guided", DevelopmentFeedback::FinalGate, vec![], 0),
            profile(
                "on-demand",
                DevelopmentFeedback::OnDemand,
                vec![DRAFT_CHECK.to_string()],
                0,
            ),
            profile("on-failure", DevelopmentFeedback::OnFailure, vec![], 1),
        ],
    }
}

pub struct MeteredDrafter;

#[async_trait::async_trait]
impl Drafter for MeteredDrafter {
    fn debits_account(&self) -> bool {
        true
    }

    async fn draft(&self, draft: &Drafting<'_>) -> Result<serde_json::Value, String> {
        let account = draft.account.ok_or_else(|| {
            "the metered developer runs only under an attempt envelope, so it sent no request"
                .to_string()
        })?;
        let failed = draft.failure.map_or(String::new(), |failure| {
            format!(" after {} failed checks", failure.failed.len())
        });
        let asked = format!(
            "{} attempt {}{failed}",
            draft.input["text"].as_str().unwrap_or_default(),
            draft.attempt
        );
        let answer = metered_answer(MODEL_URL, account, &asked).await?;
        let value: serde_json::Value = serde_json::from_str(&answer)
            .map_err(|_| "the model answered no terminal value".to_string())?;
        for name in [DRAFT_CHECK, STYLE_CHECK] {
            match draft.sensors.sense(name, &value).await {
                Ok(_) | Err(SensorRefused::NotOffered) => {}
                Err(other) => return Err(other.to_string()),
            }
        }
        Ok(value)
    }
}

pub struct MeteredReviewer;

#[async_trait::async_trait]
impl SemanticReviewer for MeteredReviewer {
    fn debits_account(&self) -> bool {
        true
    }

    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        let account = request.account.ok_or_else(|| {
            ReviewUnavailable(
                "the metered review runs only under an attempt envelope, so it sent no request"
                    .to_string(),
            )
        })?;
        let asked = format!(
            "{} {}",
            request.binding.candidate.object,
            request.clauses.join("; ")
        );
        let answer = metered_answer(REVIEWER_URL, account, &asked)
            .await
            .map_err(ReviewUnavailable)?;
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

pub const LOOKUP: &str = "fixture.lookup";

pub const LIBRARY_REVISION: &str = "library-v1";

pub const READ_TOOL: &str = "read_file";

const LOOKUP_TURNS: u32 = 8;

const LIBRARY_GRANT: &str = "library";

pub const LIBRARY_PATHS: [&str; 2] = ["src/library.rs", "src/notes.md"];

pub fn library(path: &str) -> Option<String> {
    match path {
        "src/library.rs" => Some(
            (0..160)
                .map(|n| format!("pub fn value_{n:03}() -> u32 {{ {n} }}\n"))
                .collect(),
        ),
        "src/notes.md" => Some(
            (0..160)
                .map(|n| format!("- note {n:03}: each value function returns its own index\n"))
                .collect(),
        ),
        _ => None,
    }
}

#[derive(Capability)]
#[capability(id = "fixture.lookup", version = 1, input = Brief, output = Concluded)]
pub struct Lookup;

impl Lookup {
    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![EffectAuthority {
                effect: EffectName::shipped(TRACKER_LINK),
                minimum: HumanDecisionRequirement::Automatic,
            }],
            resources: vec![],
            acceptance: "a finished draft read from the library passes the gate and the tracker \
                         links the candidate"
                .to_string(),
        }
    }

    fn compose(&self, input: Brief) -> Result<Plan<Concluded>, PlanError> {
        Ok(Plan::new(input, step("develop", Develop)?))
    }
}

pub struct LookupDrafter;

#[async_trait::async_trait]
impl Drafter for LookupDrafter {
    fn debits_account(&self) -> bool {
        true
    }

    async fn draft(&self, draft: &Drafting<'_>) -> Result<serde_json::Value, String> {
        use fiddle_runtime::agent::account::Refused;
        use rig_core::completion::message::AssistantContent;
        use rig_core::completion::{CompletionModel, Message};
        let account = draft.account.ok_or_else(|| {
            "the lookup developer runs only under an attempt envelope, so it sent no request"
                .to_string()
        })?;
        let context = draft.context.ok_or_else(|| {
            "the lookup developer runs only with a bounded context, so it sent no request"
                .to_string()
        })?;
        let gateway = gateway_of(MODEL_URL)?;
        let rules = ProjectRules::without_files(LIBRARY_REVISION);
        let pack = context
            .assemble(
                ContextInputs {
                    rules: &rules,
                    request: SourceText {
                        name: "brief".to_string(),
                        revision: "input".to_string(),
                        text: draft.input["text"].as_str().unwrap_or_default().to_string(),
                    },
                    commands: DeclaredCommands {
                        revision: LIBRARY_REVISION,
                        declared: &[],
                    },
                    repository_map: SourceText {
                        name: "library map".to_string(),
                        revision: LIBRARY_REVISION.to_string(),
                        text: LIBRARY_PATHS
                            .iter()
                            .map(|path| format!("{path}\n"))
                            .collect(),
                    },
                    diagnostics: vec![],
                },
                RequestShape::for_gateway(&gateway.model, vec![], MAX_OUTPUT_TOKENS),
            )
            .map_err(|refused| refused.to_string())?;
        let attempt = format!("attempt-{}", draft.attempt);
        let mut turns: Vec<Message> = Vec::new();
        for _ in 0..LOOKUP_TURNS {
            let model = account.model(gateway.model.clone());
            let request = pack
                .continued(model.model(), &attempt, &turns)
                .map_err(|refused| refused.to_string())?;
            let answered =
                model
                    .completion(request)
                    .await
                    .map_err(|error| match Refused::of(&error) {
                        Some(refused) => refused.to_string(),
                        None => format!("the model request to {MODEL_URL} failed"),
                    })?;
            let answer: String = answered
                .choice
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect();
            let Some(path) = answer.strip_prefix("read ").map(str::to_string) else {
                return serde_json::from_str(&answer)
                    .map_err(|_| "the model answered no terminal value".to_string());
            };
            let text = library(&path).ok_or_else(|| {
                "the model asked for a file the library does not hold".to_string()
            })?;
            let shown = context
                .answered(
                    CacheKey {
                        tool: READ_TOOL,
                        args: path.clone(),
                        grant: VisibilityGrant::of(LIBRARY_GRANT, LIBRARY_REVISION.as_bytes()),
                    },
                    Observed {
                        revision: source_digest(LIBRARY_REVISION),
                        epoch: context.cache().epoch(),
                    },
                    text,
                    false,
                )
                .map_err(|exhausted| exhausted.to_string())?;
            turns.push(Message::assistant(answer));
            turns.push(Message::user(format!(
                "RESULT OF {READ_TOOL} `{path}`:\n{shown}"
            )));
        }
        Err(format!(
            "the model returned no terminal value in {LOOKUP_TURNS} turns"
        ))
    }
}

fn gateway_of(variable: &str) -> Result<fiddle_runtime::gateway::Gateway, String> {
    let base = std::env::var(variable).map_err(|_| format!("{variable} names no endpoint"))?;
    let token = std::env::var(TOKEN).map_err(|_| format!("{TOKEN} holds no token"))?;
    fiddle_runtime::completion_model(
        fiddle_runtime::Protocol::ChatCompletions,
        fiddle_runtime::Thinking::Default,
        &base,
        token,
        TOKEN,
        METERED_MODEL,
    )
    .map_err(|_| format!("no model client could be built for {variable}"))
}

pub const SURVEY: &str = "fixture.survey";

pub const PROVIDER_URL: &str = "CAPABILITY_EXTENSION_PROVIDER";

pub const PROBE_LANES: u32 = 4;

pub const PROVIDER_POOL: &str = "provider_requests";

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Survey {
    pub items: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Probed {
    pub item: String,
    pub answer: String,
}

struct Split;

impl PureStep for Split {
    type Input = Survey;
    type Output = Vec<String>;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "each item of the survey becomes one probe".to_string(),
        }
    }

    fn run(&self, input: Survey) -> Result<Vec<String>, StepFailure> {
        Ok(input.items)
    }
}

struct Probe;

impl PureStep for Probe {
    type Input = String;
    type Output = Probed;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![ResourceClaim {
                resource: PROVIDER_POOL.to_string(),
                units: 1,
            }],
            acceptance: "the provider answers the probe".to_string(),
        }
    }

    fn run(&self, item: String) -> Result<Probed, StepFailure> {
        let answer = probe(&item).map_err(StepFailure)?;
        Ok(Probed { item, answer })
    }
}

struct Tally;

impl PureStep for Tally {
    type Input = Vec<Probed>;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "the draft names every answer the probes received".to_string(),
        }
    }

    fn run(&self, probed: Vec<Probed>) -> Result<Draft, StepFailure> {
        Ok(Draft {
            answer: probed
                .iter()
                .map(|probed| probed.answer.as_str())
                .collect::<Vec<_>>()
                .join(","),
        })
    }
}

#[derive(Capability)]
#[capability(id = "fixture.survey", version = 1, input = Survey, output = Draft)]
pub struct Census;

impl Census {
    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "every probe answers and the tally passes the gate".to_string(),
        }
    }

    fn compose(&self, input: Survey) -> Result<Plan<Draft>, PlanError> {
        let probes = fan_out("probes", PROBE_LANES, step("probe", Probe)?)?.join("tally", Tally)?;
        Ok(Plan::new(input, step("split", Split)?.sequence(probes)?))
    }
}

pub const OVERREACH: &str = "fixture.overreach";

struct OverreachingProbe;

impl PureStep for OverreachingProbe {
    type Input = String;
    type Output = Probed;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![EffectAuthority {
                effect: EffectName::shipped(SINK_PUBLISH),
                minimum: HumanDecisionRequirement::Automatic,
            }],
            resources: vec![ResourceClaim {
                resource: PROVIDER_POOL.to_string(),
                units: 1,
            }],
            acceptance: "the provider answers the probe".to_string(),
        }
    }

    fn run(&self, item: String) -> Result<Probed, StepFailure> {
        let answer = probe(&item).map_err(StepFailure)?;
        Ok(Probed { item, answer })
    }
}

#[derive(Capability)]
#[capability(id = "fixture.overreach", version = 1, input = Survey, output = Draft)]
pub struct Overreach;

impl Overreach {
    fn requirements() -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "every probe answers and the tally passes the gate".to_string(),
        }
    }

    fn compose(&self, input: Survey) -> Result<Plan<Draft>, PlanError> {
        let probes = fan_out("probes", PROBE_LANES, step("probe", OverreachingProbe)?)?
            .join("tally", Tally)?;
        Ok(Plan::new(input, step("split", Split)?.sequence(probes)?))
    }
}

pub fn no_tail() -> Vec<TailStep<'static>> {
    vec![]
}

fn probe(item: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    let base =
        std::env::var(PROVIDER_URL).map_err(|_| format!("{PROVIDER_URL} names no endpoint"))?;
    let unreachable = |_| format!("the endpoint {PROVIDER_URL} names did not answer");
    let rest = base
        .strip_prefix("http://")
        .ok_or_else(|| format!("{PROVIDER_URL} is not an http endpoint"))?;
    let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
    let mut stream = std::net::TcpStream::connect(authority).map_err(unreachable)?;
    write!(
        stream,
        "POST /probe HTTP/1.1\r\nhost: {authority}\r\ncontent-type: text/plain\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{item}",
        item.len()
    )
    .map_err(unreachable)?;
    let mut response = String::new();
    stream.read_to_string(&mut response).map_err(unreachable)?;
    match response.split_once("\r\n\r\n") {
        Some((head, answer)) if head.starts_with("HTTP/1.1 200") => Ok(answer.to_string()),
        _ => Err(format!("the endpoint {PROVIDER_URL} names gave no answer")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fiddle_runtime::agent::account::{Metering, RequestAccount};
    use fiddle_runtime::core::{
        BudgetLimits, CapabilityId, DefinitionDigest, DeploymentRule, Digest, GenerationId,
        InvocationRef, RequestKey, Spent, WorkKey,
    };
    use fiddle_runtime::effect::DeploymentPolicy;
    use fiddle_runtime::factory::artifact::{ArtifactKind, ArtifactRef, ObjectId};
    use fiddle_runtime::factory::budget::{
        CacheReport, ProviderContract, ReasoningReport, Reservation, UsageShape,
    };
    use fiddle_runtime::factory::evaluation::{review_within, EvaluationBinding, RuntimeFacts};
    use fiddle_runtime::factory::lease::{acquire, Admitted, Clock};
    use fiddle_runtime::factory::record::Purpose;
    use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
    use fiddle_runtime::factory::reservation::{
        envelope_id, open_account, reserve, EnvelopeRequest,
    };
    use fiddle_runtime::GitCli;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    struct Allowed;

    impl DeploymentPolicy for Allowed {
        fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
            DeploymentRule::Allow
        }
    }

    struct Fixed;

    impl Clock for Fixed {
        fn now_ms(&self) -> u64 {
            1_000
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(status.status.success(), "git {args:?}");
    }

    async fn account(dir: &Path, reference: &'static str) -> RequestAccount {
        let remote = dir.join("remote.git");
        let clone = dir.join("clone");
        git(
            dir,
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                remote.to_str().unwrap(),
            ],
        );
        git(
            dir,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        let invocation = reference.parse::<InvocationRef>().unwrap();
        let work = WorkKey::derive("fiddle", &invocation).unwrap();
        let generation =
            GenerationId::of(&RequestKey::derive(&work, "answer the brief", &[], &[]).unwrap());
        let cancel = CancellationToken::new();
        let authority = RecordAuthority::open(
            &clone,
            remote.to_str().unwrap(),
            "fiddle/meta",
            work,
            GitCli::new(
                PathBuf::from("git"),
                String::new(),
                "",
                std::time::Duration::from_secs(60),
            ),
            &cancel,
        )
        .await
        .unwrap();
        let scope = RecordScope {
            capability: CapabilityId(ANSWER),
            project: "fiddle",
            invocation_ref: reference,
            deployment: &Allowed,
            cancel: &cancel,
        };
        let Ok(Proceeded::Ran(Admitted { lease, head })) = acquire(
            &authority, &scope, &Fixed, None, generation, "fixture", 60_000,
        )
        .await
        else {
            panic!("the fixture acquires the lease");
        };
        let Ok(Proceeded::Ran(head)) = open_account(
            &authority,
            &scope,
            &Fixed,
            Some(&head),
            generation,
            BudgetLimits {
                max_calls: 10,
                max_processed_tokens: 1_000_000,
                max_cost_micros: None,
                expires_at_unix_ms: 1_000_000_000,
            },
            Spent {
                calls: 1,
                processed_tokens: 1_000,
                cost_micros: 0,
            },
            None,
        )
        .await
        else {
            panic!("the fixture opens the account");
        };
        let Ok(Proceeded::Ran(head)) = reserve(
            &authority,
            &scope,
            &Fixed,
            &lease,
            &head,
            EnvelopeRequest {
                label: "run".to_string(),
                purpose: Purpose::Implementation,
                allowance: Reservation {
                    calls: 5,
                    processed_tokens: 100_000,
                    cost: None,
                },
            },
        )
        .await
        else {
            panic!("the fixture reserves an envelope");
        };
        RequestAccount::open(
            &head,
            &lease,
            envelope_id(generation, lease.epoch(), "run"),
            Metering::Tokens(ProviderContract {
                shape: UsageShape {
                    cache: CacheReport::BesideInput,
                    reasoning: ReasoningReport::InsideOutput,
                },
                reports_usage: true,
                caps_output: true,
            }),
            Arc::new(Fixed),
            &cancel,
        )
        .unwrap()
    }

    #[test]
    fn the_answer_step_sends_no_model_request_under_a_budget_it_does_not_debit() {
        let dir = tempfile::tempdir().unwrap();
        let account = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(account(dir.path(), "jira:ISP-X1"));
        let (stop, endpoint) = counting(MODEL_URL);
        std::env::set_var(TOKEN, "fixture-token");
        let plan = Plan::new(
            Brief {
                text: "42".to_string(),
            },
            step("implement", Implement).unwrap(),
        );
        let refused = plan
            .advance_within(&BTreeMap::new(), &|_| false, Some(&account))
            .err()
            .map(|error| error.to_string());
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            endpoint.join().unwrap(),
            0,
            "the model endpoint received a connection from a step the envelope did not debit"
        );
        assert_eq!(
            refused,
            Some(format!(
                "the step at `implement` failed: the agent step declares a producer and does \
                 not debit its model requests, so it does not run under the attempt envelope {}",
                account.envelope()
            ))
        );
        assert!(account.statement().requests.is_empty());
    }

    #[test]
    fn the_reviewer_sends_no_model_request_under_a_budget_it_does_not_debit() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let account = runtime.block_on(account(dir.path(), "jira:ISP-X2"));
        let (stop, endpoint) = counting(REVIEWER_URL);
        std::env::set_var(TOKEN, "fixture-token");
        let object = ObjectId::parse("0123456789abcdef0123456789abcdef01234567").unwrap();
        let binding = EvaluationBinding {
            candidate: ArtifactRef {
                object: object.clone(),
                digest: Digest([1; 32]),
                kind: ArtifactKind::Candidate,
            },
            requirements: Digest([2; 32]),
            rules: Digest([3; 32]),
            validator: DefinitionDigest(Digest([4; 32])),
            environment: Digest([5; 32]),
        };
        let facts = RuntimeFacts {
            base: object.clone(),
            candidate: object,
            files: vec![],
            oracle_edits: vec![],
            checks: vec![],
        };
        let clauses = vec!["the draft answers the brief".to_string()];
        let refused = runtime
            .block_on(review_within(
                &Reviewer,
                &ReviewRequest {
                    binding: &binding,
                    subject: None,
                    clauses: &clauses,
                    facts: &facts,
                    diff: "",
                    account: Some(&account),
                },
            ))
            .err();
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            endpoint.join().unwrap(),
            0,
            "the reviewer endpoint received a connection from a review the envelope did not debit"
        );
        assert_eq!(
            refused,
            Some(ReviewUnavailable(format!(
                "the semantic reviewer does not debit its model requests, so it does not run \
                 under the attempt envelope {}",
                account.envelope()
            )))
        );
        assert!(account.statement().requests.is_empty());
    }

    fn counting(
        variable: &str,
    ) -> (
        Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<usize>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        std::env::set_var(
            variable,
            format!("http://{}/v1", listener.local_addr().unwrap()),
        );
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watching = stop.clone();
        let endpoint = std::thread::spawn(move || {
            let mut connections = 0;
            while !watching.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((socket, _)) => {
                        connections += 1;
                        drop(socket);
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
                }
            }
            connections
        });
        (stop, endpoint)
    }
}
