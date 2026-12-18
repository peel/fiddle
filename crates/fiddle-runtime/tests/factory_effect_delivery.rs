use std::collections::BTreeMap;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fiddle_runtime::agent::spend::SpendHook;
use fiddle_runtime::core::{
    effect_id, payload_hash, CapabilityId, DeploymentRule, Digest, EffectId, EffectName,
    FactBinding, GenerationId, HumanDecisionRequirement, InvocationRef, RequestKey, WorkKey,
};
use fiddle_runtime::effect::{registered, DeploymentPolicy};
use fiddle_runtime::factory::artifact::{ArtifactKind, ArtifactRef, ObjectReader, ObjectWriter};
use fiddle_runtime::factory::claim::{
    run, ArrivalBarred, ClaimError, ClaimOutcome, ClaimPhase, ClaimedEffect, Delivery, DispatchBar,
    Inspection,
};
use fiddle_runtime::factory::decision::{
    decide, pending, persist, Approval, Current, InteractionSource, Interpreter, Outcome, Proposal,
    Question, Recorder, Response,
};
use fiddle_runtime::factory::effect_delivery::{
    Barrier, ByClaim, ByKey, ByRevision, ByValue, ClaimedAdapter, ConditionalAdapter, Conditioned,
    Converged, ConvergentAdapter, DeliveryClass, DeliveryDescriptor, DeliveryEffects,
    DeliveryError, DeliveryExecutor, DeliveryProposal, DeliveryRequest, DestinationError, Fault,
    Grant, KeyedAdapter, LinkError, StepAuthority,
};
use fiddle_runtime::factory::lease::{acquire, Admitted, ClaimRequest, Clock, LeaseError};
use fiddle_runtime::factory::record::WorkRecord;
use fiddle_runtime::factory::record_authority::{Proceeded, RecordAuthority, RecordScope};
use fiddle_runtime::factory::registry::{ContractRequirements, EffectAuthority};
use fiddle_runtime::git::GitCli;
use fiddle_runtime::human::interpret::InterpretationBounds;
use fiddle_runtime::human::validate::Decider;
use rig_core::test_utils::{MockCompletionModel, MockTurn};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const PROJECT: &str = "fiddle";
const INVOCATION: &str = "jira:ISP-D";
const NAMESPACE: &str = "fiddle/meta";
const TOKEN: &str = "fixture-token";
const PATIENT: Duration = Duration::from_secs(60);
const TERM_MS: u64 = 10_000;
const ACQUIRED_AT: u64 = 1_000;
const SUCCEEDED_AT: u64 = ACQUIRED_AT + TERM_MS + 1_000;
const PAYLOAD: &str = "approved-body";
const TAMPERED: &str = "tampered-body";
const RESOURCE: &str = "item-7";

const CONVERGENT: &str = "fixture.state_converged";
const KEYED: &str = "fixture.keyed_sent";
const CONDITIONAL: &str = "fixture.revision_written";
const CLAIMED: &str = "fixture.claimed_posted";
const REVIEWED: &str = "fixture.state_reviewed";
const ESCALATED: &str = "fixture.state_escalated";
const CLASSES: [&str; 4] = ["convergent", "native-key", "conditional", "claimed"];

static LINKED: &[DeliveryDescriptor] = &[
    DeliveryDescriptor {
        name: CONVERGENT,
        minimum: HumanDecisionRequirement::Automatic,
        delivery: DeliveryClass::Convergent,
    },
    DeliveryDescriptor {
        name: KEYED,
        minimum: HumanDecisionRequirement::Automatic,
        delivery: DeliveryClass::NativeKey,
    },
    DeliveryDescriptor {
        name: CONDITIONAL,
        minimum: HumanDecisionRequirement::Automatic,
        delivery: DeliveryClass::Conditional,
    },
    DeliveryDescriptor {
        name: CLAIMED,
        minimum: HumanDecisionRequirement::Automatic,
        delivery: DeliveryClass::Claimed,
    },
    DeliveryDescriptor {
        name: REVIEWED,
        minimum: HumanDecisionRequirement::Human,
        delivery: DeliveryClass::Convergent,
    },
    DeliveryDescriptor {
        name: ESCALATED,
        minimum: HumanDecisionRequirement::Automatic,
        delivery: DeliveryClass::Convergent,
    },
];

const LEGACY_TARGET: &str = "fixture/target";

const LEGACY_IDENTITIES: &[(&str, HumanDecisionRequirement, &str)] = &[
    (
        "ensure_branch_published",
        HumanDecisionRequirement::Automatic,
        "e2a7ef783f6800db",
    ),
    (
        "ensure_pull_request",
        HumanDecisionRequirement::Automatic,
        "f5569c8c1f3ea2d4",
    ),
    (
        "ensure_check_requested",
        HumanDecisionRequirement::Automatic,
        "2e2f35a8fcfa5df0",
    ),
    (
        "publish_decision_request",
        HumanDecisionRequirement::Automatic,
        "cfb3f63ad029125a",
    ),
    (
        "ensure_pull_request_ready",
        HumanDecisionRequirement::Human,
        "741ce1b22c0e2ed6",
    ),
    (
        "ensure_pull_request_body",
        HumanDecisionRequirement::Automatic,
        "50954907387e357c",
    ),
    (
        "pull_request_answered",
        HumanDecisionRequirement::Automatic,
        "b83341fe0187287c",
    ),
    (
        "jira.issue_filed",
        HumanDecisionRequirement::Automatic,
        "6d159cca831aa2f8",
    ),
    (
        "jira.comment_added",
        HumanDecisionRequirement::Automatic,
        "842b212dcbb8c2b9",
    ),
    (
        "jira.issue_transitioned",
        HumanDecisionRequirement::Automatic,
        "9f1cb742655f92c3",
    ),
    (
        "jira.pull_request_linked",
        HumanDecisionRequirement::Automatic,
        "d1f93185b9b5f5dd",
    ),
    (
        "ledger.records_appended",
        HumanDecisionRequirement::Automatic,
        "5ddc150031bdcc04",
    ),
    (
        "factory.record_updated",
        HumanDecisionRequirement::Automatic,
        "753c7bd731fafff2",
    ),
];

