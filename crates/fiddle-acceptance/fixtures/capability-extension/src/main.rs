use std::process::ExitCode;

use fiddle_cli::factory::{Application, FactSource};
use fiddle_runtime::effect::EffectDescriptor;

static EFFECTS: &[EffectDescriptor] = &[capability_extension::PUBLISH_EFFECT];

static FACTS: &[FactSource] = &[FactSource {
    fact: "fixture.text",
    path: "facts/fixture.text",
}];

static APPLICATION: Application = Application {
    effects: EFFECTS,
    registrations: capability_extension::registrations,
    facts: FACTS,
};

fn main() -> ExitCode {
    fiddle_cli::factory::main(&APPLICATION)
}
