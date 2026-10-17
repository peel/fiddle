use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use capability_extension::{Echo, EchoInput, EchoOutput, PUBLISH_EFFECT};
use fiddle_runtime::core::{EffectName, HumanDecisionRequirement};
use fiddle_runtime::effect::{EffectDescriptor, BUILT_IN};
use fiddle_runtime::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::registry::{
    AssemblyError, Capability, CapabilityDefinition, CapabilityRegistry, ContractRequirements,
    DispatchError, EffectAuthority, Registration,
};
use serde_json::{json, Value};

const UNREGISTERED: &str = "fixture.unregistered";

const UNREGISTERED_EFFECT: EffectDescriptor = EffectDescriptor {
    name: UNREGISTERED,
    minimum: HumanDecisionRequirement::Automatic,
    construct: PUBLISH_EFFECT.construct,
};

mod linked_here {
    use super::*;

    struct Wrap;

    impl PureStep for Wrap {
        type Input = EchoInput;
        type Output = Vec<String>;

        fn requirements(&self) -> ContractRequirements {
            ContractRequirements {
                facts: vec![],
                authority: vec![],
                resources: vec![],
                acceptance: "the text is wrapped".to_string(),
            }
        }

        fn run(&self, input: EchoInput) -> Result<Vec<String>, StepFailure> {
            Ok(vec![format!("<{}>", input.text)])
        }
    }

    fn requirements(effect: &'static str) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![EffectAuthority {
                effect: EffectName::shipped(effect),
                minimum: HumanDecisionRequirement::Automatic,
            }],
            resources: vec![],
            acceptance: "the text is wrapped once".to_string(),
        }
    }

    fn wrapped(input: EchoInput) -> Result<Plan<Vec<String>>, PlanError> {
        Ok(Plan::new(input, step("wrap", Wrap)?))
    }

    #[derive(Capability)]
    #[capability(id = "fixture.reply", version = 1, input = EchoInput, output = Vec<String>)]
    pub struct Reply;

    impl Reply {
        fn requirements() -> ContractRequirements {
            requirements(capability_extension::PUBLISH)
        }

        fn compose(&self, input: EchoInput) -> Result<Plan<Vec<String>>, PlanError> {
            wrapped(input)
        }
    }

    #[derive(Capability)]
    #[capability(id = "fixture.echo", version = 1, input = EchoInput, output = Vec<String>)]
    pub struct ShadowEcho;

    impl ShadowEcho {
        fn requirements() -> ContractRequirements {
            requirements(capability_extension::PUBLISH)
        }

        fn compose(&self, input: EchoInput) -> Result<Plan<Vec<String>>, PlanError> {
            wrapped(input)
        }
    }

    #[derive(Capability)]
    #[capability(id = "fixture.unbacked", version = 1, input = EchoInput, output = Vec<String>)]
    pub struct Unbacked;

    impl Unbacked {
        fn requirements() -> ContractRequirements {
            requirements(UNREGISTERED)
        }

        fn compose(&self, input: EchoInput) -> Result<Plan<Vec<String>>, PlanError> {
            wrapped(input)
        }
    }

    fn requiring(effects: &[(&'static str, HumanDecisionRequirement)]) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: effects
                .iter()
                .map(|(effect, minimum)| EffectAuthority {
                    effect: EffectName::shipped(effect),
                    minimum: *minimum,
                })
                .collect(),
            resources: vec![],
            acceptance: "the text is wrapped once".to_string(),
        }
    }

    #[derive(Capability)]
    #[capability(id = "fixture.half_backed", version = 1, input = EchoInput, output = Vec<String>)]
    pub struct HalfBacked;

    impl HalfBacked {
        fn requirements() -> ContractRequirements {
            requiring(&[
                (
                    capability_extension::PUBLISH,
                    HumanDecisionRequirement::Human,
                ),
                (UNREGISTERED, HumanDecisionRequirement::Automatic),
            ])
        }

        fn compose(&self, input: EchoInput) -> Result<Plan<Vec<String>>, PlanError> {
            wrapped(input)
        }
    }

    #[derive(Capability)]
    #[capability(id = "fixture.twice_declared", version = 1, input = EchoInput, output = Vec<String>)]
    pub struct TwiceDeclared;

    impl TwiceDeclared {
        fn requirements() -> ContractRequirements {
            requiring(&[
                (
                    capability_extension::PUBLISH,
                    HumanDecisionRequirement::Human,
                ),
                (
                    capability_extension::PUBLISH,
                    HumanDecisionRequirement::Automatic,
                ),
            ])
        }

        fn compose(&self, input: EchoInput) -> Result<Plan<Vec<String>>, PlanError> {
            wrapped(input)
        }
    }
}

