use std::process::ExitCode;

use fiddle_cli::factory::{Application, FactSource, Gate};
use fiddle_runtime::effect::EffectDescriptor;
use fiddle_runtime::Protocol;

static EFFECTS: &[EffectDescriptor] = &[
    capability_extension::PUBLISH_EFFECT,
    capability_extension::TRACKER_EFFECT,
    capability_extension::SINK_EFFECT,
];

static FACTS: &[FactSource] = &[FactSource {
    fact: "fixture.text",
    path: "facts/fixture.text",
}];

static GATES: &[Gate] = &[
    Gate {
        capability: capability_extension::ANSWER,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer: &capability_extension::Reviewer,
        tail: capability_extension::tail,
        transport: None,
        profiles: None,
        developer: None,
    },
    Gate {
        capability: capability_extension::RELEASE,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer: &capability_extension::Reviewer,
        tail: capability_extension::release_tail,
        transport: None,
        profiles: None,
        developer: None,
    },
    Gate {
        capability: capability_extension::METERED,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer: &capability_extension::MeteredReviewer,
        tail: capability_extension::tail,
        transport: Some(Protocol::ChatCompletions),
        profiles: Some(capability_extension::metered_profiles),
        developer: Some(&capability_extension::MeteredDrafter),
    },
    Gate {
        capability: capability_extension::LOOKUP,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer: &capability_extension::MeteredReviewer,
        tail: capability_extension::tail,
        transport: Some(Protocol::ChatCompletions),
        profiles: Some(capability_extension::metered_profiles),
        developer: Some(&capability_extension::LookupDrafter),
    },
    Gate {
        capability: capability_extension::SURVEY,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer: &capability_extension::MeteredReviewer,
        tail: capability_extension::no_tail,
        transport: Some(Protocol::ChatCompletions),
        profiles: None,
        developer: None,
    },
];

static APPLICATION: Application = Application {
    effects: EFFECTS,
    registrations: capability_extension::registrations,
    facts: FACTS,
    gates: GATES,
};

fn main() -> ExitCode {
    fiddle_cli::factory::main(&APPLICATION)
}
