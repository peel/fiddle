use std::process::ExitCode;

use fiddle_cli::factory::{Application, FactSource, Gate};
use fiddle_runtime::effect::EffectDescriptor;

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
    },
    Gate {
        capability: capability_extension::RELEASE,
        root: capability_extension::ORACLE_ROOT,
        validator: capability_extension::validator,
        reviewer: &capability_extension::Reviewer,
        tail: capability_extension::release_tail,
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