#[test]
fn route_mutating_adapters_through_typed_delivery_grants() {
    let measured = exercise(
        json!({"classes":["convergent","native-key","conditional","claimed"],"tamper":["payload","epoch"]}),
    );
    println!("{measured}");
    assert_eq!(measured["each_class_uses_own_safe_protocol"], json!(true));
    assert_eq!(measured["tampered_dispatches"], json!(0));
    assert_eq!(measured["raw_grant_construction_rejected"], json!(true));
    assert_eq!(measured["legacy_effect_ids_same"], json!(true));
    assert_eq!(
        measured["tampered_attempts"],
        json!(12),
        "{}",
        measured["tampered"]
    );
    assert_eq!(
        measured["tampered"]
            .as_array()
            .unwrap()
            .iter()
            .map(|attempt| format!(
                "{} {} -> {}",
                attempt["class"].as_str().unwrap(),
                attempt["tamper"].as_str().unwrap(),
                attempt["outcome"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        vec![
            "convergent payload -> payload_diverged",
            "convergent epoch -> epoch_diverged",
            "native-key payload -> payload_diverged",
            "native-key epoch -> epoch_diverged",
            "conditional payload -> payload_diverged",
            "conditional epoch -> epoch_diverged",
            "claimed payload -> payload_diverged",
            "claimed epoch -> epoch_diverged",
            "convergent superseded -> superseded",
            "native-key superseded -> superseded",
            "conditional superseded -> superseded",
            "claimed superseded -> superseded",
        ]
    );
    assert_eq!(
        measured["record_claims"],
        json!([{"operation": CLAIMED, "phase": "committed"}]),
        "{measured}"
    );
    assert_eq!(
        measured["valid_dispatches_per_class"],
        json!({"convergent": 4, "native-key": 2, "conditional": 2, "claimed": 1}),
        "{measured}"
    );
}

fn exercise(input: Value) -> Value {
    let classes: Vec<&str> = input["classes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|class| class.as_str().unwrap())
        .collect();
    let tamper: Vec<&str> = input["tamper"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kind| kind.as_str().unwrap())
        .collect();
    let world = World::new(INVOCATION);
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let adapters = Adapters::start(&world, &clock);
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = requirements(&[CONVERGENT, KEYED, CONDITIONAL, CLAIMED]);
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::RequireHuman);
    let scope = scope(&deployment, &cancel);
    let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
    let step = step(&[CONVERGENT, KEYED, CONDITIONAL, CLAIMED]);
    let precondition = adapters.revision.destination.current_revision();

    let approver = Approver::new(&world, &authority, &admitted, &clock);
    for class in &classes {
        approver.approval(class, PAYLOAD);
    }
    let mut tampered = Vec::new();
    let mut attempt_tampered = |class: &str, kind: &str, lease: &Admitted, epoch: u64| {
        let payload = match kind {
            "payload" => TAMPERED,
            _ => PAYLOAD,
        };
        let proposal = proposal(class, payload, epoch, &precondition);
        let request = DeliveryRequest {
            lease: &lease.lease,
            step: &step,
            proposal: &proposal,
            decision: Some(approver.approval(class, PAYLOAD)),
        };
        let before = adapters.of(class).arrivals().len();
        let outcome = deliver(&executor, class, request, &adapters);
        let arrived = adapters.of(class).arrivals().len() - before;
        tampered.push(json!({"class": class, "tamper": kind, "outcome": outcome["outcome"], "arrived": arrived}));
    };
    for class in &classes {
        for kind in &tamper {
            let epoch = match *kind {
                "epoch" => admitted.lease.epoch() + 1,
                _ => admitted.lease.epoch(),
            };
            attempt_tampered(class, kind, &admitted, epoch);
        }
    }

    let valid_before: BTreeMap<&str, usize> = classes
        .iter()
        .map(|class| (*class, adapters.of(class).arrivals().len()))
        .collect();
    let runs: BTreeMap<&str, Vec<Value>> = classes
        .iter()
        .map(|class| {
            let outcomes = (0..2)
                .map(|_| {
                    let proposal = proposal(class, PAYLOAD, admitted.lease.epoch(), &precondition);
                    let request = DeliveryRequest {
                        lease: &admitted.lease,
                        step: &step,
                        proposal: &proposal,
                        decision: Some(approver.approval(class, PAYLOAD)),
                    };
                    deliver(&executor, class, request, &adapters)
                })
                .collect();
            (*class, outcomes)
        })
        .collect();

    let valid_after: BTreeMap<&str, usize> = classes
        .iter()
        .map(|class| (*class, adapters.of(class).arrivals().len()))
        .collect();
    clock.set(SUCCEEDED_AT);
    let successor = admit(&world.authority("b"), &clock, "successor");
    for class in &classes {
        if tamper.contains(&"epoch") {
            attempt_tampered(class, "superseded", &admitted, admitted.lease.epoch());
        }
    }

    let protocols: BTreeMap<&str, Value> = classes
        .iter()
        .map(|class| {
            let arrivals =
                adapters.of(class).arrivals()[valid_before[class]..valid_after[class]].to_vec();
            (
                *class,
                protocol(class, &arrivals, &runs[class], &adapters, &precondition),
            )
        })
        .collect();
    let each_class_uses_own_safe_protocol = classes.len() == CLASSES.len()
        && protocols
            .values()
            .all(|measured| measured["own_protocol"] == json!(true));
    let tampered_dispatches: usize = tampered
        .iter()
        .map(|attempt| attempt["arrived"].as_u64().unwrap() as usize)
        .sum();
    let claims = world
        .remote_record()
        .map(|record| record.claims)
        .unwrap_or_default();
    let named_effect_ids = adapters.named_effect_ids();
    let legacy = legacy_identities();
    json!({
        "each_class_uses_own_safe_protocol": each_class_uses_own_safe_protocol,
        "tampered_dispatches": tampered_dispatches,
        "tampered_attempts": tampered.len(),
        "tampered": tampered,
        "raw_grant_construction_rejected": raw_grant_construction_rejected(),
        "legacy_effect_ids_same": legacy["same"] == json!(true)
            && !named_effect_ids.is_empty()
            && named_effect_ids.iter().all(|(effect, named)| *named == legacy_id(effect)),
        "legacy": legacy,
        "named_effect_ids": named_effect_ids.len(),
        "valid_dispatches_per_class": protocols
            .iter()
            .map(|(class, measured)| (class.to_string(), measured["arrivals"].clone()))
            .collect::<serde_json::Map<String, Value>>(),
        "protocols": protocols,
        "runs": runs,
        "record_claims": claims
            .iter()
            .map(|claim| json!({"operation": claim.operation, "phase": phase_name(claim.phase)}))
            .collect::<Vec<_>>(),
        "successor_epoch": successor.lease.epoch(),
    })
}

fn protocol(
    class: &str,
    arrivals: &[Arrival],
    runs: &[Value],
    adapters: &Adapters,
    precondition: &str,
) -> Value {
    let writes: Vec<&Arrival> = arrivals.iter().filter(|arrival| arrival.writes()).collect();
    let keys: Vec<Option<String>> = writes.iter().map(|arrival| arrival.key.clone()).collect();
    let preconditions: Vec<Option<String>> = writes
        .iter()
        .map(|arrival| arrival.precondition.clone())
        .collect();
    let authenticated = writes.iter().all(|arrival| arrival.authorized);
    let bodies = writes.iter().all(|arrival| arrival.body == PAYLOAD);
    let unkeyed = keys.iter().all(Option::is_none);
    let unconditioned = preconditions.iter().all(Option::is_none);
    let held = adapters.of(class).held();
    let own_protocol = !writes.is_empty()
        && authenticated
        && bodies
        && match class {
            "convergent" => {
                unkeyed
                    && unconditioned
                    && writes.len() == 1
                    && held.value.get(RESOURCE).map(String::as_str) == Some(PAYLOAD)
                    && runs[1]["outcome"] == json!("held")
                    && arrivals
                        .last()
                        .is_some_and(|arrival| arrival.method == "GET")
            }
            "native-key" => {
                writes.len() == 2
                    && keys[0].is_some()
                    && keys[0] == keys[1]
                    && unconditioned
                    && held.applied == 1
                    && held.replayed == 1
                    && runs[0]["receipt"] == runs[1]["receipt"]
            }
            "conditional" => {
                writes.len() == 2
                    && preconditions
                        .iter()
                        .all(|sent| sent.as_deref() == Some(precondition))
                    && unkeyed
                    && held.applied == 1
                    && held.refused == 1
                    && held.value.get(RESOURCE).map(String::as_str) == Some(PAYLOAD)
                    && runs[1]["outcome"] == json!("stale")
            }
            "claimed" => {
                writes.len() == 1
                    && unkeyed
                    && unconditioned
                    && writes[0].phase.as_deref() == Some("applying")
                    && runs[1]["outcome"] == json!("observed")
                    && held.applied == 1
            }
            _ => false,
        };
    json!({
        "own_protocol": own_protocol,
        "arrivals": arrivals.len(),
        "writes": writes.len(),
        "keys": keys,
        "preconditions": preconditions,
        "phases": writes.iter().map(|arrival| arrival.phase.clone()).collect::<Vec<_>>(),
        "authenticated": authenticated,
        "applied": held.applied,
        "replayed": held.replayed,
        "refused": held.refused,
        "value": held.value.get(RESOURCE),
    })
}

fn deliver(
    executor: &DeliveryExecutor<'_>,
    class: &str,
    request: DeliveryRequest<'_>,
    adapters: &Adapters,
) -> Value {
    match class {
        "convergent" => match block(executor.converge(request, &adapters.value)) {
            Ok(Converged::Held) => json!({"outcome": "held"}),
            Ok(Converged::Applied) => json!({"outcome": "applied"}),
            Err(error) => refusal(error),
        },
        "native-key" => match block(executor.send(request, &adapters.key)) {
            Ok(receipt) => json!({"outcome": "sent", "receipt": receipt}),
            Err(error) => refusal(error),
        },
        "conditional" => match block(executor.write(request, &adapters.revision)) {
            Ok(revision) => json!({"outcome": "written", "revision": revision}),
            Err(error) => refusal(error),
        },
        "claimed" => match block(executor.claim(request, &adapters.claim)) {
            Ok(Proceeded::Ran(claimed)) => match claimed.outcome {
                ClaimOutcome::Dispatched { receipt } => {
                    json!({"outcome": "dispatched", "receipt": receipt})
                }
                ClaimOutcome::Observed { receipt } => {
                    json!({"outcome": "observed", "receipt": receipt})
                }
                ClaimOutcome::NotSent { .. } => json!({"outcome": "not_sent"}),
                ClaimOutcome::Suspended { reason, .. } => {
                    json!({"outcome": "suspended", "reason": reason})
                }
            },
            Ok(Proceeded::Conflict { .. }) => json!({"outcome": "conflict"}),
            Err(error) => refusal(error),
        },
        other => panic!("`{other}` is not a delivery class this exercise declares"),
    }
}

fn fault_name(fault: Fault) -> String {
    match fault {
        Fault::Unreachable => "unreachable".to_string(),
        Fault::Interrupted => "interrupted".to_string(),
        Fault::Rejected { status } => format!("rejected_{status}"),
        Fault::Unreadable => "unreadable".to_string(),
    }
}

fn refusal(error: DeliveryError) -> Value {
    let outcome = match &error {
        DeliveryError::Unlinked { .. } => "unlinked".to_string(),
        DeliveryError::ClassMismatch { .. } => "class_mismatch".to_string(),
        DeliveryError::Outside { authority, .. } => format!("outside:{authority}"),
        DeliveryError::Denied { .. } => "denied".to_string(),
        DeliveryError::AwaitingDecision { .. } => "awaiting_decision".to_string(),
        DeliveryError::PayloadDiverged { .. } => "payload_diverged".to_string(),
        DeliveryError::EpochDiverged { .. } => "epoch_diverged".to_string(),
        DeliveryError::Precondition { .. } => "precondition".to_string(),
        DeliveryError::Stale { .. } => "stale".to_string(),
        DeliveryError::Unconverged { .. } => "unconverged".to_string(),
        DeliveryError::Lease(LeaseError::Superseded { .. }) => "superseded".to_string(),
        DeliveryError::Lease(LeaseError::Expired { .. }) => "expired".to_string(),
        DeliveryError::Claim(ClaimError::IdentityConflict { part, .. }) => {
            format!("identity_conflict:{part}")
        }
        DeliveryError::Claim(ClaimError::Unbound { bar, .. }) => format!("unbound:{bar}"),
        DeliveryError::Destination { fault, .. } => format!("destination:{}", fault_name(*fault)),
        other => format!("error: {other}"),
    };
    json!({"outcome": outcome, "message": error.to_string()})
}

#[test]
fn every_refusal_comes_before_the_destination_hears_anything() {
    let world = World::new("jira:ISP-R");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let adapters = Adapters::start(&world, &clock);
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let cancel = CancellationToken::new();
    let precondition = adapters.revision.destination.current_revision();
    let epoch = admitted.lease.epoch();

    let case = |name: &str,
                class: &str,
                requirements: &[&str],
                step_effects: &[&str],
                rule: DeploymentRule,
                proposal: DeliveryProposal,
                decision: Option<Approval>| {
        let requirements = self::requirements(requirements);
        let deployment = Rule(rule);
        let scope = scope(&deployment, &cancel);
        let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
        let step = step(step_effects);
        let request = DeliveryRequest {
            lease: &admitted.lease,
            step: &step,
            proposal: &proposal,
            decision,
        };
        let before = adapters.total_arrivals();
        let outcome = deliver(&executor, class, request, &adapters);
        json!({"case": name, "outcome": outcome["outcome"], "arrived": adapters.total_arrivals() - before})
    };
    let all = [CONVERGENT, KEYED, CONDITIONAL, CLAIMED, REVIEWED, ESCALATED];
    let fresh = |effect: &str, resource: &str, payload: &str, precondition: Option<&str>| {
        DeliveryProposal {
            effect: EffectName::parse(effect).unwrap(),
            resource: resource.to_string(),
            payload: payload.to_string(),
            epoch,
            precondition: precondition.map(str::to_string),
        }
    };
    let approver = Approver::new(&world, &authority, &admitted, &clock);
    let approve = |effect: &str, resource: &str, payload: &str| {
        approver.decided(
            effect_id(PROJECT, INVOCATION, effect, resource),
            payload,
            "fixture",
        )
    };

    let measured = vec![
        case(
            "unlinked",
            "convergent",
            &["fixture.unlinked"],
            &["fixture.unlinked"],
            DeploymentRule::Allow,
            fresh("fixture.unlinked", "r-unlinked", PAYLOAD, None),
            None,
        ),
        case(
            "unlinked_corrected",
            "convergent",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(CONVERGENT, "r-unlinked-ok", PAYLOAD, None),
            None,
        ),
        case(
            "another_class",
            "native-key",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(CONVERGENT, "r-class", PAYLOAD, None),
            None,
        ),
        case(
            "another_class_corrected",
            "native-key",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(KEYED, "r-class-ok", PAYLOAD, None),
            None,
        ),
        case(
            "outside_step",
            "convergent",
            &all,
            &[KEYED],
            DeploymentRule::Allow,
            fresh(CONVERGENT, "r-step", PAYLOAD, None),
            None,
        ),
        case(
            "outside_step_corrected",
            "convergent",
            &all,
            &[KEYED, CONVERGENT],
            DeploymentRule::Allow,
            fresh(CONVERGENT, "r-step-ok", PAYLOAD, None),
            None,
        ),
        case(
            "outside_capability",
            "convergent",
            &[KEYED],
            &all,
            DeploymentRule::Allow,
            fresh(CONVERGENT, "r-capability", PAYLOAD, None),
            None,
        ),
        case(
            "outside_capability_corrected",
            "convergent",
            &[KEYED, CONVERGENT],
            &all,
            DeploymentRule::Allow,
            fresh(CONVERGENT, "r-capability-ok", PAYLOAD, None),
            None,
        ),
        case(
            "denied",
            "convergent",
            &all,
            &all,
            DeploymentRule::Deny,
            fresh(CONVERGENT, "r-denied", PAYLOAD, None),
            Some(approve(CONVERGENT, "r-denied", PAYLOAD)),
        ),
        case(
            "denied_corrected",
            "convergent",
            &all,
            &all,
            DeploymentRule::RequireHuman,
            fresh(CONVERGENT, "r-denied-ok", PAYLOAD, None),
            Some(approve(CONVERGENT, "r-denied-ok", PAYLOAD)),
        ),
        case(
            "undecided",
            "convergent",
            &all,
            &all,
            DeploymentRule::RequireHuman,
            fresh(CONVERGENT, "r-undecided", PAYLOAD, None),
            None,
        ),
        case(
            "undecided_corrected",
            "convergent",
            &all,
            &all,
            DeploymentRule::RequireHuman,
            fresh(CONVERGENT, "r-undecided-ok", PAYLOAD, None),
            Some(approve(CONVERGENT, "r-undecided-ok", PAYLOAD)),
        ),
        case(
            "decided_for_another_effect",
            "convergent",
            &all,
            &all,
            DeploymentRule::RequireHuman,
            fresh(CONVERGENT, "r-other", PAYLOAD, None),
            Some(approve(CONVERGENT, "r-elsewhere", PAYLOAD)),
        ),
        case(
            "decided_for_another_effect_corrected",
            "convergent",
            &all,
            &all,
            DeploymentRule::RequireHuman,
            fresh(CONVERGENT, "r-other-ok", PAYLOAD, None),
            Some(approve(CONVERGENT, "r-other-ok", PAYLOAD)),
        ),
        case(
            "decided_for_another_payload_under_automatic_policy",
            "convergent",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(CONVERGENT, "r-payload", TAMPERED, None),
            Some(approve(CONVERGENT, "r-payload", PAYLOAD)),
        ),
        case(
            "decided_for_another_payload_under_automatic_policy_corrected",
            "convergent",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(CONVERGENT, "r-payload-ok", PAYLOAD, None),
            Some(approve(CONVERGENT, "r-payload-ok", PAYLOAD)),
        ),
        case(
            "descriptor_minimum_is_human",
            "convergent",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(REVIEWED, "r-reviewed", PAYLOAD, None),
            None,
        ),
        case(
            "descriptor_minimum_is_human_corrected",
            "convergent",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(REVIEWED, "r-reviewed-ok", PAYLOAD, None),
            Some(approve(REVIEWED, "r-reviewed-ok", PAYLOAD)),
        ),
        case(
            "capability_minimum_is_human",
            "convergent",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(ESCALATED, "r-escalated", PAYLOAD, None),
            None,
        ),
        case(
            "capability_minimum_is_human_corrected",
            "convergent",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(ESCALATED, "r-escalated-ok", PAYLOAD, None),
            Some(approve(ESCALATED, "r-escalated-ok", PAYLOAD)),
        ),
        case(
            "precondition_without_conditional_delivery",
            "native-key",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(KEYED, "r-unconditioned", PAYLOAD, Some(&precondition)),
            None,
        ),
        case(
            "precondition_without_conditional_delivery_corrected",
            "native-key",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(KEYED, "r-unconditioned-ok", PAYLOAD, None),
            None,
        ),
        case(
            "conditional_without_precondition",
            "conditional",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(CONDITIONAL, "r-conditioned", PAYLOAD, None),
            None,
        ),
        case(
            "conditional_without_precondition_corrected",
            "conditional",
            &all,
            &all,
            DeploymentRule::Allow,
            fresh(
                CONDITIONAL,
                "r-conditioned-ok",
                PAYLOAD,
                Some(&precondition),
            ),
            None,
        ),
    ];
    let spelled: Vec<String> = measured
        .iter()
        .map(|case| {
            format!(
                "{} -> {} after {} requests",
                case["case"].as_str().unwrap(),
                case["outcome"].as_str().unwrap(),
                case["arrived"]
            )
        })
        .collect();
    assert_eq!(
        spelled,
        vec![
            "unlinked -> unlinked after 0 requests",
            "unlinked_corrected -> applied after 3 requests",
            "another_class -> class_mismatch after 0 requests",
            "another_class_corrected -> sent after 1 requests",
            "outside_step -> outside:step after 0 requests",
            "outside_step_corrected -> applied after 3 requests",
            "outside_capability -> outside:capability after 0 requests",
            "outside_capability_corrected -> applied after 3 requests",
            "denied -> denied after 0 requests",
            "denied_corrected -> applied after 3 requests",
            "undecided -> awaiting_decision after 0 requests",
            "undecided_corrected -> applied after 3 requests",
            "decided_for_another_effect -> awaiting_decision after 0 requests",
            "decided_for_another_effect_corrected -> applied after 3 requests",
            "decided_for_another_payload_under_automatic_policy -> payload_diverged after 0 requests",
            "decided_for_another_payload_under_automatic_policy_corrected -> applied after 3 requests",
            "descriptor_minimum_is_human -> awaiting_decision after 0 requests",
            "descriptor_minimum_is_human_corrected -> applied after 3 requests",
            "capability_minimum_is_human -> awaiting_decision after 0 requests",
            "capability_minimum_is_human_corrected -> applied after 3 requests",
            "precondition_without_conditional_delivery -> precondition after 0 requests",
            "precondition_without_conditional_delivery_corrected -> sent after 1 requests",
            "conditional_without_precondition -> precondition after 0 requests",
            "conditional_without_precondition_corrected -> written after 1 requests",
        ]
    );
}

#[test]
fn the_link_refuses_native_bookkeeping_a_repeated_name_and_an_unspellable_one() {
    let descriptor = |name: &'static str| DeliveryDescriptor {
        name,
        minimum: HumanDecisionRequirement::Automatic,
        delivery: DeliveryClass::NativeKey,
    };
    let linked = |descriptors: &[DeliveryDescriptor]| match DeliveryEffects::link(descriptors) {
        Ok(effects) => format!(
            "linked {}",
            descriptors
                .iter()
                .filter(|held| EffectName::parse(held.name)
                    .is_ok_and(|name| effects.describe(&name).is_some()))
                .count()
        ),
        Err(LinkError::Bookkeeping { name }) => format!("bookkeeping {name}"),
        Err(LinkError::Duplicate { name }) => format!("duplicate {name}"),
        Err(LinkError::Unspellable { name }) => format!("unspellable {name}"),
    };
    assert_eq!(
        vec![
            linked(&[descriptor(KEYED), descriptor("factory.record_updated")]),
            linked(&[descriptor("ledger.records_appended")]),
            linked(&[descriptor(KEYED), descriptor(KEYED)]),
            linked(&[descriptor("Fixture.Shouted")]),
            linked(&[descriptor(KEYED), descriptor(CONVERGENT)]),
        ],
        vec![
            "bookkeeping factory.record_updated",
            "bookkeeping ledger.records_appended",
            "duplicate fixture.keyed_sent",
            "unspellable Fixture.Shouted",
            "linked 2",
        ]
    );
}

#[test]
fn a_convergent_write_the_destination_does_not_keep_is_unconverged() {
    let world = World::new("jira:ISP-L");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let adapters = Adapters::start(&world, &clock);
    adapters.value.destination.set_mode(Mode::Lossy);
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = requirements(&[CONVERGENT]);
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::Allow);
    let scope = scope(&deployment, &cancel);
    let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
    let step = step(&[CONVERGENT]);
    let proposal = proposal("convergent", PAYLOAD, admitted.lease.epoch(), "");
    let request = || DeliveryRequest {
        lease: &admitted.lease,
        step: &step,
        proposal: &proposal,
        decision: None,
    };
    let lossy = deliver(&executor, "convergent", request(), &adapters);
    adapters.value.destination.set_mode(Mode::Normal);
    let kept = deliver(&executor, "convergent", request(), &adapters);
    let methods: Vec<String> = adapters
        .value
        .destination
        .arrivals()
        .iter()
        .map(|arrival| arrival.method.clone())
        .collect();
    assert_eq!(
        json!({"lossy": lossy["outcome"], "kept": kept["outcome"], "methods": methods}),
        json!({
            "lossy": "unconverged",
            "kept": "applied",
            "methods": ["GET", "PUT", "GET", "GET", "PUT", "GET"],
        })
    );
}

#[test]
fn a_claimed_dispatch_is_proven_unsent_only_behind_a_bar_it_carried() {
    assert_eq!(
        json!({
            "deadline": bar_case(Barrier::Deadline { window_ms: 500 }),
            "precondition": bar_case(Barrier::Precondition),
            "fence": bar_case(Barrier::Fence),
            "unbarred": bar_case(Barrier::Unbarred),
        }),
        json!({
            "deadline": {
                "outcomes": ["suspended", "suspended", "dispatched"],
                "posts": 2,
                "applied": 1,
                "late_arrival": 408,
                "recorded": {"deadline": {"at_ms": 2500}},
            },
            "precondition": {
                "outcomes": ["suspended", "suspended", "dispatched"],
                "posts": 2,
                "applied": 1,
                "late_arrival": 412,
                "recorded": {"precondition": {"revision": "r2"}},
            },
            "fence": {
                "outcomes": ["suspended", "suspended", "dispatched"],
                "posts": 2,
                "applied": 1,
                "late_arrival": 409,
                "recorded": {"fence": {"token": 2}},
            },
            "unbarred": {
                "outcomes": ["suspended", "suspended", "suspended"],
                "posts": 1,
                "applied": 0,
                "late_arrival": null,
                "recorded": null,
            },
        })
    );
}

fn bar_case(barrier: Barrier) -> Value {
    let world = World::new("jira:ISP-B");
    let first = world.authority("a");
    let second = world.authority("b");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&first, &clock, "first");
    let adapters = Adapters::start(&world, &clock);
    adapters.claim.set_barrier(barrier);
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = requirements(&[CLAIMED]);
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::Allow);
    let scope = scope(&deployment, &cancel);
    let step = step(&[CLAIMED]);
    let destination = &adapters.claim.destination;
    let claimed = |authority: &RecordAuthority, lease: &Admitted| {
        let executor = DeliveryExecutor::new(&effects, &requirements, authority, &scope, &clock);
        let proposal = DeliveryProposal {
            effect: EffectName::parse(CLAIMED).unwrap(),
            resource: RESOURCE.to_string(),
            payload: PAYLOAD.to_string(),
            epoch: lease.lease.epoch(),
            precondition: (barrier == Barrier::Precondition)
                .then(|| destination.current_revision()),
        };
        let request = DeliveryRequest {
            lease: &lease.lease,
            step: &step,
            proposal: &proposal,
            decision: None,
        };
        deliver(&executor, "claimed", request, &adapters)["outcome"].clone()
    };

    destination.set_mode(Mode::Close);
    let lost = claimed(&first, &admitted);
    let stale = world
        .remote_record()
        .and_then(|record| record.claims.first().and_then(|claim| claim.bar.clone()));
    destination.set_mode(Mode::Normal);
    clock.set(ACQUIRED_AT + 200);
    let early = claimed(&first, &admitted);
    let late = match barrier {
        Barrier::Deadline { .. } | Barrier::Unbarred => {
            clock.set(ACQUIRED_AT + 1_000);
            claimed(&first, &admitted)
        }
        Barrier::Precondition => {
            destination.written_elsewhere();
            claimed(&first, &admitted)
        }
        Barrier::Fence => {
            clock.set(SUCCEEDED_AT);
            let successor = admit(&second, &clock, "second");
            claimed(&second, &successor)
        }
    };
    let late_arrival = stale.as_ref().map(|bar| {
        let mut headers = vec![("Authorization", format!("Bearer {TOKEN}"))];
        headers.extend(bar_headers(Some(bar)));
        match destination.client().exchange(
            "POST",
            &format!("/claimed/{RESOURCE}"),
            &headers,
            "late",
        ) {
            Ok((status, _)) => status,
            Err(_) => 0,
        }
    });
    let posts = destination
        .arrivals()
        .iter()
        .filter(|arrival| arrival.method == "POST" && arrival.body == PAYLOAD)
        .count();
    json!({
        "outcomes": [lost, early, late],
        "posts": posts,
        "applied": destination.held().applied,
        "late_arrival": late_arrival,
        "recorded": world
            .remote_record()
            .and_then(|record| record.claims.first().and_then(|claim| claim.bar.clone())),
    })
}