use linked_here::{HalfBacked, Reply, ShadowEcho, TwiceDeclared, Unbacked};

fn counted<C: CapabilityDefinition>(made: &Arc<AtomicUsize>, make: fn() -> C) -> Registration {
    let made = Arc::clone(made);
    Registration::new(move || {
        made.fetch_add(1, Ordering::SeqCst);
        Ok(make())
    })
}

fn effects<'a>(extra: &'a [&'a EffectDescriptor]) -> Vec<&'a EffectDescriptor> {
    BUILT_IN.iter().chain(extra.iter().copied()).collect()
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn sources_naming(root: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(sources_naming(&path, needle));
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && std::fs::read_to_string(&path).unwrap().contains(needle)
        {
            found.push(path);
        }
    }
    found
}

fn depends_on(manifest: &Path, table: &str, package: &str) -> bool {
    let manifest: toml::Table = std::fs::read_to_string(manifest).unwrap().parse().unwrap();
    manifest
        .get(table)
        .and_then(toml::Value::as_table)
        .is_some_and(|dependencies| dependencies.contains_key(package))
}

fn core_edits_required(extension_id: &str) -> bool {
    let repository = repository();
    let fixture = repository.join("crates/fiddle-acceptance/fixtures/capability-extension");
    assert!(
        !sources_naming(&fixture.join("src"), extension_id).is_empty(),
        "the scan does not find `{extension_id}` where the extension declares it, so an \
         absence below proves nothing"
    );
    assert!(
        depends_on(
            &repository.join("crates/fiddle-runtime/Cargo.toml"),
            "dev-dependencies",
            "capability-extension"
        ),
        "the manifest reader does not find the one edge that exists, so an absence below \
         proves nothing"
    );
    let routed = ["fiddle-core", "fiddle-runtime", "fiddle-cli"]
        .iter()
        .flat_map(|krate| {
            let src = repository.join("crates").join(krate).join("src");
            let mut named = sources_naming(&src, extension_id);
            named.extend(sources_naming(&src, "capability_extension"));
            named
        })
        .collect::<Vec<_>>();
    let linked = ["fiddle-core", "fiddle-runtime", "fiddle-cli"]
        .iter()
        .any(|krate| {
            depends_on(
                &repository.join("crates").join(krate).join("Cargo.toml"),
                "dependencies",
                "capability-extension",
            )
        });
    !routed.is_empty() || linked
}

fn exercise(input: Value) -> Value {
    let extension_id = input["extension_id"].as_str().unwrap();
    let made = Arc::new(AtomicUsize::new(0));
    let linked = effects(&[&PUBLISH_EFFECT]);

    let registry = CapabilityRegistry::assemble(
        vec![counted(&made, || Echo), counted(&made, || Reply)],
        &linked,
    )
    .unwrap();
    let made_by_assembly = made.load(Ordering::SeqCst);
    let entry = registry.describe(extension_id).unwrap();
    let inspected = entry.descriptor() == &Echo::descriptor()
        && entry.contract() == &Echo::descriptor().contract().unwrap()
        && registry.describe("fixture.reply").is_some()
        && registry.describe("fixture.absent").is_none();
    let made_by_inspection = made.load(Ordering::SeqCst);
    let ran = registry
        .compose(extension_id, json!({"text": "hi", "times": 2}))
        .unwrap()
        .run()
        .unwrap();
    let extension_resolves = inspected
        && made_by_assembly == 0
        && made_by_inspection == 0
        && made.load(Ordering::SeqCst) == 1
        && serde_json::from_value::<EchoOutput>(ran.output).unwrap()
            == EchoOutput {
                echoed: vec!["hi".to_string(), "hi".to_string()],
            }
        && matches!(
            registry.compose("fixture.absent", json!({})),
            Err(DispatchError::Unknown { ref id }) if id == "fixture.absent"
        );

    let refused = Arc::new(AtomicUsize::new(0));
    let duplicate_rejected = match input["collision"].as_bool().unwrap() {
        false => false,
        true => {
            let colliding = CapabilityRegistry::assemble(
                vec![counted(&refused, || Echo), counted(&refused, || ShadowEcho)],
                &linked,
            );
            let corrected = CapabilityRegistry::assemble(
                vec![counted(&refused, || Echo), counted(&refused, || Reply)],
                &linked,
            );
            matches!(colliding, Err(AssemblyError::DuplicateId { ref id }) if id == extension_id)
                && corrected.is_ok()
        }
    };
    let unknown_contract_rejected = match input["unknown_contract"].as_bool().unwrap() {
        false => false,
        true => {
            let unknown = CapabilityRegistry::assemble(
                vec![counted(&refused, || Echo), counted(&refused, || Unbacked)],
                &linked,
            );
            let corrected = CapabilityRegistry::assemble(
                vec![counted(&refused, || Echo), counted(&refused, || Unbacked)],
                &effects(&[&PUBLISH_EFFECT, &UNREGISTERED_EFFECT]),
            );
            matches!(
                unknown,
                Err(AssemblyError::UnknownEffect { ref capability, ref effect })
                    if capability == "fixture.unbacked" && effect == UNREGISTERED
            ) && corrected.is_ok()
        }
    };

    json!({
        "extension_resolves": extension_resolves,
        "duplicate_rejected": duplicate_rejected,
        "unknown_contract_rejected": unknown_contract_rejected,
        "adapters_constructed_before_refusal": refused.load(Ordering::SeqCst),
        "core_edits_required": core_edits_required(extension_id),
    })
}

#[test]
fn assemble_a_static_registry_without_core_routing_edits() {
    let measured =
        exercise(json!({"extension_id":"fixture.echo","collision":true,"unknown_contract":true}));
    assert_eq!(measured["extension_resolves"], json!(true), "{measured:#}");
    assert_eq!(measured["duplicate_rejected"], json!(true), "{measured:#}");
    assert_eq!(
        measured["unknown_contract_rejected"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["adapters_constructed_before_refusal"],
        json!(0),
        "{measured:#}"
    );
    assert_eq!(
        measured["core_edits_required"],
        json!(false),
        "{measured:#}"
    );
}

#[test]
fn an_extension_whose_effect_the_build_does_not_link_is_refused_by_the_assembly() {
    let made = Arc::new(AtomicUsize::new(0));
    let refused = CapabilityRegistry::assemble(vec![counted(&made, || Echo)], &effects(&[]));
    assert_eq!(
        refused.err(),
        Some(AssemblyError::UnknownEffect {
            capability: "fixture.echo".to_string(),
            effect: capability_extension::PUBLISH.to_string(),
        })
    );
    assert_eq!(made.load(Ordering::SeqCst), 0);
}

#[test]
fn a_dispatch_reports_the_constructor_that_refused() {
    let registry = CapabilityRegistry::assemble(
        vec![Registration::new(|| {
            Err::<Echo, String>("the fixture has no credential".to_string())
        })],
        &effects(&[&PUBLISH_EFFECT]),
    )
    .unwrap();
    assert_eq!(
        registry
            .compose("fixture.echo", json!({"text": "hi", "times": 1}))
            .err(),
        Some(DispatchError::Construction {
            capability: "fixture.echo".to_string(),
            reason: "the fixture has no credential".to_string(),
        })
    );
}

#[test]
fn a_dispatch_refuses_a_boundary_input_its_capability_does_not_declare() {
    let registry = CapabilityRegistry::assemble(
        vec![Registration::new(|| Ok(Echo))],
        &effects(&[&PUBLISH_EFFECT]),
    )
    .unwrap();
    assert!(matches!(
        registry.compose("fixture.echo", json!({"text": 5})),
        Err(DispatchError::Compose(PlanError::BoundaryInput(_)))
    ));
}

#[test]
fn an_unlinked_effect_after_a_linked_one_is_refused_by_the_assembly() {
    let made = Arc::new(AtomicUsize::new(0));
    let refused = CapabilityRegistry::assemble(
        vec![counted(&made, || Echo), counted(&made, || HalfBacked)],
        &effects(&[&PUBLISH_EFFECT]),
    );
    assert_eq!(
        refused.err(),
        Some(AssemblyError::UnknownEffect {
            capability: "fixture.half_backed".to_string(),
            effect: UNREGISTERED.to_string(),
        })
    );
    let corrected = CapabilityRegistry::assemble(
        vec![counted(&made, || Echo), counted(&made, || HalfBacked)],
        &effects(&[&PUBLISH_EFFECT, &UNREGISTERED_EFFECT]),
    );
    assert!(corrected.is_ok());
    assert_eq!(made.load(Ordering::SeqCst), 0);
}

#[test]
fn a_contract_that_does_not_derive_is_refused_by_the_assembly() {
    let made = Arc::new(AtomicUsize::new(0));
    let refused = CapabilityRegistry::assemble(
        vec![counted(&made, || Echo), counted(&made, || TwiceDeclared)],
        &effects(&[&PUBLISH_EFFECT]),
    );
    assert_eq!(
        refused.err(),
        Some(AssemblyError::Contract {
            capability: "fixture.twice_declared".to_string(),
            source: PlanError::DuplicateAuthority(capability_extension::PUBLISH.to_string()),
        })
    );
    assert_eq!(made.load(Ordering::SeqCst), 0);
}
