use std::process::ExitCode;

use std::sync::Arc;

use fiddle_cli::factory::{Application, Clients, FactSource, Gate};
use fiddle_runtime::core::CapabilityId;
use fiddle_runtime::effect::EffectDescriptor;
use fiddle_runtime::factory::evaluation::{Drafter, SemanticReviewer};
use fiddle_runtime::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::registry::{
    CapabilityDefinition, CapabilityDescriptor, ContractRequirements, Registration,
};
use fiddle_runtime::Protocol;

const TEXT_FACT: &str = "fixture.text";

const RECITE: &str = "fixture.recite";

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Recital {
    text: String,
}

fn reading(acceptance: &str) -> ContractRequirements {
    ContractRequirements {
        facts: vec![TEXT_FACT.to_string()],
        authority: vec![],
        resources: vec![],
        acceptance: acceptance.to_string(),
    }
}

struct Read;

impl PureStep for Read {
    type Input = Recital;
    type Output = Recital;

    fn requirements(&self) -> ContractRequirements {
        reading("the node reads the stub fact before it recites the text")
    }

    fn run(&self, input: Recital) -> Result<Recital, StepFailure> {
        Ok(input)
    }
}

struct Recite;

impl CapabilityDefinition for Recite {
    type Input = Recital;
    type Output = Recital;

    fn compose(&self, input: Recital) -> Result<Plan<Recital>, PlanError> {
        Ok(Plan::new(input, step("read", Read)?))
    }

    fn descriptor() -> CapabilityDescriptor {
        CapabilityDescriptor::of::<Recite>(
            CapabilityId(RECITE),
            1,
            reading("a node that requires a stub fact runs"),
        )
    }
}

static EFFECTS: &[EffectDescriptor] = &[
    capability_extension::PUBLISH_EFFECT,
    capability_extension::TRACKER_EFFECT,
    capability_extension::SINK_EFFECT,
];

static FACTS: &[FactSource] = &[FactSource {
    fact: TEXT_FACT,
    path: "facts/fixture.text",
}];

fn reviewer(_clients: &Arc<Clients>) -> Box<dyn SemanticReviewer + Send> {
    Box::new(capability_extension::Reviewer)
}

fn metered_reviewer(_clients: &Arc<Clients>) -> Box<dyn SemanticReviewer + Send> {
    Box::new(capability_extension::MeteredReviewer)
}

fn metered_drafter(_clients: &Arc<Clients>) -> Box<dyn Drafter + Send> {
    Box::new(capability_extension::MeteredDrafter)
}

fn lookup_drafter(_clients: &Arc<Clients>) -> Box<dyn Drafter + Send> {
    Box::new(capability_extension::LookupDrafter)
}

fn unmetered(_clients: &Clients) -> Option<Protocol> {
    None
}

fn chat_completions(_clients: &Clients) -> Option<Protocol> {
    Some(Protocol::ChatCompletions)
}

fn registrations(_clients: &Arc<Clients>) -> Vec<Registration> {
    let mut linked = capability_extension::registrations();
    linked.push(Registration::new(|| Ok(Recite)));
    linked
}

static GATES: &[Gate] = &[
    Gate {
        subject: None,
        capability: capability_extension::ANSWER,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer,
        tail: capability_extension::tail,
        transport: unmetered,
        profiles: None,
        developer: None,
    },
    Gate {
        subject: None,
        capability: capability_extension::RELEASE,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer,
        tail: capability_extension::release_tail,
        transport: unmetered,
        profiles: None,
        developer: None,
    },
    Gate {
        subject: None,
        capability: capability_extension::METERED,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer: metered_reviewer,
        tail: capability_extension::tail,
        transport: chat_completions,
        profiles: Some(capability_extension::metered_profiles),
        developer: Some(metered_drafter),
    },
    Gate {
        subject: None,
        capability: capability_extension::CHECKED,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::checked_validator,
        reviewer: metered_reviewer,
        tail: capability_extension::tail,
        transport: chat_completions,
        profiles: Some(capability_extension::metered_profiles),
        developer: Some(metered_drafter),
    },
    Gate {
        subject: None,
        capability: capability_extension::LOOKUP,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer: metered_reviewer,
        tail: capability_extension::tail,
        transport: chat_completions,
        profiles: Some(capability_extension::metered_profiles),
        developer: Some(lookup_drafter),
    },
    Gate {
        subject: None,
        capability: capability_extension::SURVEY,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer: metered_reviewer,
        tail: capability_extension::no_tail,
        transport: chat_completions,
        profiles: None,
        developer: None,
    },
    Gate {
        subject: None,
        capability: capability_extension::OVERREACH,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer: metered_reviewer,
        tail: capability_extension::no_tail,
        transport: chat_completions,
        profiles: None,
        developer: None,
    },
];

static APPLICATION: Application = Application {
    effects: EFFECTS,
    registrations,
    facts: FACTS,
    gates: GATES,
    observing: &[],
};

fn main() -> ExitCode {
    fiddle_cli::factory::main(&APPLICATION)
}