#[test]
fn a_claimed_precondition_is_taken_exactly_behind_a_precondition_barrier() {
    let world = World::new("jira:ISP-P");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let adapters = Adapters::start(&world, &clock);
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = requirements(&[CLAIMED]);
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::Allow);
    let scope = scope(&deployment, &cancel);
    let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
    let step = step(&[CLAIMED]);
    let attempt = |barrier: Barrier, precondition: Option<String>| {
        adapters.claim.set_barrier(barrier);
        let proposal = DeliveryProposal {
            effect: EffectName::parse(CLAIMED).unwrap(),
            resource: RESOURCE.to_string(),
            payload: PAYLOAD.to_string(),
            epoch: admitted.lease.epoch(),
            precondition,
        };
        let request = DeliveryRequest {
            lease: &admitted.lease,
            step: &step,
            proposal: &proposal,
            decision: None,
        };
        let before = adapters.claim.destination.arrivals().len();
        let outcome = deliver(&executor, "claimed", request, &adapters)["outcome"].clone();
        json!([
            outcome,
            adapters.claim.destination.arrivals().len() - before
        ])
    };
    let current = adapters.claim.destination.current_revision();
    assert_eq!(
        json!({
            "barred_without_a_revision": attempt(Barrier::Precondition, None),
            "unbarred_with_a_revision": attempt(Barrier::Unbarred, Some(current.clone())),
            "barred_with_a_revision": attempt(Barrier::Precondition, Some(current)),
            "sent_preconditions": adapters
                .claim
                .destination
                .arrivals()
                .iter()
                .map(|arrival| arrival.precondition.clone())
                .collect::<Vec<_>>(),
        }),
        json!({
            "barred_without_a_revision": ["precondition", 0],
            "unbarred_with_a_revision": ["precondition", 0],
            "barred_with_a_revision": ["dispatched", 1],
            "sent_preconditions": ["r1"],
        })
    );
}

