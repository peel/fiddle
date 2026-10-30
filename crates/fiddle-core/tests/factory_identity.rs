use fiddle_core::{
    content_digest, correlation_key, decision_request_id, effect_id, payload_hash,
    DefinitionContract, DefinitionDigest, Digest, Direction, EffectId, FactBinding, GenerationId,
    IdentityError, InvocationRef, NodeId, NodeKey, ProducerDigest, ProducerProfile, RequestKey,
    WorkKey, ENSURE_BRANCH_PUBLISHED, ENSURE_CHECK_REQUESTED, ENSURE_PULL_REQUEST,
    ENSURE_PULL_REQUEST_BODY, ENSURE_PULL_REQUEST_READY, JIRA_COMMENT_ADDED, JIRA_ISSUE_FILED,
    JIRA_ISSUE_TRANSITIONED, JIRA_PULL_REQUEST_LINKED, PUBLISH_DECISION_REQUEST,
    PULL_REQUEST_ANSWERED,
};
use serde_json::{json, Value};

fn invocation(text: &str) -> InvocationRef {
    text.parse().expect("a fixture invocation parses")
}

fn work() -> WorkKey {
    WorkKey::derive("acme/widget", &invocation("pr:acme/widget#7")).expect("work derives")
}

fn authorized(ids: &[&str]) -> Vec<Direction> {
    ids.iter()
        .map(|id| Direction {
            id: id.to_string(),
            authorized: true,
        })
        .collect()
}

fn generation(requirements: &str, observed: &[Direction], selected: &[&str]) -> GenerationId {
    GenerationId::of(
        &RequestKey::derive(&work(), requirements, observed, selected).expect("request derives"),
    )
}

fn contract(acceptance: &str) -> DefinitionContract {
    DefinitionContract {
        step_kind: "review".to_string(),
        input_schema: r#"{"type":"object","required":["candidate"]}"#.to_string(),
        output_schema: r#"{"type":"object","required":["verdict"]}"#.to_string(),
        required_facts: vec!["forge.pull_request".to_string(), "ci.checks".to_string()],
        minimum_authority: "read".to_string(),
        acceptance: acceptance.to_string(),
    }
}

fn producer(model: &str) -> ProducerProfile {
    ProducerProfile {
        model: model.to_string(),
        reasoning: "high".to_string(),
        prompt: "review the candidate".to_string(),
        tools: vec!["read_file".to_string(), "grep".to_string()],
        guides: vec!["rust".to_string()],
        context_policy: "fresh".to_string(),
        feedback: "final_gate".to_string(),
    }
}

fn node_key(generation: &GenerationId, definition: &DefinitionDigest, input: &str) -> NodeKey {
    NodeKey {
        generation: *generation,
        node: NodeId::parse("review/0").expect("node path parses"),
        definition: *definition,
        input: Digest::of_fields("review.input", &[input.as_bytes()]),
    }
}

