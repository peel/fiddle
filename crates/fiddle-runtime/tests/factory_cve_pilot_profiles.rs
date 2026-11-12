use std::collections::BTreeMap;
use std::path::Path;

use fiddle_runtime::cve::factory::{pilot_profiles, validator, PILOT_GUIDE, PILOT_SENSOR};
use fiddle_runtime::factory::agent_profile::{
    AgentProfile, AgentProfileId, DevelopmentFeedback, Profiles,
};
use fiddle_runtime::factory::comparison::{Arm, Manifest, Pilot};

const CAPABILITY: &str = "cve_mitigate";

fn root() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

fn manifest() -> Manifest {
    Manifest::parse(&std::fs::read(root().join("tests/fixtures/factory/cve-pilot.json")).unwrap())
        .unwrap()
}

#[test]
fn the_cve_gate_approves_the_four_pilot_arms_and_keeps_current_the_default() {
    let acceptance = validator().digest().unwrap();
    let (approval, profiles) = pilot_profiles(acceptance);
    let registry =
        Profiles::register(&approval, AgentProfile::current(acceptance), profiles).unwrap();
    assert_eq!(registry.default_profile().profile().id.0, "current");
    assert_eq!(
        registry.default_profile().profile(),
        &AgentProfile::current(acceptance),
        "the production default is unchanged"
    );
    let manifest = manifest();
    let registries = BTreeMap::from([(CAPABILITY.to_string(), registry)]);
    let pilot = Pilot::validate(manifest.clone(), &registries).unwrap();
    let mut seen = BTreeMap::new();
    for spec in &manifest.arms {
        let selected = pilot.profile(spec.arm, CAPABILITY).unwrap();
        let profile = selected.profile();
        assert_eq!(profile.id, AgentProfileId(spec.profile.clone()));
        assert_eq!(profile.acceptance, acceptance);
        seen.insert(
            spec.arm,
            (
                profile.feedback,
                profile.guides.clone(),
                profile.sensors.clone(),
                profile.repairs,
            ),
        );
    }
    let guided = vec![PILOT_GUIDE.to_string()];
    assert_eq!(
        seen,
        BTreeMap::from([
            (
                Arm::MinimalFinalGate,
                (DevelopmentFeedback::FinalGate, vec![], vec![], 0)
            ),
            (
                Arm::GuidedFinalGate,
                (DevelopmentFeedback::FinalGate, guided.clone(), vec![], 0)
            ),
            (
                Arm::GuidedOnDemand,
                (
                    DevelopmentFeedback::OnDemand,
                    guided.clone(),
                    vec![PILOT_SENSOR.to_string()],
                    0
                )
            ),
            (
                Arm::GuidedOnFailure,
                (DevelopmentFeedback::OnFailure, guided, vec![], 1)
            ),
        ])
    );
    assert!(
        root()
            .join("tests/fixtures/factory/pilot-cve/guides")
            .join(format!("{PILOT_GUIDE}.md"))
            .is_file(),
        "the guide the guided profiles name exists as text"
    );
}