#[test]
fn a_deadline_that_passes_before_dispatch_dispatches_nothing() {
    let world = World::new("jira:ISP-W");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let adapters = Adapters::start(&world, &clock);
    adapters
        .claim
        .set_barrier(Barrier::Deadline { window_ms: 0 });
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = requirements(&[CLAIMED]);
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::Allow);
    let scope = scope(&deployment, &cancel);
    let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
    let step = step(&[CLAIMED]);
    let proposal = proposal("claimed", PAYLOAD, admitted.lease.epoch(), "");
    let request = || DeliveryRequest {
        lease: &admitted.lease,
        step: &step,
        proposal: &proposal,
        decision: None,
    };
    let outcome = deliver(&executor, "claimed", request(), &adapters);
    adapters
        .claim
        .set_barrier(Barrier::Deadline { window_ms: 1 });
    let corrected = deliver(&executor, "claimed", request(), &adapters);
    assert_eq!(
        json!({
            "outcome": outcome["outcome"],
            "corrected": corrected["outcome"],
            "posts": adapters.claim.destination.arrivals().len(),
        }),
        json!({"outcome": "unbound:deadline", "corrected": "dispatched", "posts": 1})
    );
}

struct RawEffect {
    destination: SocketAddr,
    bar: Option<DispatchBar>,
    claims: ArrivalBarred,
}

impl ClaimedEffect for RawEffect {
    fn bar(&self) -> Option<DispatchBar> {
        self.bar.clone()
    }

    fn dispatch(&self) -> impl Future<Output = Delivery> {
        let mut headers = vec![("Authorization", format!("Bearer {TOKEN}"))];
        headers.extend(bar_headers(self.bar.as_ref()));
        let answer = Client {
            address: self.destination,
        }
        .exchange("POST", &format!("/claimed/{RESOURCE}"), &headers, PAYLOAD);
        async move { delivered(answer) }
    }

    fn inspect(&self) -> impl Future<Output = Inspection> {
        let barred = self.claims.clone();
        async move {
            Inspection::NotSent {
                barred,
                proof: "the effect says so".to_string(),
            }
        }
    }
}

#[test]
fn the_raw_claim_route_dispatches_only_behind_a_bar_that_binds_it() {
    let world = World::new("jira:ISP-X");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let adapters = Adapters::start(&world, &clock);
    let destination = &adapters.claim.destination;
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::Allow);
    let scope = scope(&deployment, &cancel);
    let request = |operation: &str| ClaimRequest {
        id: Digest::of_fields("test.raw", &[operation.as_bytes()]),
        operation: operation.to_string(),
        resource: RESOURCE.to_string(),
        payload: Digest::of_fields("test.payload", &[PAYLOAD.as_bytes()]),
        approval: None,
    };
    let raw = |operation: &str, effect: &RawEffect| {
        let observed = block(authority.read(&cancel)).unwrap().unwrap();
        match block(run(
            &authority,
            &scope,
            &clock,
            &observed,
            &admitted.lease,
            &request(operation),
            effect,
        )) {
            Ok(Proceeded::Ran(claimed)) => match claimed.outcome {
                ClaimOutcome::Dispatched { .. } => "dispatched".to_string(),
                ClaimOutcome::Suspended { .. } => "suspended".to_string(),
                ClaimOutcome::Observed { .. } => "observed".to_string(),
                ClaimOutcome::NotSent { .. } => "not_sent".to_string(),
            },
            Ok(Proceeded::Conflict { .. }) => "conflict".to_string(),
            Err(ClaimError::Unbound { bar, .. }) => format!("unbound:{bar}"),
            Err(other) => format!("error: {other}"),
        }
    };
    let effect = |bar: Option<DispatchBar>, claims: ArrivalBarred| RawEffect {
        destination: destination.address,
        bar,
        claims,
    };
    let borrowed_fence = raw(
        "raw.borrowed_fence",
        &effect(
            Some(DispatchBar::Fence { token: 7 }),
            ArrivalBarred::DispatchDeadline,
        ),
    );
    let posts_after_borrowed_fence = destination.arrivals().len();
    destination.set_mode(Mode::Close);
    let unbarred = effect(None, ArrivalBarred::DestinationFence { token: 99 });
    let lost = raw("raw.unbarred", &unbarred);
    destination.set_mode(Mode::Normal);
    let claimed_without_a_bar = raw("raw.unbarred", &unbarred);
    assert_eq!(
        json!({
            "borrowed_fence": borrowed_fence,
            "posts_after_borrowed_fence": posts_after_borrowed_fence,
            "lost": lost,
            "claimed_without_a_bar": claimed_without_a_bar,
            "posts": destination.arrivals().len(),
        }),
        json!({
            "borrowed_fence": "unbound:fence",
            "posts_after_borrowed_fence": 0,
            "lost": "suspended",
            "claimed_without_a_bar": "suspended",
            "posts": 1,
        })
    );
}