fn legacy_hashes_unchanged() -> bool {
    let spellings = [
        (ENSURE_BRANCH_PUBLISHED, "ensure_branch_published"),
        (ENSURE_PULL_REQUEST, "ensure_pull_request"),
        (ENSURE_CHECK_REQUESTED, "ensure_check_requested"),
        (PUBLISH_DECISION_REQUEST, "publish_decision_request"),
        (ENSURE_PULL_REQUEST_READY, "ensure_pull_request_ready"),
        (ENSURE_PULL_REQUEST_BODY, "ensure_pull_request_body"),
        (PULL_REQUEST_ANSWERED, "pull_request_answered"),
        (JIRA_ISSUE_FILED, "jira.issue_filed"),
        (JIRA_COMMENT_ADDED, "jira.comment_added"),
        (JIRA_ISSUE_TRANSITIONED, "jira.issue_transitioned"),
        (JIRA_PULL_REQUEST_LINKED, "jira.pull_request_linked"),
    ];
    let vectors = [
        (
            effect_id(
                "acme/widget",
                "beans:w-1",
                ENSURE_PULL_REQUEST,
                "main<-fiddle/abc",
            )
            .0,
            "39b2e77d1d17cb20",
        ),
        (payload_hash(r#"{"title":"a"}"#).0, "7950cf4c9a0b76f2"),
        (content_digest("covers 1 CVE"), "05db770304e5f9bb"),
        (
            correlation_key("acme/widget", "beans:w-1"),
            "0c5814fadd896c65",
        ),
        (
            decision_request_id(
                "acme/widget",
                "beans:w-1",
                &EffectId("0123456789abcdef".to_string()),
            )
            .0,
            "5ca2cc44a399ec7b",
        ),
    ];
    spellings.iter().all(|(shipped, frozen)| shipped == frozen)
        && vectors.iter().all(|(computed, frozen)| computed == frozen)
}

fn exercise(input: Value) -> Value {
    let requirements = input["requirements"].as_str().expect("requirements");
    let selected: Vec<&str> = input["selected_mentions"]
        .as_array()
        .expect("selected mentions")
        .iter()
        .map(|id| id.as_str().expect("a mention id is text"))
        .collect();
    let mut observed = authorized(&selected);
    let first = generation(requirements, &observed, &selected);
    let retried = generation(requirements, &observed, &selected);

    let unrelated = match input["unrelated_comment_added"].as_bool() {
        Some(true) => {
            observed.extend(authorized(&["23"]));
            observed.push(Direction {
                id: "24".to_string(),
                authorized: false,
            });
            json!(generation(requirements, &observed, &selected) == first)
        }
        _ => Value::Null,
    };

    observed.extend(authorized(&["31"]));
    let mut redirected = selected.clone();
    redirected.push("31");
    let redirected = generation(requirements, &observed, &redirected);

    let definition = DefinitionDigest::derive(&contract("verdict == pass")).expect("contract");
    let node = node_key(&first, &definition, requirements);

    let producer_outcome = match input["producer_changed"].as_bool() {
        Some(true) => {
            let before = ProducerDigest::derive(&producer("model-a")).expect("producer");
            let after = ProducerDigest::derive(&producer("model-b")).expect("producer");
            let unchanged_definition =
                DefinitionDigest::derive(&contract("verdict == pass")).expect("contract");
            json!(
                before != after
                    && unchanged_definition == definition
                    && node_key(&first, &unchanged_definition, requirements) == node
            )
        }
        _ => Value::Null,
    };

    let validator_outcome = match input["validator_changed"].as_bool() {
        Some(true) => {
            let changed = DefinitionDigest::derive(&contract("verdict == pass && findings == 0"))
                .expect("contract");
            json!(changed != definition && node_key(&first, &changed, requirements) != node)
        }
        _ => Value::Null,
    };

    json!({
        "retry_generation_same": retried == first,
        "unrelated_generation_same": unrelated,
        "selected_direction_generation_changes": redirected != first,
        "producer_does_not_change_contract": producer_outcome,
        "validator_changes_contract": validator_outcome,
        "input_changes_node": node_key(&first, &definition, "repair B") != node,
        "legacy_hashes_unchanged": legacy_hashes_unchanged(),
    })
}

#[test]
fn derive_distinct_semantic_work_and_node_identities() {
    let measured = exercise(
        json!({"requirements":"repair A","selected_mentions":["17"],"unrelated_comment_added":true,"producer_changed":true,"validator_changed":true}),
    );
    assert_eq!(measured["unrelated_generation_same"], json!(true));
    assert_eq!(
        measured["selected_direction_generation_changes"],
        json!(true)
    );
    assert_eq!(measured["producer_does_not_change_contract"], json!(true));
    assert_eq!(measured["validator_changes_contract"], json!(true));
    assert_eq!(measured["legacy_hashes_unchanged"], json!(true));
}

#[test]
fn a_retry_keeps_its_generation_and_a_changed_input_moves_the_node() {
    let measured = exercise(json!({"requirements":"repair A","selected_mentions":["17"]}));
    assert_eq!(measured["retry_generation_same"], json!(true));
    assert_eq!(measured["input_changes_node"], json!(true));
    assert_eq!(measured["unrelated_generation_same"], Value::Null);
    assert_eq!(measured["producer_does_not_change_contract"], Value::Null);
    assert_eq!(measured["validator_changes_contract"], Value::Null);
}

#[test]
fn a_changed_requirement_moves_the_generation() {
    let observed = authorized(&["17"]);
    assert_ne!(
        generation("repair A", &observed, &["17"]),
        generation("repair B", &observed, &["17"])
    );
    assert_eq!(
        generation("repair A", &observed, &["17"]),
        generation("repair A", &observed, &["17"])
    );
}

#[test]
fn the_selected_directions_are_a_set() {
    let observed = authorized(&["17", "31"]);
    assert_eq!(
        generation("repair A", &observed, &["17", "31"]),
        generation("repair A", &observed, &["31", "17"])
    );
    assert_eq!(
        RequestKey::derive(&work(), "repair A", &observed, &["17", "17"]),
        Err(IdentityError::DuplicateEntry {
            field: "selected direction",
            entry: "17".to_string()
        })
    );
}

#[test]
fn a_direction_outside_the_authorized_observation_is_refused() {
    let observed = vec![
        Direction {
            id: "17".to_string(),
            authorized: true,
        },
        Direction {
            id: "24".to_string(),
            authorized: false,
        },
    ];
    assert!(RequestKey::derive(&work(), "repair A", &observed, &["17"]).is_ok());
    assert_eq!(
        RequestKey::derive(&work(), "repair A", &observed, &["24"]),
        Err(IdentityError::UnauthorizedDirection("24".to_string()))
    );
    assert_eq!(
        RequestKey::derive(&work(), "repair A", &observed, &["99"]),
        Err(IdentityError::UnobservedDirection("99".to_string()))
    );
}

#[test]
fn duplicate_observed_directions_are_refused_in_every_authority_order() {
    let outcomes: Vec<_> = [[true, false], [false, true], [true, true], [false, false]]
        .into_iter()
        .map(|authorities| {
            let observed: Vec<_> = authorities
                .into_iter()
                .map(|authorized| Direction {
                    id: "17".to_string(),
                    authorized,
                })
                .collect();
            RequestKey::derive(&work(), "repair A", &observed, &["17"])
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![
            Err(IdentityError::DuplicateEntry {
                field: "observed direction",
                entry: "17".to_string(),
            });
            4
        ]
    );
    assert_eq!(
        generation("repair A", &authorized(&["17", "31"]), &["17", "31"]),
        generation("repair A", &authorized(&["31", "17"]), &["31", "17"])
    );
}

#[test]
fn work_identity_binds_project_and_invocation() {
    let base = work();
    let other_project =
        WorkKey::derive("acme/gadget", &invocation("pr:acme/widget#7")).expect("work");
    let other_invocation =
        WorkKey::derive("acme/widget", &invocation("pr:acme/widget#8")).expect("work");
    assert_ne!(base, other_project);
    assert_ne!(base, other_invocation);
    assert_eq!(
        base,
        WorkKey::derive("acme/widget", &invocation("pr:acme/widget#7")).expect("work")
    );
    assert_eq!(
        WorkKey::derive("", &invocation("pr:acme/widget#7")),
        Err(IdentityError::EmptyField("project"))
    );
}

#[test]
fn the_work_key_is_full_blake3_over_the_literal_canonical_bytes() {
    let canonical: Vec<u8> = [
        &[0, 0, 0, 0, 0, 0, 0, 18][..],
        b"fiddle.identity.v1",
        &[0, 0, 0, 0, 0, 0, 0, 4],
        b"work",
        &[0, 0, 0, 0, 0, 0, 0, 11],
        b"acme/widget",
        &[0, 0, 0, 0, 0, 0, 0, 16],
        b"pr:acme/widget#7",
    ]
    .concat();
    let expected = blake3::hash(&canonical).to_hex().to_string();
    assert_eq!(work().as_str(), expected);
    assert_eq!(work().as_str().len(), 64);
    assert_eq!(work().digest().to_string(), expected);
}

#[test]
fn the_request_key_frames_the_sorted_direction_set_in_literal_canonical_bytes() {
    let observed = authorized(&["31", "17"]);
    let request = RequestKey::derive(&work(), "repair A", &observed, &["31", "17"]).expect("ok");
    let canonical: Vec<u8> = [
        &[0, 0, 0, 0, 0, 0, 0, 18][..],
        b"fiddle.identity.v1",
        &[0, 0, 0, 0, 0, 0, 0, 7],
        b"request",
        &[0, 0, 0, 0, 0, 0, 0, 32],
        &work().digest().0,
        &[0, 0, 0, 0, 0, 0, 0, 8],
        b"repair A",
        &[0, 0, 0, 0, 0, 0, 0, 8],
        &[0, 0, 0, 0, 0, 0, 0, 2],
        &[0, 0, 0, 0, 0, 0, 0, 2],
        b"17",
        &[0, 0, 0, 0, 0, 0, 0, 2],
        b"31",
    ]
    .concat();
    assert_eq!(request.0 .0, *blake3::hash(&canonical).as_bytes());

    let generation = GenerationId::of(&request);
    let canonical: Vec<u8> = [
        &[0, 0, 0, 0, 0, 0, 0, 18][..],
        b"fiddle.identity.v1",
        &[0, 0, 0, 0, 0, 0, 0, 10],
        b"generation",
        &[0, 0, 0, 0, 0, 0, 0, 32],
        &request.0 .0,
    ]
    .concat();
    assert_eq!(generation.0 .0, *blake3::hash(&canonical).as_bytes());
}

#[test]
fn length_prefixes_keep_adjacent_fields_apart() {
    assert_ne!(
        Digest::of_fields("d", &[b"ab".as_slice(), b"c"]),
        Digest::of_fields("d", &[b"a".as_slice(), b"bc"])
    );
    assert_ne!(
        Digest::of_fields("d", &[b"x"]),
        Digest::of_fields("e", &[b"x"])
    );
}

#[test]
fn a_scheduled_request_binds_its_host_slot_and_observed_input() {
    let input = Digest::of_fields("scan", &[b"lockfile v1"]);
    let slot = |slot: &str, input: &Digest| {
        GenerationId::of(&RequestKey::scheduled(&work(), slot, input).expect("scheduled"))
    };
    assert_eq!(slot("2026-10-16", &input), slot("2026-10-16", &input));
    assert_ne!(slot("2026-10-16", &input), slot("2026-10-17", &input));
    assert_ne!(
        slot("2026-10-16", &input),
        slot("2026-10-16", &Digest::of_fields("scan", &[b"lockfile v2"]))
    );
    assert_eq!(
        RequestKey::scheduled(&work(), "", &input),
        Err(IdentityError::EmptyField("slot"))
    );
}

#[test]
fn a_fact_revision_is_outside_the_semantic_digest() {
    let bound = FactBinding::observe("forge.pull_request", "rev-1", b"head abc").expect("fact");
    let revised = FactBinding::observe("forge.pull_request", "rev-2", b"head abc").expect("fact");
    let changed = FactBinding::observe("forge.pull_request", "rev-3", b"head def").expect("fact");
    assert_ne!(bound.revision, revised.revision);
    assert_eq!(bound.retains(&revised), Ok(true));
    assert_eq!(bound.retains(&changed), Ok(false));
    let other = FactBinding::observe("ci.checks", "rev-1", b"head abc").expect("fact");
    assert_ne!(bound.digest, other.digest);
    assert_eq!(
        bound.retains(&other),
        Err(IdentityError::FactSourceMismatch {
            bound: "forge.pull_request".to_string(),
            current: "ci.checks".to_string(),
        })
    );
}

#[test]
fn every_definition_field_moves_the_definition_digest() {
    let base = DefinitionDigest::derive(&contract("verdict == pass")).expect("contract");
    let variants: Vec<fn(&mut DefinitionContract)> = vec![
        |c| c.step_kind = "evaluate".to_string(),
        |c| c.input_schema = r#"{"type":"object"}"#.to_string(),
        |c| c.output_schema = r#"{"type":"string"}"#.to_string(),
        |c| c.required_facts.push("tracker.issue".to_string()),
        |c| c.minimum_authority = "write".to_string(),
        |c| c.acceptance = "verdict == fail".to_string(),
    ];
    for (index, change) in variants.into_iter().enumerate() {
        let mut changed = contract("verdict == pass");
        change(&mut changed);
        assert_ne!(
            DefinitionDigest::derive(&changed).expect("contract"),
            base,
            "variant {index}"
        );
    }
    let mut reordered = contract("verdict == pass");
    reordered.required_facts.reverse();
    assert_eq!(DefinitionDigest::derive(&reordered).expect("ok"), base);
}

#[test]
fn every_producer_field_moves_the_producer_digest() {
    let base = ProducerDigest::derive(&producer("model-a")).expect("producer");
    let variants: Vec<fn(&mut ProducerProfile)> = vec![
        |p| p.model = "model-b".to_string(),
        |p| p.reasoning = "low".to_string(),
        |p| p.prompt = "review harder".to_string(),
        |p| p.tools.push("bash".to_string()),
        |p| p.guides.push("python".to_string()),
        |p| p.context_policy = "shared".to_string(),
        |p| p.feedback = "on_failure".to_string(),
    ];
    for (index, change) in variants.into_iter().enumerate() {
        let mut changed = producer("model-a");
        change(&mut changed);
        assert_ne!(
            ProducerDigest::derive(&changed).expect("producer"),
            base,
            "variant {index}"
        );
    }
    let mut duplicated = producer("model-a");
    duplicated.tools.push("grep".to_string());
    assert_eq!(
        ProducerDigest::derive(&duplicated),
        Err(IdentityError::DuplicateEntry {
            field: "tool",
            entry: "grep".to_string()
        })
    );
}

#[test]
fn malformed_digests_are_refused() {
    let good = "0".repeat(64);
    assert_eq!(Digest::parse(&good).map(|d| d.to_string()), Ok(good));
    for text in [
        "0".repeat(63),
        "0".repeat(65),
        "A".repeat(64),
        format!("{}g", "0".repeat(63)),
        "0".repeat(16),
    ] {
        assert_eq!(
            Digest::parse(&text),
            Err(IdentityError::MalformedDigest {
                length: text.chars().count()
            }),
            "{text}"
        );
    }
    assert!(WorkKey::parse(&"A".repeat(64)).is_err());
    assert_eq!(WorkKey::parse(work().as_str()).expect("round trip"), work());
}

#[test]
fn a_digest_round_trips_through_its_wire_spelling() {
    let digest = Digest::of_fields("d", &[b"x"]);
    let wire = serde_json::to_string(&digest).expect("serialize");
    assert_eq!(wire, format!("\"{digest}\""));
    assert_eq!(
        serde_json::from_str::<Digest>(&wire).expect("deserialize"),
        digest
    );
    assert!(serde_json::from_str::<Digest>("\"0123456789abcdef\"").is_err());
}

#[test]
fn malformed_node_paths_are_refused() {
    for good in ["review", "review/0", "fan_out/branch-2/judge"] {
        assert_eq!(
            NodeId::parse(good).map(|n| n.as_str().to_string()),
            Ok(good.to_string())
        );
    }
    for bad in [
        "",
        "/review",
        "review/",
        "review//0",
        "Review",
        "review/../x",
        "a.b",
        "a b",
    ] {
        assert_eq!(
            NodeId::parse(bad),
            Err(IdentityError::MalformedNodeId(bad.to_string())),
            "{bad:?}"
        );
    }
}