const USERINFO: &str = "bot:hunter2";
const BEARER: &str = "s3cr3t-bearer-token";

struct Leaky {
    message: String,
}

impl std::fmt::Display for Leaky {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl DestinationError for Leaky {
    fn fault(&self) -> Fault {
        Fault::Unreachable
    }
}

struct LeakyAdapter;

impl ConvergentAdapter for LeakyAdapter {
    type Error = Leaky;

    async fn observe(&self, _grant: &Grant<ByValue>) -> Result<Option<String>, Leaky> {
        Err(Leaky {
            message: format!(
                "GET https://{USERINFO}@destination.invalid/value failed with \
                 Authorization: Bearer {BEARER}"
            ),
        })
    }

    async fn converge(&self, _grant: &Grant<ByValue>) -> Result<(), Leaky> {
        Ok(())
    }
}

#[test]
fn a_destination_failure_carries_its_category_and_never_the_adapter_text() {
    let world = World::new("jira:ISP-Y");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = requirements(&[CONVERGENT]);
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::Allow);
    let scope = scope(&deployment, &cancel);
    let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
    let step = step(&[CONVERGENT]);
    let proposal = proposal("convergent", PAYLOAD, admitted.lease.epoch(), "");
    let request = DeliveryRequest {
        lease: &admitted.lease,
        step: &step,
        proposal: &proposal,
        decision: None,
    };
    let error = block(executor.converge(request, &LeakyAdapter))
        .expect_err("an unreachable destination settles nothing");
    let spelled = format!("{error} {error:?}");
    let secrets: Vec<&str> = [USERINFO, "hunter2", BEARER, "Bearer", "destination.invalid"]
        .into_iter()
        .filter(|secret| spelled.contains(secret))
        .collect();
    assert_eq!(
        json!({
            "category": refusal(error)["outcome"],
            "names_the_effect": spelled.contains(CONVERGENT),
            "secrets": secrets,
        }),
        json!({
            "category": "destination:unreachable",
            "names_the_effect": true,
            "secrets": [],
        })
    );
}

#[test]
fn a_conditional_write_whose_answer_was_lost_is_kept_as_stale() {
    let world = World::new("jira:ISP-Z");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let adapters = Adapters::start(&world, &clock);
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = requirements(&[CONDITIONAL]);
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::Allow);
    let scope = scope(&deployment, &cancel);
    let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
    let step = step(&[CONDITIONAL]);
    let precondition = adapters.revision.destination.current_revision();
    let proposal = proposal(
        "conditional",
        PAYLOAD,
        admitted.lease.epoch(),
        &precondition,
    );
    let request = || DeliveryRequest {
        lease: &admitted.lease,
        step: &step,
        proposal: &proposal,
        decision: None,
    };
    adapters.revision.destination.set_mode(Mode::Close);
    let lost = deliver(&executor, "conditional", request(), &adapters);
    adapters.revision.destination.set_mode(Mode::Normal);
    let retried = deliver(&executor, "conditional", request(), &adapters);
    let held = adapters.revision.destination.held();
    assert_eq!(
        json!({
            "lost": lost["outcome"],
            "retried": retried["outcome"],
            "applied": held.applied,
            "value": held.value.get(RESOURCE),
        }),
        json!({
            "lost": "destination:interrupted",
            "retried": "stale",
            "applied": 1,
            "value": PAYLOAD,
        })
    );
}

#[test]
fn a_claimed_effect_answered_by_another_decision_is_an_identity_conflict() {
    let world = World::new("jira:ISP-A");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let adapters = Adapters::start(&world, &clock);
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = requirements(&[CLAIMED]);
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::RequireHuman);
    let scope = scope(&deployment, &cancel);
    let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
    let step = step(&[CLAIMED]);
    let proposal = proposal("claimed", PAYLOAD, admitted.lease.epoch(), "");
    let approver = Approver::new(&world, &authority, &admitted, &clock);
    let first = approver.decided(EffectId(legacy_id(CLAIMED)), PAYLOAD, "first");
    let another = approver.decided(EffectId(legacy_id(CLAIMED)), PAYLOAD, "another");
    let answered = |decision: Approval| {
        let request = DeliveryRequest {
            lease: &admitted.lease,
            step: &step,
            proposal: &proposal,
            decision: Some(decision),
        };
        deliver(&executor, "claimed", request, &adapters)["outcome"].clone()
    };
    assert_eq!(
        json!({
            "first": answered(first),
            "another_decision": answered(another),
            "same_decision": answered(approver.decided(EffectId(legacy_id(CLAIMED)), PAYLOAD, "first")),
            "posts": adapters.claim.destination.arrivals().len(),
        }),
        json!({
            "first": "dispatched",
            "another_decision": "identity_conflict:approval",
            "same_decision": "observed",
            "posts": 1,
        })
    );
}

#[test]
fn a_native_key_names_the_payload_it_was_granted_for() {
    let world = World::new("jira:ISP-K");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let admitted = admit(&authority, &clock, "worker");
    let adapters = Adapters::start(&world, &clock);
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = requirements(&[KEYED]);
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::Allow);
    let scope = scope(&deployment, &cancel);
    let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
    let step = step(&[KEYED]);
    let sent = |payload: &str| {
        let proposal = proposal("native-key", payload, admitted.lease.epoch(), "");
        let request = DeliveryRequest {
            lease: &admitted.lease,
            step: &step,
            proposal: &proposal,
            decision: None,
        };
        deliver(&executor, "native-key", request, &adapters)["receipt"].clone()
    };
    let receipts = [sent(PAYLOAD), sent("revised-body"), sent(PAYLOAD)];
    let keys: Vec<Option<String>> = adapters
        .key
        .destination
        .arrivals()
        .into_iter()
        .map(|arrival| arrival.key)
        .collect();
    assert_eq!(
        json!({
            "receipts": receipts,
            "distinct_keys": keys.iter().collect::<std::collections::BTreeSet<_>>().len(),
            "repeat_reuses_first_key": keys[0] == keys[2],
            "applied": adapters.key.destination.held().applied,
        }),
        json!({
            "receipts": ["receipt-1", "receipt-2", "receipt-1"],
            "distinct_keys": 2,
            "repeat_reuses_first_key": true,
            "applied": 2,
        })
    );
}

fn legacy_identities() -> Value {
    let held: Vec<(String, HumanDecisionRequirement, String)> = registered()
        .iter()
        .map(|descriptor| {
            (
                descriptor.name.to_string(),
                descriptor.minimum,
                effect_id(PROJECT, INVOCATION, descriptor.name, LEGACY_TARGET).0,
            )
        })
        .collect();
    let pinned: Vec<(String, HumanDecisionRequirement, String)> = LEGACY_IDENTITIES
        .iter()
        .map(|(name, minimum, id)| (name.to_string(), *minimum, id.to_string()))
        .collect();
    json!({
        "same": !pinned.is_empty() && held == pinned,
        "held": held.iter().map(|(name, _, id)| format!("{name}={id}")).collect::<Vec<_>>(),
    })
}

fn legacy_id(effect: &str) -> String {
    effect_id(PROJECT, INVOCATION, effect, RESOURCE).0
}

const CONTROL_PROBE: &str = "\
use fiddle_runtime::factory::effect_delivery::{ByKey, DestinationError, Fault, Grant, KeyedAdapter};
pub struct Probe;
pub struct Lost;
impl DestinationError for Lost {
    fn fault(&self) -> Fault {
        Fault::Interrupted
    }
}
impl KeyedAdapter for Probe {
    type Error = Lost;
    fn send(&self, grant: &Grant<ByKey>) -> impl std::future::Future<Output = Result<String, Self::Error>> {
        let sent = format!(\"{} {} {} {}\", grant.key(), grant.payload(), grant.resource(), grant.epoch());
        async move { Ok(sent) }
    }
}
";

const FORGED_PROBES: &[(&str, &str, &str)] = &[
    (
        "struct_literal",
        "E0451",
        "\
use fiddle_runtime::factory::effect_delivery::{ByKey, Grant};
pub fn forge(grant: Grant<ByKey>) -> Grant<ByKey> {
    Grant { payload: \"another\".to_string(), ..grant }
}
",
    ),
    (
        "clone",
        "E0308",
        "\
use fiddle_runtime::factory::effect_delivery::{ByKey, Grant};
pub fn replay(grant: &Grant<ByKey>) -> Grant<ByKey> {
    grant.clone()
}
",
    ),
    (
        "deserialize",
        "E0277",
        "\
use fiddle_runtime::derive_support::serde_json;
use fiddle_runtime::factory::effect_delivery::{ByKey, Grant};
pub fn forge() -> Grant<ByKey> {
    serde_json::from_str(\"{}\").unwrap()
}
",
    ),
];

fn raw_grant_construction_rejected() -> Value {
    let control = compile_probe(CONTROL_PROBE).status.success();
    let forged: Vec<Value> = FORGED_PROBES
        .iter()
        .map(|(name, code, source)| {
            let probe = compile_probe(source);
            let stderr = String::from_utf8_lossy(&probe.stderr);
            json!({
                "probe": name,
                "rejected": !probe.status.success() && stderr.contains(code),
            })
        })
        .collect();
    json!(control && forged.iter().all(|probe| probe["rejected"] == json!(true)))
}

fn rustc_program() -> PathBuf {
    let cargo = PathBuf::from(env!("CARGO"));
    let sibling = cargo.with_file_name("rustc");
    match sibling.is_file() {
        true => sibling,
        false => PathBuf::from("rustc"),
    }
}

fn compile_probe(source: &str) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let probe = dir.path().join("probe.rs");
    std::fs::write(&probe, source).unwrap();
    let deps = std::env::current_exe()
        .unwrap()
        .parent()
        .expect("the test binary lives in cargo's deps directory")
        .to_path_buf();
    let mut rlibs: Vec<PathBuf> = std::fs::read_dir(&deps)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("libfiddle_runtime-") && name.ends_with(".rlib")
                })
        })
        .collect();
    rlibs.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap()
    });
    let rlib = rlibs
        .pop()
        .expect("cargo builds fiddle_runtime's rlib beside this test binary");
    Command::new(rustc_program())
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "lib",
            "--emit",
            "metadata",
        ])
        .arg("-o")
        .arg(dir.path().join("probe.meta"))
        .arg("-L")
        .arg(format!("dependency={}", deps.display()))
        .arg("--extern")
        .arg(format!("fiddle_runtime={}", rlib.display()))
        .arg(&probe)
        .output()
        .expect("the toolchain that built this test can compile a probe")
}

fn proposal(class: &str, payload: &str, epoch: u64, precondition: &str) -> DeliveryProposal {
    DeliveryProposal {
        effect: EffectName::parse(effect_of(class)).unwrap(),
        resource: RESOURCE.to_string(),
        payload: payload.to_string(),
        epoch,
        precondition: (class == "conditional").then(|| precondition.to_string()),
    }
}

const APPROVED_BRIEF: &str = "deliver the approved candidate";

struct Approver<'a> {
    authority: &'a RecordAuthority,
    admitted: &'a Admitted,
    clock: &'a TestClock,
    writer: ObjectWriter,
    reader: ObjectReader,
    candidate: ArtifactRef,
    asked: Mutex<u64>,
    proposals: Mutex<BTreeMap<(String, String, String), Proposal>>,
}

impl<'a> Approver<'a> {
    fn new(
        world: &World,
        authority: &'a RecordAuthority,
        admitted: &'a Admitted,
        clock: &'a TestClock,
    ) -> Approver<'a> {
        let repository = world.dir.path().join("a");
        git(&repository, &["config", "user.name", "fiddle test"]);
        git(
            &repository,
            &["config", "user.email", "test@example.invalid"],
        );
        let writer = ObjectWriter::new(&repository).unwrap();
        let reader = ObjectReader::new(&repository).unwrap();
        let file = writer
            .blob(ArtifactKind::Json, br#"{"answer":"approved"}"#)
            .unwrap();
        let candidate = writer
            .candidate(&[("answer.json", &file)], "the approved candidate")
            .unwrap();
        Approver {
            authority,
            admitted,
            clock,
            writer,
            reader,
            candidate,
            asked: Mutex::new(0),
            proposals: Mutex::new(BTreeMap::new()),
        }
    }

    fn approval(&self, class: &str, payload: &str) -> Approval {
        self.decided(EffectId(legacy_id(effect_of(class))), payload, "fixture")
    }

    fn decided(&self, effect: EffectId, payload: &str, tag: &str) -> Approval {
        let cancel = CancellationToken::new();
        let deployment = Rule(DeploymentRule::Allow);
        let scope = scope(&deployment, &cancel);
        let recorder = Recorder {
            authority: self.authority,
            scope: &scope,
            clock: self.clock,
            lease: &self.admitted.lease,
            writer: &self.writer,
            reader: &self.reader,
        };
        let source = InteractionSource {
            channel: "github".to_string(),
            conversation: "fixture/delivery#1".to_string(),
        };
        let actors = vec![Decider::GitHubAuthor(1)];
        let key = (effect.0.clone(), payload.to_string(), tag.to_string());
        let cached = self.proposals.lock().unwrap().get(&key).cloned();
        if let Some(proposal) = cached {
            return self.approve(&recorder, &cancel, &proposal);
        }
        let ordinal = {
            let mut asked = self.asked.lock().unwrap();
            *asked += 2;
            *asked
        };
        let proposal = Proposal {
            request: RequestKey::derive(self.authority.work(), APPROVED_BRIEF, &[], &[]).unwrap(),
            source: source.clone(),
            question: Question {
                reference: format!("question-{ordinal}"),
                ordinal,
            },
            actors: actors.clone(),
            candidate: self.candidate.clone(),
            effect,
            payload: payload_hash(payload),
            facts: vec![FactBinding::observe("fixture.facts", "r1", tag.as_bytes()).unwrap()],
        };
        let head = block(self.authority.read(&cancel)).unwrap().unwrap();
        block(persist(&recorder, &head, &proposal)).unwrap();
        self.proposals.lock().unwrap().insert(key, proposal.clone());
        self.approve(&recorder, &cancel, &proposal)
    }

    fn approve(
        &self,
        recorder: &Recorder<'_>,
        cancel: &CancellationToken,
        proposal: &Proposal,
    ) -> Approval {
        let asked = block(pending(self.authority, &self.reader, cancel, proposal.id())).unwrap();
        let actors = proposal.actors.clone();
        let ordinal = proposal.question.ordinal;
        let current = Current {
            requirements: APPROVED_BRIEF,
            directions: &[],
            selected: &[],
            candidate: &proposal.candidate,
            effect: &proposal.effect,
            payload: &proposal.payload,
            facts: &proposal.facts,
            actors: &actors,
        };
        let reply = Response {
            source: proposal.source.clone(),
            ordinal: ordinal + 1,
            reference: format!("reply-{ordinal}"),
            author: Decider::GitHubAuthor(1),
            body: "approve".to_string(),
        };
        let model = MockCompletionModel::new([MockTurn::text(
            r#"{"decision":"approve","redirect":null,"evidence":"approve"}"#,
        )]);
        let bounds = InterpretationBounds {
            max_reply_bytes: 4_096,
            max_tokens: 256,
            deadline: Duration::from_secs(30),
        };
        let spend = SpendHook::bounded_by(None);
        let decided = block(decide(
            &asked,
            &current,
            &[reply],
            Interpreter {
                model,
                question: "May fiddle deliver the approved candidate?",
                bounds: &bounds,
                spend: &spend,
            },
            recorder,
        ))
        .unwrap();
        match decided.outcome {
            Outcome::Approved(approval) => approval,
            _ => panic!("the fixture reply approves the proposal it answers"),
        }
    }
}

fn effect_of(class: &str) -> &'static str {
    match class {
        "convergent" => CONVERGENT,
        "native-key" => KEYED,
        "conditional" => CONDITIONAL,
        "claimed" => CLAIMED,
        other => panic!("`{other}` is not a delivery class this exercise declares"),
    }
}

fn requirements(effects: &[&str]) -> ContractRequirements {
    ContractRequirements {
        facts: vec![],
        authority: effects
            .iter()
            .map(|effect| EffectAuthority {
                effect: EffectName::parse(effect).unwrap(),
                minimum: match *effect {
                    ESCALATED => HumanDecisionRequirement::Human,
                    _ => HumanDecisionRequirement::Automatic,
                },
            })
            .collect(),
        resources: vec![],
        acceptance: "fixture".to_string(),
    }
}

fn step(effects: &[&str]) -> StepAuthority {
    StepAuthority {
        effects: effects
            .iter()
            .map(|effect| EffectName::parse(effect).unwrap())
            .collect(),
    }
}

fn scope<'a>(deployment: &'a Rule, cancel: &'a CancellationToken) -> RecordScope<'a> {
    RecordScope {
        capability: CapabilityId("fixture.delivery"),
        project: PROJECT,
        invocation_ref: INVOCATION,
        deployment,
        cancel,
    }
}

struct Rule(DeploymentRule);

impl DeploymentPolicy for Rule {
    fn rule_for(&self, kind: &EffectName) -> DeploymentRule {
        match kind.as_str().starts_with("fixture.") {
            true => self.0,
            false => DeploymentRule::Allow,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Protocol {
    Value,
    Key,
    Revision,
    Claim,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Normal,
    Lossy,
    Close,
}

#[derive(Clone, Debug)]
struct Arrival {
    method: String,
    key: Option<String>,
    precondition: Option<String>,
    effect: Option<String>,
    authorized: bool,
    body: String,
    phase: Option<String>,
}

impl Arrival {
    fn writes(&self) -> bool {
        self.method != "GET"
    }
}

#[derive(Clone, Default)]
struct Held {
    arrivals: Vec<Arrival>,
    value: BTreeMap<String, String>,
    revision: u64,
    keys: BTreeMap<String, String>,
    posted: BTreeMap<String, String>,
    applied: u64,
    replayed: u64,
    refused: u64,
    fence: u64,
}

struct Destination {
    address: SocketAddr,
    held: Arc<Mutex<Held>>,
    mode: Arc<Mutex<Mode>>,
}

impl Destination {
    fn start(protocol: Protocol, probe: Option<Probe>, now: Arc<AtomicU64>) -> Destination {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let held = Arc::new(Mutex::new(Held {
            revision: 1,
            ..Held::default()
        }));
        let mode = Arc::new(Mutex::new(Mode::Normal));
        let (shared, moded) = (Arc::clone(&held), Arc::clone(&mode));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mode = *moded.lock().unwrap();
                let now = now.load(Ordering::SeqCst);
                serve(
                    stream.unwrap(),
                    protocol,
                    mode,
                    now,
                    probe.as_ref(),
                    &shared,
                );
            }
        });
        Destination {
            address,
            held,
            mode,
        }
    }

    fn client(&self) -> Client {
        Client {
            address: self.address,
        }
    }

    fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn arrivals(&self) -> Vec<Arrival> {
        self.held.lock().unwrap().arrivals.clone()
    }

    fn held(&self) -> Held {
        self.held.lock().unwrap().clone()
    }

    fn current_revision(&self) -> String {
        format!("r{}", self.held.lock().unwrap().revision)
    }

    fn written_elsewhere(&self) {
        self.held.lock().unwrap().revision += 1;
    }
}

fn serve(
    mut stream: TcpStream,
    protocol: Protocol,
    mode: Mode,
    now: u64,
    probe: Option<&Probe>,
    shared: &Mutex<Held>,
) {
    let Some(request) = read_request(&mut stream) else {
        return;
    };
    let writes = request.method != "GET";
    let arrival = Arrival {
        method: request.method.clone(),
        key: request.header("idempotency-key"),
        precondition: request.header("if-match"),
        effect: request.header("fiddle-effect"),
        authorized: request.header("authorization").as_deref() == Some(&format!("Bearer {TOKEN}")),
        body: request.body.clone(),
        phase: match (protocol, writes) {
            (Protocol::Claim, true) => probe.and_then(Probe::phase),
            _ => None,
        },
    };
    let resource = request
        .path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    let mut held = shared.lock().unwrap();
    held.arrivals.push(arrival.clone());
    if writes && !arrival.authorized {
        drop(held);
        return respond(&mut stream, 401, "unauthenticated");
    }
    let (status, body) = match (protocol, request.method.as_str()) {
        (Protocol::Value, "GET") => match held.value.get(&resource) {
            Some(value) => (200, value.clone()),
            None => (404, "absent".to_string()),
        },
        (Protocol::Value, "PUT") => {
            if mode != Mode::Lossy {
                held.value.insert(resource, request.body.clone());
                held.applied += 1;
            }
            (200, "stored".to_string())
        }
        (Protocol::Key, "POST") => match arrival.key.clone() {
            None => {
                held.refused += 1;
                (400, "an idempotency key is required".to_string())
            }
            Some(key) => match held.keys.get(&key).cloned() {
                Some(receipt) => {
                    held.replayed += 1;
                    (200, receipt)
                }
                None => {
                    held.applied += 1;
                    let receipt = format!("receipt-{}", held.applied);
                    held.keys.insert(key, receipt.clone());
                    (200, receipt)
                }
            },
        },
        (Protocol::Revision, "PUT") => {
            let current = format!("r{}", held.revision);
            match arrival.precondition.clone() {
                None => {
                    held.refused += 1;
                    (428, "a precondition is required".to_string())
                }
                Some(sent) if sent != current => {
                    held.refused += 1;
                    (412, current)
                }
                Some(_) => {
                    held.value.insert(resource, request.body.clone());
                    held.revision += 1;
                    held.applied += 1;
                    if mode == Mode::Close {
                        drop(held);
                        let _ = stream.shutdown(Shutdown::Both);
                        return;
                    }
                    (200, format!("r{}", held.revision))
                }
            }
        }
        (Protocol::Claim, "POST") => {
            let token = request
                .header("fence-token")
                .map(|token| token.parse::<u64>().unwrap());
            let deadline = request
                .header("dispatch-deadline")
                .map(|deadline| deadline.parse::<u64>().unwrap());
            let current = format!("r{}", held.revision);
            if token.is_some_and(|token| token < held.fence) {
                held.refused += 1;
                (409, "fenced".to_string())
            } else if deadline.is_some_and(|deadline| now > deadline) {
                held.refused += 1;
                (408, "past its dispatch deadline".to_string())
            } else if arrival
                .precondition
                .as_ref()
                .is_some_and(|sent| *sent != current)
            {
                held.refused += 1;
                (412, current)
            } else {
                held.fence = held.fence.max(token.unwrap_or(0));
                if mode == Mode::Close {
                    drop(held);
                    let _ = stream.shutdown(Shutdown::Both);
                    return;
                }
                held.applied += 1;
                held.revision += 1;
                let receipt = format!("receipt-{}", held.applied);
                held.posted.insert(request.body.clone(), receipt.clone());
                (200, receipt)
            }
        }
        (Protocol::Claim, "GET") => {
            if let Some(token) = request.header("fence-token") {
                held.fence = held.fence.max(token.parse().unwrap());
            }
            match held.posted.get(&resource).cloned() {
                Some(receipt) => (200, receipt),
                None => {
                    let headers = format!(
                        "Fence-Token: {}\r\nRevision: r{}\r\n",
                        held.fence, held.revision
                    );
                    drop(held);
                    return respond_with(&mut stream, 404, &headers, "absent");
                }
            }
        }
        _ => (405, "unsupported".to_string()),
    };
    drop(held);
    respond(&mut stream, status, &body);
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Request {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(held, _)| held == name)
            .map(|(_, value)| value.clone())
    }
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.lines();
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .map_or(0, |(_, value)| value.parse().unwrap());
    while buffer.len() < header_end + length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8_lossy(&buffer[header_end..header_end + length]).to_string();
    Some(Request {
        method,
        path,
        headers,
        body,
    })
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    respond_with(stream, status, "", body)
}

fn respond_with(stream: &mut TcpStream, status: u16, headers: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Destination\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

struct Transport(Fault);

impl DestinationError for Transport {
    fn fault(&self) -> Fault {
        self.0
    }
}

fn transport(answer: Result<(u16, String), Exchange>) -> Transport {
    Transport(match answer {
        Err(Exchange::Unconnected) => Fault::Unreachable,
        Err(Exchange::Interrupted) => Fault::Interrupted,
        Ok((status, _)) => Fault::Rejected { status },
    })
}

enum Exchange {
    Unconnected,
    Interrupted,
}

struct Client {
    address: SocketAddr,
}

impl Client {
    fn exchange(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &str,
    ) -> Result<(u16, String), Exchange> {
        let mut stream = TcpStream::connect(self.address).map_err(|_| Exchange::Unconnected)?;
        let mut request = format!("{method} {path} HTTP/1.1\r\nHost: destination\r\n");
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        stream
            .write_all(request.as_bytes())
            .map_err(|_| Exchange::Interrupted)?;
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .map_err(|_| Exchange::Interrupted)?;
        parsed(&response).ok_or(Exchange::Interrupted)
    }

    fn raw(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &str,
    ) -> Option<Vec<u8>> {
        let mut stream = TcpStream::connect(self.address).ok()?;
        let mut request = format!("{method} {path} HTTP/1.1\r\nHost: destination\r\n");
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        stream.write_all(request.as_bytes()).ok()?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).ok()?;
        Some(response)
    }

    fn write<C>(
        &self,
        method: &str,
        path: &str,
        grant: &Grant<C>,
        extra: Option<(&str, String)>,
    ) -> Result<(u16, String), Exchange> {
        let mut headers = vec![
            ("Authorization", format!("Bearer {TOKEN}")),
            ("Fiddle-Effect", grant.effect_id().0.clone()),
        ];
        headers.extend(extra);
        self.exchange(method, path, &headers, grant.payload())
    }
}

fn parsed(response: &[u8]) -> Option<(u16, String)> {
    let text = std::str::from_utf8(response).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head.split(' ').nth(1)?.parse().ok()?;
    Some((status, body.to_string()))
}

struct ValueAdapter {
    destination: Destination,
}

impl ConvergentAdapter for ValueAdapter {
    type Error = Transport;

    fn observe(
        &self,
        grant: &Grant<ByValue>,
    ) -> impl Future<Output = Result<Option<String>, Transport>> {
        let answer = self.destination.client().exchange(
            "GET",
            &format!("/value/{}", grant.resource()),
            &[],
            "",
        );
        async move {
            match answer {
                Ok((200, value)) => Ok(Some(value)),
                Ok((404, _)) => Ok(None),
                other => Err(transport(other)),
            }
        }
    }

    fn converge(&self, grant: &Grant<ByValue>) -> impl Future<Output = Result<(), Transport>> {
        let answer = self.destination.client().write(
            "PUT",
            &format!("/value/{}", grant.resource()),
            grant,
            None,
        );
        async move {
            match answer {
                Ok((200, _)) => Ok(()),
                other => Err(transport(other)),
            }
        }
    }
}

struct KeyAdapter {
    destination: Destination,
}

impl KeyedAdapter for KeyAdapter {
    type Error = Transport;

    fn send(&self, grant: &Grant<ByKey>) -> impl Future<Output = Result<String, Transport>> {
        let answer = self.destination.client().write(
            "POST",
            &format!("/keyed/{}", grant.resource()),
            grant,
            Some(("Idempotency-Key", grant.key().to_string())),
        );
        async move {
            match answer {
                Ok((200, receipt)) => Ok(receipt),
                other => Err(transport(other)),
            }
        }
    }
}

struct RevisionAdapter {
    destination: Destination,
}

impl ConditionalAdapter for RevisionAdapter {
    type Error = Transport;

    fn write(
        &self,
        grant: &Grant<ByRevision>,
    ) -> impl Future<Output = Result<Conditioned, Transport>> {
        let answer = self.destination.client().write(
            "PUT",
            &format!("/doc/{}", grant.resource()),
            grant,
            Some(("If-Match", grant.expected().to_string())),
        );
        async move {
            match answer {
                Ok((200, revision)) => Ok(Conditioned::Written { revision }),
                Ok((412, _)) => Ok(Conditioned::PreconditionFailed),
                other => Err(transport(other)),
            }
        }
    }
}

struct ClaimAdapter {
    destination: Destination,
    barrier: Mutex<Barrier>,
}

impl ClaimAdapter {
    fn set_barrier(&self, barrier: Barrier) {
        *self.barrier.lock().unwrap() = barrier;
    }
}

fn bar_headers(bar: Option<&DispatchBar>) -> Vec<(&'static str, String)> {
    match bar {
        None => vec![],
        Some(DispatchBar::Deadline { at_ms }) => vec![("Dispatch-Deadline", at_ms.to_string())],
        Some(DispatchBar::Precondition { revision }) => vec![("If-Match", revision.clone())],
        Some(DispatchBar::Fence { token }) => vec![("Fence-Token", token.to_string())],
    }
}

fn delivered(answer: Result<(u16, String), Exchange>) -> Delivery {
    match answer {
        Err(Exchange::Unconnected) => Delivery::NotSent {
            proof: "the connection failed before any byte was written".to_string(),
        },
        Ok((200, receipt)) => Delivery::Delivered { receipt },
        Ok((408 | 409 | 412, _)) => Delivery::NotSent {
            proof: "the destination refused this dispatch before applying it".to_string(),
        },
        _ => Delivery::Unknown {
            reason: "the destination closed the exchange without an answer".to_string(),
        },
    }
}

fn header_of(response: &[u8], name: &str) -> Option<String> {
    let text = std::str::from_utf8(response).ok()?;
    let (head, _) = text.split_once("\r\n\r\n")?;
    head.lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(held, _)| held.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim().to_string())
}

impl ClaimedAdapter for ClaimAdapter {
    fn barrier(&self) -> Barrier {
        *self.barrier.lock().unwrap()
    }

    fn dispatch(&self, grant: &Grant<ByClaim>) -> impl Future<Output = Delivery> {
        let mut headers = vec![
            ("Authorization", format!("Bearer {TOKEN}")),
            ("Fiddle-Effect", grant.effect_id().0.clone()),
        ];
        headers.extend(bar_headers(grant.bar()));
        let answer = self.destination.client().exchange(
            "POST",
            &format!("/claimed/{}", grant.resource()),
            &headers,
            grant.payload(),
        );
        async move { delivered(answer) }
    }

    fn inspect(&self, grant: &Grant<ByClaim>) -> impl Future<Output = Inspection> {
        let barrier = self.barrier();
        let headers = match barrier {
            Barrier::Fence => vec![("Fence-Token", grant.epoch().to_string())],
            _ => vec![],
        };
        let answer = self.destination.client().raw(
            "GET",
            &format!("/claimed/{}", grant.payload()),
            &headers,
            "",
        );
        async move { inspected(barrier, answer) }
    }
}

fn inspected(barrier: Barrier, answer: Option<Vec<u8>>) -> Inspection {
    let Some(response) = answer else {
        return Inspection::Unresolved {
            reason: "the destination did not answer the inspection".to_string(),
        };
    };
    match parsed(&response) {
        Some((200, receipt)) => Inspection::Committed { receipt },
        Some((404, _)) => {
            let proof = "the destination holds no request for the payload".to_string();
            let barred = match barrier {
                Barrier::Fence => ArrivalBarred::DestinationFence {
                    token: header_of(&response, "fence-token")
                        .unwrap()
                        .parse()
                        .unwrap(),
                },
                Barrier::Precondition => ArrivalBarred::FailedPrecondition {
                    current: header_of(&response, "revision").unwrap(),
                },
                Barrier::Deadline { .. } | Barrier::Unbarred => ArrivalBarred::DispatchDeadline,
            };
            Inspection::NotSent { barred, proof }
        }
        _ => Inspection::Unresolved {
            reason: "the destination cannot say whether the request arrived".to_string(),
        },
    }
}

struct Adapters {
    value: ValueAdapter,
    key: KeyAdapter,
    revision: RevisionAdapter,
    claim: ClaimAdapter,
}

impl Adapters {
    fn start(world: &World, clock: &TestClock) -> Adapters {
        Adapters {
            value: ValueAdapter {
                destination: Destination::start(Protocol::Value, None, clock.handle()),
            },
            key: KeyAdapter {
                destination: Destination::start(Protocol::Key, None, clock.handle()),
            },
            revision: RevisionAdapter {
                destination: Destination::start(Protocol::Revision, None, clock.handle()),
            },
            claim: ClaimAdapter {
                destination: Destination::start(
                    Protocol::Claim,
                    Some(world.probe()),
                    clock.handle(),
                ),
                barrier: Mutex::new(Barrier::Unbarred),
            },
        }
    }

    fn of(&self, class: &str) -> &Destination {
        match class {
            "convergent" => &self.value.destination,
            "native-key" => &self.key.destination,
            "conditional" => &self.revision.destination,
            "claimed" => &self.claim.destination,
            other => panic!("`{other}` is not a delivery class this exercise declares"),
        }
    }

    fn total_arrivals(&self) -> usize {
        CLASSES
            .iter()
            .map(|class| self.of(class).arrivals().len())
            .sum()
    }

    fn named_effect_ids(&self) -> Vec<(&'static str, String)> {
        CLASSES
            .iter()
            .flat_map(|class| {
                self.of(class)
                    .arrivals()
                    .into_iter()
                    .filter(Arrival::writes)
                    .map(|arrival| (effect_of(class), arrival.effect.unwrap_or_default()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

#[derive(Clone)]
struct Probe {
    remote: PathBuf,
    work: WorkKey,
}

impl Probe {
    fn phase(&self) -> Option<String> {
        chain_of(&self.remote, &self.work)
            .pop()
            .and_then(|(_, record)| record.claims.first().map(|claim| phase_name(claim.phase)))
    }
}

fn phase_name(phase: ClaimPhase) -> String {
    serde_json::to_value(phase)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

struct TestClock(Arc<AtomicU64>);

impl TestClock {
    fn at(now_ms: u64) -> TestClock {
        TestClock(Arc::new(AtomicU64::new(now_ms)))
    }

    fn handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.0)
    }

    fn set(&self, now_ms: u64) {
        self.0.store(now_ms, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct World {
    dir: tempfile::TempDir,
    remote: PathBuf,
    work: WorkKey,
}

impl World {
    fn new(invocation: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&remote)],
        );
        for name in ["a", "b"] {
            git(
                dir.path(),
                &["clone", "-q", path(&remote), path(&dir.path().join(name))],
            );
        }
        World {
            dir,
            remote,
            work: work_key(invocation),
        }
    }

    fn authority(&self, name: &str) -> RecordAuthority {
        open(
            &self.dir.path().join(name),
            path(&self.remote),
            self.work.clone(),
        )
    }

    fn probe(&self) -> Probe {
        Probe {
            remote: self.remote.clone(),
            work: self.work.clone(),
        }
    }

    fn remote_record(&self) -> Option<WorkRecord> {
        chain_of(&self.remote, &self.work)
            .pop()
            .map(|(_, record)| record)
    }
}

fn chain_of(remote: &Path, work: &WorkKey) -> Vec<(String, WorkRecord)> {
    let verify = tempfile::tempdir().unwrap();
    git(verify.path(), &["init", "-q", "-b", "main"]);
    let record_ref = format!("refs/fiddle/records/{NAMESPACE}/{}", work.as_str());
    let fetched = test_git(verify.path())
        .args(["fetch", "-q", "--no-tags", path(remote), &record_ref])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    if !fetched.success() {
        return vec![];
    }
    git(
        verify.path(),
        &["rev-list", "--first-parent", "--reverse", "FETCH_HEAD"],
    )
    .lines()
    .filter_map(|revision| {
        let shown = test_git(verify.path())
            .args(["cat-file", "blob", &format!("{revision}:record.json")])
            .output()
            .unwrap();
        shown.status.success().then(|| {
            (
                revision.to_string(),
                WorkRecord::decode(&shown.stdout).unwrap(),
            )
        })
    })
    .collect()
}

fn admit(authority: &RecordAuthority, clock: &TestClock, owner: &str) -> Admitted {
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::Allow);
    let observed = block(authority.read(&cancel)).unwrap();
    match block(acquire(
        authority,
        &scope(&deployment, &cancel),
        clock,
        observed.as_ref(),
        generation_of(authority.work()),
        owner,
        TERM_MS,
    )) {
        Ok(Proceeded::Ran(admitted)) => admitted,
        Ok(Proceeded::Conflict { .. }) => panic!("the admission of {owner} races nothing"),
        Err(error) => panic!("the admission of {owner} was refused: {error}"),
    }
}

fn block<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn open(repository: &Path, remote: &str, work: WorkKey) -> RecordAuthority {
    let git = GitCli::new(
        PathBuf::from("git"),
        String::new(),
        "FIDDLE_GITHUB_TOKEN",
        PATIENT,
    );
    block(RecordAuthority::open(
        repository,
        remote,
        NAMESPACE,
        work,
        git,
        &CancellationToken::new(),
    ))
    .unwrap()
}

fn work_key(invocation: &str) -> WorkKey {
    let invocation = invocation.parse::<InvocationRef>().unwrap();
    WorkKey::derive(PROJECT, &invocation).unwrap()
}

fn generation_of(work: &WorkKey) -> GenerationId {
    GenerationId::of(&RequestKey::derive(work, "answer the brief", &[], &[]).unwrap())
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn test_git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fiddle test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "fiddle test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
    command
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = test_git(dir).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

#[test]
fn a_generation_keeps_one_claim_across_its_retries_and_a_new_generation_takes_its_own_without_resending(
) {
    let world = World::new("jira:ISP-G");
    let authority = world.authority("a");
    let clock = TestClock::at(ACQUIRED_AT);
    let first = admit(&authority, &clock, "first");
    let adapters = Adapters::start(&world, &clock);
    let effects = DeliveryEffects::link(LINKED).unwrap();
    let requirements = requirements(&[CLAIMED]);
    let cancel = CancellationToken::new();
    let deployment = Rule(DeploymentRule::Allow);
    let scope = scope(&deployment, &cancel);
    let step = step(&[CLAIMED]);
    let claimed = |lease: &Admitted| {
        let executor = DeliveryExecutor::new(&effects, &requirements, &authority, &scope, &clock);
        let proposal = DeliveryProposal {
            effect: EffectName::parse(CLAIMED).unwrap(),
            resource: RESOURCE.to_string(),
            payload: PAYLOAD.to_string(),
            epoch: lease.lease.epoch(),
            precondition: None,
        };
        let request = DeliveryRequest {
            lease: &lease.lease,
            step: &step,
            proposal: &proposal,
            decision: None,
        };
        deliver(&executor, "claimed", request, &adapters)["outcome"].clone()
    };
    let posts = || {
        adapters
            .claim
            .destination
            .arrivals()
            .iter()
            .filter(|arrival| arrival.method == "POST" && arrival.body == PAYLOAD)
            .count()
    };
    let claims = || {
        world
            .remote_record()
            .map(|record| {
                record
                    .claims
                    .iter()
                    .map(|claim| {
                        json!({
                            "id": claim.id.to_string(),
                            "phase": serde_json::to_value(claim.phase).unwrap(),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    let sent = claimed(&first);
    let retried = claimed(&first);
    let retried_posts = posts();
    let retried_claims = claims();

    clock.set(SUCCEEDED_AT);
    let observed = block(authority.read(&cancel)).unwrap();
    let later = GenerationId::of(
        &RequestKey::derive(authority.work(), "answer the brief again", &[], &[]).unwrap(),
    );
    let second = match block(acquire(
        &authority,
        &scope,
        &clock,
        observed.as_ref(),
        later,
        "second",
        TERM_MS,
    )) {
        Ok(Proceeded::Ran(admitted)) => admitted,
        other => panic!("the second generation is admitted: {:?}", other.err()),
    };
    let extended = claimed(&second);
    let after = claims();

    let measured = json!({
        "first_generation": [sent, retried],
        "posts_after_the_retry": retried_posts,
        "claims_after_the_retry": retried_claims,
        "second_generation": extended,
        "posts": posts(),
        "claims": after,
    });
    assert_eq!(
        measured["first_generation"],
        json!(["dispatched", "observed"]),
        "{measured:#}"
    );
    assert_eq!(
        retried_posts, 1,
        "a retried generation sends once: {measured:#}"
    );
    assert_eq!(retried_claims.len(), 1, "{measured:#}");
    assert_eq!(extended, json!("observed"), "{measured:#}");
    assert_eq!(
        posts(),
        1,
        "a new generation inspects first and sends nothing the destination holds: {measured:#}"
    );
    assert_eq!(
        after.len(),
        2,
        "the record keeps both generations' claims: {measured:#}"
    );
    assert_ne!(after[0]["id"], after[1]["id"], "{measured:#}");
    assert!(
        after
            .iter()
            .all(|claim| claim["phase"] == json!("committed")),
        "{measured:#}"
    );
}
