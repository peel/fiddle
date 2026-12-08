use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use fiddle_runtime::core::{
    effect_id, CapabilityId, DeploymentRule, EffectName, FactBinding, HumanDecisionRequirement,
    InvocationRef, ProducerProfile, RequestKey, WorkKey, ENSURE_BRANCH_PUBLISHED,
    ENSURE_CHECK_REQUESTED, ENSURE_PULL_REQUEST, JIRA_ISSUE_TRANSITIONED, JIRA_PULL_REQUEST_LINKED,
};
use fiddle_runtime::effect::{DeploymentPolicy, EffectContext, EffectTrace, ExecutionStep};
use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::agent_profile::{AgentProfile, Approval, Profiles};
use fiddle_runtime::factory::artifact::{ArtifactKind, ObjectId};
use fiddle_runtime::factory::docker_worker::HarvestBounds;
use fiddle_runtime::factory::evaluation::{
    Judgment, Oracle, ReviewRequest, ReviewUnavailable, SemanticReview, SemanticReviewer,
    TrustedHost, Validator,
};
use fiddle_runtime::factory::lease::Clock;
use fiddle_runtime::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::publication::{self, Publication, Publishes, TicketTarget};
use fiddle_runtime::factory::record_authority::{RecordAuthority, RecordScope};
use fiddle_runtime::factory::registry::{CapabilityDescriptor, ContractRequirements};
use fiddle_runtime::factory::runner::{
    self, Acceptance, Admission, Delivered, Edit, EditError, Editing, Editor, Ran, RunError, Tail,
    TailStep, Work,
};
use fiddle_runtime::factory::scheduler::Pools;
use fiddle_runtime::git::GitCli;
use fiddle_runtime::jira::comment::marker_for;
use fiddle_runtime::jira::link::link_text;
use fiddle_runtime::jira::{canonical_revision, JiraHttp};
use fiddle_runtime::workspace::WorkspacePath;
use fiddle_runtime::{branch_target, pull_request_target, GhCli};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const NAMESPACE: &str = "fiddle/meta";
const PROJECT: &str = "fiddle";
const INVOCATION: &str = "jira:ISP-9";
const CAPABILITY: &str = "fixture.publish";
const ORACLE_ROOT: &str = "tests/acceptance";
const CHECK: &str = "tests/acceptance/check.sh";
const VERSION: &str = "src/version.txt";
const REQUIREMENT: &str = "bump alpine to 3.20";
const BUMPED: &str = "3.20\n";
const REPO: &str = "acme/icecube";
const OWNER: &str = "acme";
const BRANCH: &str = "fiddle/isp-9";
const BASE_BRANCH: &str = "main";
const TITLE: &str = "Bump alpine to 3.20";
const BODY: &str = "Previously the image ran alpine 3.19.\n\nNow it runs alpine 3.20.";
const ISSUE: &str = "ISP-9";
const UPDATED: &str = "2026-10-27T10:00:00.000+0000";
const READY: &str = "Ready";
const REACHING: &str = "In Review";
const TICKET_FACT: &str = "jira.issue";
const FIDDLE_ACCOUNT: &str = "70121:fiddle";
const STRANGER_ACCOUNT: &str = "70121:stranger";
const PATIENT: Duration = Duration::from_secs(60);
const TERM_MS: u64 = 20_000;
const LAPSE: Duration = Duration::from_millis(20_300);
const STEPS: [&str; 4] = [
    publication::BRANCH_SEGMENT,
    publication::PULL_REQUEST_SEGMENT,
    publication::LINK_SEGMENT,
    publication::TRANSITION_SEGMENT,
];

#[test]
fn publish_accepted_candidates_from_the_tail_with_legacy_identities() {
    let measured = exercise(
        json!({"cases":["publish","retry-after-each-step","legacy-present","legacy-mismatch","fact-revision-only"]}),
    );
    assert_eq!(
        measured["branch_at_candidate_commit"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["later_step_reads_earlier_receipt"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["legacy_effect_identities_kept"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["retry_repeats_no_model_call_or_write"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["legacy_exact_adopted_without_write"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["legacy_mismatch_refused"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["revision_only_change_reuses"],
        json!(true),
        "{measured:#}"
    );
}

#[test]
fn a_pull_request_head_branch_that_is_gone_is_refused_and_never_created() {
    let world = World::new();
    let ran = world.run_tail(
        &world.issue_at("r1", b"the ticket"),
        &publication::branch_tail::<GoneHead>(),
    );
    let refused = match &ran {
        Err(EditError::Run(RunError::Refused { segment, proof })) => {
            segment.ends_with(publication::BRANCH_SEGMENT)
                && proof.contains(GONE_BRANCH)
                && proof.contains("no longer exists")
        }
        _ => false,
    };
    assert!(refused, "{}", outcome(&ran));
    assert_eq!(
        std::fs::read_to_string(world.stub.join("pushes.log")).unwrap_or_default(),
        "",
        "nothing was pushed"
    );
    assert_eq!(world.forge_ref(GONE_BRANCH), None, "no branch was created");
}

#[test]
fn an_unreadable_head_branch_is_not_sent_and_a_later_run_may_send_it() {
    let world = World::new();
    std::fs::write(world.stub.join("refs_unreadable_after_a_read"), "502").unwrap();
    let ran = world.run_tail(
        &world.issue_at("r1", b"the ticket"),
        &publication::branch_tail::<GoneHead>(),
    );
    let not_sent = match &ran {
        Err(EditError::Run(RunError::NotSent { segment, proof })) => {
            segment.ends_with(publication::BRANCH_SEGMENT)
                && proof.contains(GONE_BRANCH)
                && proof.contains("could not be read before the push")
        }
        _ => false,
    };
    assert!(not_sent, "{}", outcome(&ran));
    assert_eq!(
        std::fs::read_to_string(world.stub.join("pushes.log")).unwrap_or_default(),
        "",
        "nothing was pushed"
    );
    assert_eq!(world.forge_ref(GONE_BRANCH), None, "no branch was created");
}

#[test]
fn a_checked_tail_requests_one_check_run_and_adopts_one_already_requested() {
    let world = World::new();
    let facts = world.issue_at("r1", b"the ticket");
    let first = world.run_tail(&facts, &publication::checked_tail::<Checked>());
    let second = world.run_tail(&facts, &publication::checked_tail::<Checked>());
    assert_eq!(outcome(&first), "ran");
    assert_eq!(outcome(&second), "ran");
    assert_eq!(world.dispatches(), 1, "a rerun dispatches no second run");
    assert_eq!(check_receipt(&first).as_deref(), Some("run/4200"));

    let requested = World::new();
    seeded_runs(&requested, &[this_run_name()]);
    let adopted = requested.run_tail(
        &requested.issue_at("r1", b"the ticket"),
        &publication::checked_tail::<Checked>(),
    );
    assert_eq!(outcome(&adopted), "ran");
    assert_eq!(
        requested.dispatches(),
        0,
        "a run the legacy route already requested is adopted, not requested again"
    );
    assert_eq!(check_receipt(&adopted).as_deref(), Some("run/4200"));
}

fn check_receipt(ran: &Result<Ran, EditError>) -> Option<String> {
    ran.as_ref().ok().and_then(|ran| {
        ran.effects
            .iter()
            .find(|stage| stage.node.as_str().ends_with(publication::CHECK_SEGMENT))
            .and_then(|stage| stage.claim.as_ref())
            .and_then(|claim| claim.receipt.clone())
    })
}

fn seeded_runs(world: &World, names: &[String]) {
    let runs: Vec<Value> = names
        .iter()
        .map(|name| json!({"name": name, "status": "queued", "head_branch": BRANCH}))
        .collect();
    std::fs::write(world.stub.join("runs_seed"), Value::Array(runs).to_string()).unwrap();
}

fn this_run_name() -> String {
    let target = fiddle_runtime::check_request_target(REPO, WORKFLOW, BRANCH);
    fiddle_runtime::github::run_name(&effect_id(
        PROJECT,
        INVOCATION,
        ENSURE_CHECK_REQUESTED,
        &target,
    ))
}

#[test]
fn a_check_run_listed_late_within_the_read_bound_is_delivered_with_one_dispatch() {
    let world = World::new();
    std::fs::write(world.stub.join("runs_listed_from_read"), "3").unwrap();
    let ran = world.run_tail(
        &world.issue_at("r1", b"the ticket"),
        &publication::checked_tail::<Checked>(),
    );
    assert_eq!(outcome(&ran), "ran");
    assert_eq!(world.dispatches(), 1);
    assert_eq!(check_receipt(&ran).as_deref(), Some("run/4200"));
}

#[test]
fn the_planned_read_bound_is_the_one_the_check_step_reads_with() {
    let world = World::new();
    std::fs::write(world.stub.join("runs_listed_from_read"), "3").unwrap();
    let ran = world.run_tail(
        &world.issue_at("r1", b"the ticket"),
        &publication::checked_tail::<CheckedOnce>(),
    );
    assert_eq!(outcome(&ran), "suspended unresolved_effect");
    assert_eq!(world.dispatches(), 1);
}

#[test]
fn a_check_run_listed_after_the_read_bound_is_unknown_and_its_resume_dispatches_nothing() {
    let world = World::new();
    let facts = world.issue_at("r1", b"the ticket");
    std::fs::write(world.stub.join("runs_listed_from_read"), "50").unwrap();
    let unknown = world.run_tail(&facts, &publication::checked_tail::<Checked>());
    assert_eq!(outcome(&unknown), "suspended unresolved_effect");
    assert_eq!(world.dispatches(), 1);
    std::fs::remove_file(world.stub.join("runs_listed_from_read")).unwrap();
    let resumed = world.run_tail(&facts, &publication::checked_tail::<Checked>());
    assert_eq!(outcome(&resumed), "ran");
    assert_eq!(world.dispatches(), 1, "the resume adopts the run it lost");
    assert_eq!(check_receipt(&resumed).as_deref(), Some("run/4200"));
}

#[test]
fn two_runs_with_this_effect_s_name_are_named_and_neither_is_taken() {
    let world = World::new();
    seeded_runs(&world, &[this_run_name(), this_run_name()]);
    let ran = world.run_tail(
        &world.issue_at("r1", b"the ticket"),
        &publication::checked_tail::<Checked>(),
    );
    let told = outcome(&ran);
    assert!(
        told.contains("2 results at the destination carry this effect's name"),
        "{told}"
    );
    assert_eq!(world.dispatches(), 0);
}

#[test]
fn a_full_page_of_runs_is_refused_and_nothing_is_dispatched() {
    let world = World::new();
    let others: Vec<String> = (0..100).map(|at| format!("someone-else-{at}")).collect();
    seeded_runs(&world, &others);
    let ran = world.run_tail(
        &world.issue_at("r1", b"the ticket"),
        &publication::checked_tail::<Checked>(),
    );
    let told = outcome(&ran);
    assert!(
        told.contains("the destination did not settle `ensure_check_requested`: the destination answer could not be read"),
        "{told}"
    );
    assert_eq!(world.dispatches(), 0);
}

fn exercise(input: Value) -> Value {
    let cases: Vec<String> = input["cases"]
        .as_array()
        .expect("the cases are a list")
        .iter()
        .map(|case| case.as_str().expect("a case is named").to_string())
        .collect();
    let mut pending = cases.into_iter();
    let mut measured = serde_json::Map::new();
    loop {
        let running: Vec<_> = pending
            .by_ref()
            .take(2)
            .map(|case| {
                std::thread::spawn(move || {
                    let mut measured = serde_json::Map::new();
                    match case.as_str() {
                        "publish" => published(&mut measured),
                        "retry-after-each-step" => retried(&mut measured),
                        "legacy-present" => adopted(&mut measured, BODY),
                        "legacy-mismatch" => {
                            adopted(&mut measured, "a body the legacy run wrote");
                            mismatched(&mut measured);
                        }
                        "fact-revision-only" => {
                            revised(&mut measured);
                            unpublishable_reuse(&mut measured);
                        }
                        other => panic!("no case is named {other}"),
                    }
                    measured
                })
            })
            .collect();
        if running.is_empty() {
            break;
        }
        for case in running {
            measured.extend(case.join().expect("a case runs to its end"));
        }
    }
    Value::Object(measured)
}

fn published(measured: &mut serde_json::Map<String, Value>) {
    let world = World::new();
    let ran = world.run(&world.issue_at("r1", b"the ticket"));
    let candidate = candidate_of(&ran);
    let branch = world.forge_branch();
    measured.insert(
        "branch_at_candidate_commit".into(),
        json!(candidate.is_some() && branch == candidate),
    );
    let claims = world.claims();
    let pull_request = claims
        .iter()
        .find(|claim| claim["operation"] == json!(ENSURE_PULL_REQUEST))
        .and_then(|claim| claim["receipt"].as_str())
        .and_then(|receipt| receipt.strip_prefix("pull/"))
        .and_then(|number| number.parse::<u64>().ok());
    let notes = world.tracker.comments();
    let listed = world.forge_pull_requests();
    let reads_receipt = pull_request.is_some_and(|number| {
        listed.contains(&number) && notes.len() == 1 && notes[0].contains(&link_text(REPO, number))
    });
    measured.insert(
        "later_step_reads_earlier_receipt".into(),
        json!(reads_receipt),
    );
    let updated = canonical_revision(UPDATED).unwrap();
    let ticket_target = format!("{ISSUE}@{updated}");
    let expected = [
        (ENSURE_BRANCH_PUBLISHED, branch_target(BRANCH)),
        (
            ENSURE_PULL_REQUEST,
            pull_request_target(REPO, OWNER, BRANCH, BASE_BRANCH),
        ),
        (JIRA_PULL_REQUEST_LINKED, ticket_target.clone()),
        (JIRA_ISSUE_TRANSITIONED, ticket_target.clone()),
    ];
    let claimed: Vec<(String, String, String)> = claims
        .iter()
        .map(|claim| {
            (
                claim["operation"].as_str().unwrap_or_default().to_string(),
                claim["resource"].as_str().unwrap_or_default().to_string(),
                claim["phase"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let all_committed = expected.iter().all(|(kind, target)| {
        claimed.iter().any(|(operation, resource, phase)| {
            operation == kind && resource == target && phase == "committed"
        })
    });
    let marker = marker_for(&effect_id(
        PROJECT,
        INVOCATION,
        JIRA_PULL_REQUEST_LINKED,
        &ticket_target,
    ));
    let marked = notes.first().is_some_and(|note| note.contains(&marker));
    measured.insert(
        "legacy_effect_identities_kept".into(),
        json!(all_committed && marked && claimed.len() == expected.len()),
    );
    measured.insert(
        "publish".into(),
        json!({
            "outcome": outcome(&ran),
            "candidate": candidate,
            "branch": branch,
            "claims": claimed,
            "notes": notes,
            "pull_requests": listed,
            "status": world.tracker.status(),
        }),
    );
}

fn retried(measured: &mut serde_json::Map<String, Value>) {
    let mut held = true;
    let mut detail = serde_json::Map::new();
    for failing in STEPS {
        let (step_held, step_detail) = retried_after(failing);
        held &= step_held;
        detail.insert(failing.to_string(), step_detail);
    }
    measured.insert("retry_repeats_no_model_call_or_write".into(), json!(held));
    measured.insert("retry".into(), Value::Object(detail));
}

fn retried_after(failing: &str) -> (bool, Value) {
    let world = World::new();
    let facts = world.issue_at("r1", b"the ticket");
    world.fails(failing, true);
    let first = world.run(&facts);
    world.fails(failing, false);
    std::thread::sleep(LAPSE);
    let second = world.run(&facts);
    let counted = world.counts();
    let completed = matches!(&second, Ok(ran) if ran.suspended.is_none());
    let once = counted
        == json!({"edits": 1, "pushes": 1, "pull_requests": 1, "links": 1, "transitions": 1});
    (
        first.is_err() && completed && once,
        json!({
            "first": outcome(&first),
            "second": outcome(&second),
            "counts": counted,
        }),
    )
}

fn adopted(measured: &mut serde_json::Map<String, Value>, legacy_body: &str) {
    let world = World::new();
    let facts = world.issue_at("r1", b"the ticket");
    world.fails(publication::BRANCH_SEGMENT, true);
    let first = world.run(&facts);
    let candidate = world.candidate_in_record();
    world.fails(publication::BRANCH_SEGMENT, false);
    if let Some(candidate) = &candidate {
        world.legacy_published(candidate, legacy_body);
    }
    std::thread::sleep(LAPSE);
    let second = world.run(&facts);
    let counted = world.counts();
    let claims = world.claims();
    let exact = legacy_body == BODY;
    let receipts: Vec<Value> = claims
        .iter()
        .map(|claim| json!([claim["operation"], claim["phase"], claim["receipt"]]))
        .collect();
    let suspension = second
        .as_ref()
        .ok()
        .and_then(|ran| ran.suspended.as_ref())
        .map(|suspension| {
            (
                suspension.reason.to_string(),
                suspension.node.as_str().to_string(),
            )
        });
    let stages: Vec<(String, Option<String>, bool)> = second
        .as_ref()
        .map(|ran| {
            ran.effects
                .iter()
                .map(|stage| {
                    (
                        stage.node.as_str().to_string(),
                        stage.claim.as_ref().and_then(|claim| claim.receipt.clone()),
                        stage.claim.as_ref().is_some_and(|claim| claim.dispatched),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let unwritten = counted["pull_requests"] == json!(0)
        && counted["links"] == json!(0)
        && counted["transitions"] == json!(0);
    match exact {
        true => {
            let adopted = matches!(&second, Ok(ran) if ran.suspended.is_none())
                && unwritten
                && stages.iter().any(|(node, receipt, dispatched)| {
                    node.ends_with(publication::PULL_REQUEST_SEGMENT)
                        && receipt.as_deref() == Some("pull/41")
                        && !dispatched
                })
                && stages.iter().any(|(node, receipt, dispatched)| {
                    node.ends_with(publication::LINK_SEGMENT)
                        && receipt
                            .as_deref()
                            .is_some_and(|receipt| receipt.starts_with("comment/"))
                        && !dispatched
                });
            measured.insert(
                "legacy_exact_adopted_without_write".into(),
                json!(first.is_err() && candidate.is_some() && adopted),
            );
        }
        false => {
            let refused = unwritten
                && suspension.as_ref().is_some_and(|(reason, node)| {
                    reason == "unresolved_effect"
                        && node.ends_with(publication::PULL_REQUEST_SEGMENT)
                });
            measured.insert(
                "legacy_mismatch_refused".into(),
                json!(first.is_err() && candidate.is_some() && refused),
            );
        }
    }
    measured.insert(
        format!("legacy_{}", if exact { "present" } else { "mismatch" }),
        json!({
            "first": outcome(&first),
            "second": outcome(&second),
            "counts": counted,
            "claims": receipts,
            "stages": stages,
            "suspension": suspension,
        }),
    );
}

fn stages_of(ran: &Result<Ran, EditError>) -> Vec<(String, bool)> {
    ran.as_ref()
        .map(|ran| {
            ran.effects
                .iter()
                .map(|stage| {
                    (
                        stage.node.as_str().to_string(),
                        stage.claim.as_ref().is_some_and(|claim| claim.dispatched),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn refused_at(ran: &Result<Ran, EditError>, segment: &str) -> bool {
    ran.as_ref()
        .ok()
        .and_then(|ran| ran.suspended.as_ref())
        .is_some_and(|suspension| {
            suspension.reason == "unresolved_effect" && suspension.node.as_str().ends_with(segment)
        })
}

fn mismatched(measured: &mut serde_json::Map<String, Value>) {
    let branch = World::new();
    branch.legacy_branch_at_base();
    let other_sha = branch.run(&branch.issue_at("r1", b"the ticket"));
    let branch_refused = refused_at(&other_sha, publication::BRANCH_SEGMENT)
        && branch.counts()["pushes"] == json!(0)
        && branch.forge_pull_requests().is_empty();

    let number = World::new();
    number.legacy_pull_request();
    number.legacy_link(42, FIDDLE_ACCOUNT);
    let other_number = number.run(&number.issue_at("r1", b"the ticket"));
    let number_refused = refused_at(&other_number, publication::LINK_SEGMENT)
        && number.tracker.comments().is_empty()
        && number.forge_pull_requests().is_empty();

    let author = World::new();
    author.legacy_pull_request();
    author.legacy_link(41, STRANGER_ACCOUNT);
    let other_author = author.run(&author.issue_at("r1", b"the ticket"));
    let author_refused = refused_at(&other_author, publication::LINK_SEGMENT)
        && author.tracker.comments().is_empty()
        && author.forge_pull_requests().is_empty();

    let wording = World::new();
    wording.legacy_pull_request();
    wording.legacy_link_saying(&format!("{} (linked by hand)", link_text(REPO, 41)));
    let other_text = wording.run(&wording.issue_at("r1", b"the ticket"));
    let text_refused = refused_at(&other_text, publication::LINK_SEGMENT)
        && wording.tracker.comments().is_empty()
        && wording.forge_pull_requests().is_empty();

    let refused = measured
        .get("legacy_mismatch_refused")
        .is_some_and(|held| held == &json!(true))
        && branch_refused
        && number_refused
        && author_refused
        && text_refused;
    measured.insert("legacy_mismatch_refused".into(), json!(refused));
    measured.insert(
        "legacy_mismatches".into(),
        json!({
            "branch_other_sha": {"refused": branch_refused, "outcome": outcome(&other_sha), "stages": stages_of(&other_sha), "counts": branch.counts()},
            "link_other_number": {"refused": number_refused, "outcome": outcome(&other_number), "stages": stages_of(&other_number), "counts": number.counts()},
            "link_other_author": {"refused": author_refused, "outcome": outcome(&other_author), "stages": stages_of(&other_author), "counts": author.counts()},
            "link_other_text": {"refused": text_refused, "outcome": outcome(&other_text), "stages": stages_of(&other_text), "counts": wording.counts()},
        }),
    );
}

fn unpublishable_reuse(measured: &mut serde_json::Map<String, Value>) {
    let world = World::new();
    let facts = world.issue_at("r1", b"the ticket");
    let first = world.run(&facts);
    world.without_forge_origin();
    let second = world.run(&facts);
    let reused = second.as_ref().is_ok_and(|ran| {
        ran.suspended.is_none()
            && ran.effects.len() == STEPS.len()
            && ran.effects.iter().all(|stage| stage.reused)
    });
    let held = measured
        .get("revision_only_change_reuses")
        .is_some_and(|held| held == &json!(true))
        && first.is_ok()
        && reused;
    measured.insert("revision_only_change_reuses".into(), json!(held));
    measured.insert(
        "reused_without_origin".into(),
        json!({"first": outcome(&first), "second": outcome(&second), "reused": reused}),
    );
}

fn revised(measured: &mut serde_json::Map<String, Value>) {
    let world = World::new();
    let first = world.run(&world.issue_at("r1", b"the ticket"));
    let edits_first = world.editor.edits();
    let second = world.run(&world.issue_at("r2", b"the ticket"));
    let edits_revised = world.editor.edits();
    let third = world.run(&world.issue_at("r3", b"the ticket, changed"));
    let edits_changed = world.editor.edits();
    let reused = first.is_ok()
        && matches!(&second, Ok(ran) if ran.suspended.is_none())
        && edits_first == 1
        && edits_revised == 1
        && edits_changed == 2;
    measured.insert("revision_only_change_reuses".into(), json!(reused));
    measured.insert(
        "revision".into(),
        json!({
            "outcomes": [outcome(&first), outcome(&second), outcome(&third)],
            "edits": [edits_first, edits_revised, edits_changed],
        }),
    );
}

fn outcome(ran: &Result<Ran, EditError>) -> String {
    match ran {
        Ok(ran) => match &ran.suspended {
            None => "ran".to_string(),
            Some(suspension) => format!("suspended {}", suspension.reason),
        },
        Err(error) => format!("error: {error}"),
    }
}

fn candidate_of(ran: &Result<Ran, EditError>) -> Option<String> {
    ran.as_ref()
        .ok()?
        .outputs
        .iter()
        .find(|output| output.key.node.as_str() == "bump")?
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == ArtifactKind::Candidate)
        .map(|artifact| artifact.object.as_str().to_string())
}

fn publishing(check_workflow: Option<&str>) -> Publication {
    Publication {
        repo: REPO.to_string(),
        head_owner: OWNER.to_string(),
        branch: BRANCH.to_string(),
        base: BASE_BRANCH.to_string(),
        title: TITLE.to_string(),
        body: BODY.to_string(),
        draft: false,
        labels: vec![],
        extends: None,
        ticket: Some(TicketTarget {
            key: ISSUE.to_string(),
            updated: UPDATED.to_string(),
            reaching: REACHING.to_string(),
        }),
        check_workflow: check_workflow.map(str::to_string),
        check_reads: None,
    }
}

struct Publishing;

impl Publishes for Publishing {
    fn publication(_delivered: &Delivered<'_>) -> Result<Publication, String> {
        Ok(publishing(None))
    }
}

const WORKFLOW: &str = "verify.yml";

struct Checked;

impl Publishes for Checked {
    fn publication(_delivered: &Delivered<'_>) -> Result<Publication, String> {
        Ok(publishing(Some(WORKFLOW)))
    }
}

struct CheckedOnce;

impl Publishes for CheckedOnce {
    fn publication(_delivered: &Delivered<'_>) -> Result<Publication, String> {
        Ok(Publication {
            check_reads: Some(publication::CheckReads {
                attempts: 1,
                initial_ms: 0,
                max_ms: 0,
            }),
            ..publishing(Some(WORKFLOW))
        })
    }
}

const GONE_BRANCH: &str = "feature/gone";

struct GoneHead;

impl Publishes for GoneHead {
    fn publication(_delivered: &Delivered<'_>) -> Result<Publication, String> {
        Ok(Publication {
            repo: REPO.to_string(),
            head_owner: String::new(),
            branch: GONE_BRANCH.to_string(),
            base: BASE_BRANCH.to_string(),
            title: String::new(),
            body: String::new(),
            draft: false,
            labels: vec![],
            extends: Some("1111111111111111111111111111111111111111".to_string()),
            ticket: None,
            check_workflow: None,
            check_reads: None,
        })
    }
}

struct Bumping {
    edits: Mutex<usize>,
}

impl Bumping {
    fn edits(&self) -> usize {
        *self.edits.lock().unwrap()
    }
}

#[async_trait]
impl Editor for Bumping {
    async fn edit(&self, edit: &Edit<'_>) -> Result<Value, String> {
        *self.edits.lock().unwrap() += 1;
        edit.workspace
            .write(&WorkspacePath::parse(VERSION).unwrap(), BUMPED)
            .map_err(|error| error.to_string())?;
        Ok(json!({"terminal": "finished", "payload": {"bumped": BUMPED.trim()}}))
    }
}

struct Unreviewed;

#[async_trait]
impl SemanticReviewer for Unreviewed {
    async fn review(&self, _request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        Err(ReviewUnavailable(
            "no semantic review is declared for this edit".to_string(),
        ))
    }
}

struct Bump;

impl PureStep for Bump {
    type Input = String;
    type Output = Value;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![TICKET_FACT.to_string()],
            authority: vec![],
            resources: vec![],
            acceptance: "the version file names the bumped release".to_string(),
        }
    }

    fn producer(&self) -> Option<ProducerProfile> {
        Some(ProducerProfile {
            model: "model".into(),
            reasoning: "medium".into(),
            prompt: "bump".into(),
            tools: vec![],
            guides: vec![],
            context_policy: "bounded".into(),
            feedback: "final_gate".into(),
        })
    }

    fn run(&self, _input: String) -> Result<Value, StepFailure> {
        Err(StepFailure("an editor produces this step".to_string()))
    }
}

fn plan() -> Result<Plan<Value>, PlanError> {
    Ok(Plan::new(REQUIREMENT.to_string(), step("bump", Bump)?).erase())
}

fn descriptor() -> CapabilityDescriptor {
    let automatic = |effect: &'static str| fiddle_runtime::factory::registry::EffectAuthority {
        effect: EffectName::shipped(effect),
        minimum: HumanDecisionRequirement::Automatic,
    };
    CapabilityDescriptor {
        id: CapabilityId(CAPABILITY),
        revision: 1,
        input_schema: json!({}),
        output_schema: json!({}),
        requirements: ContractRequirements {
            facts: vec![TICKET_FACT.to_string()],
            authority: vec![
                automatic(ENSURE_BRANCH_PUBLISHED),
                automatic(ENSURE_PULL_REQUEST),
                automatic(ENSURE_CHECK_REQUESTED),
                automatic(JIRA_PULL_REQUEST_LINKED),
                automatic(JIRA_ISSUE_TRANSITIONED),
            ],
            resources: vec![],
            acceptance: "the bumped release is published and linked".to_string(),
        },
        compose: |_, _| Err(PlanError::WiringMismatch(CAPABILITY.to_string())),
    }
}

struct Allowed;

impl DeploymentPolicy for Allowed {
    fn rule_for(&self, _kind: &EffectName) -> DeploymentRule {
        DeploymentRule::Allow
    }
}

struct Untraced;

impl EffectTrace for Untraced {
    fn step(&self, _kind: &EffectName, _step: ExecutionStep) {}
}

struct WallClock;

impl Clock for WallClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            })
    }
}

struct World {
    _dir: tempfile::TempDir,
    remote: PathBuf,
    clone: PathBuf,
    scratch: PathBuf,
    stub: PathBuf,
    forge_clone: PathBuf,
    base: String,
    tracker: Tracker,
    editor: Bumping,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("record.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&remote)],
        );
        let seed = dir.path().join("seed");
        git(dir.path(), &["clone", "-q", path(&remote), path(&seed)]);
        std::fs::create_dir_all(seed.join(ORACLE_ROOT)).unwrap();
        std::fs::create_dir_all(seed.join("src")).unwrap();
        std::fs::write(
            seed.join(CHECK),
            format!("#!/bin/sh\ngrep -qx '3.20' {VERSION}\n"),
        )
        .unwrap();
        std::fs::write(seed.join(VERSION), "3.19\n").unwrap();
        git(&seed, &["add", CHECK, VERSION]);
        git(&seed, &["commit", "-q", "-m", "base"]);
        git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        let base = git(&seed, &["rev-parse", "HEAD"]);
        let stub = dir.path().join("gh-stub");
        std::fs::create_dir_all(stub.join("config")).unwrap();
        std::fs::create_dir_all(stub.join("script")).unwrap();
        let forge = stub.join("remote.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&forge)],
        );
        git(&seed, &["push", "-q", path(&forge), "HEAD:refs/heads/main"]);
        let hooks = forge.join("hooks");
        std::fs::write(
            hooks.join("pre-receive"),
            format!(
                "#!/bin/sh\ntest -e '{}' && exit 1\nexit 0\n",
                stub.join("refuse-push").display()
            ),
        )
        .unwrap();
        std::fs::write(
            hooks.join("post-receive"),
            format!(
                "#!/bin/sh\ncat >> '{}'\n",
                stub.join("pushes.log").display()
            ),
        )
        .unwrap();
        for hook in ["pre-receive", "post-receive"] {
            let status = Command::new("chmod")
                .args(["+x", path(&hooks.join(hook))])
                .status()
                .unwrap();
            assert!(status.success());
        }
        let forge_clone = dir.path().join("forge-clone");
        git(
            dir.path(),
            &["clone", "-q", path(&forge), path(&forge_clone)],
        );
        std::fs::remove_dir_all(&seed).unwrap();
        let clone = dir.path().join("clone");
        git(dir.path(), &["clone", "-q", path(&remote), path(&clone)]);
        let scratch = dir.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        World {
            _dir: dir,
            remote,
            clone,
            scratch,
            stub,
            forge_clone,
            base,
            tracker: Tracker::start(),
            editor: Bumping {
                edits: Mutex::new(0),
            },
        }
    }

    fn issue_at(&self, revision: &str, content: &[u8]) -> Vec<FactBinding> {
        vec![FactBinding::observe(TICKET_FACT, revision, content).unwrap()]
    }

    fn fails(&self, segment: &str, failing: bool) {
        let marker = self.stub.join("refuse-push");
        let script = self
            .stub
            .join("script")
            .join(format!("POST_repos_{}_pulls", REPO.replace('/', "_")));
        match segment {
            publication::BRANCH_SEGMENT => match failing {
                true => std::fs::write(&marker, "refused").unwrap(),
                false => std::fs::remove_file(&marker).unwrap(),
            },
            publication::PULL_REQUEST_SEGMENT => match failing {
                true => std::fs::write(&script, "403 1 normal").unwrap(),
                false => std::fs::remove_file(&script).unwrap(),
            },
            publication::LINK_SEGMENT => self.tracker.refuses_comments(failing),
            _ => self.tracker.refuses_transitions(failing),
        }
    }

    fn context(&self) -> EffectContext {
        EffectContext {
            gh: Some(GhCli::new(
                PathBuf::from(env!("CARGO_BIN_EXE_gh_stub")),
                vec!["--stub-dir".to_string(), self.stub.display().to_string()],
                "ghp_never_reaches_a_network".to_string(),
                "FIDDLE_GITHUB_TOKEN",
                self.stub.join("config"),
                PATIENT,
            )),
            git: Some(GitCli::new(
                PathBuf::from("git"),
                String::new(),
                "",
                PATIENT,
            )),
            jira: Some(JiraHttp::new(&self.tracker.base_url(), "user", "token", PATIENT).unwrap()),
            work: self.forge_clone.clone(),
            cancel: CancellationToken::new(),
        }
    }

    fn run(&self, facts: &[FactBinding]) -> Result<Ran, EditError> {
        self.run_tail(facts, &publication::tail::<Publishing>())
    }

    fn run_tail(&self, facts: &[FactBinding], steps: &[TailStep<'_>]) -> Result<Ran, EditError> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(self.running(facts, steps))
    }

    async fn running(
        &self,
        facts: &[FactBinding],
        steps: &[TailStep<'_>],
    ) -> Result<Ran, EditError> {
        let cancel = CancellationToken::new();
        let authority = RecordAuthority::open(
            &self.clone,
            path(&self.remote),
            NAMESPACE,
            work_key(),
            GitCli::new(PathBuf::from("git"), String::new(), "", PATIENT),
            &cancel,
        )
        .await
        .map_err(runner::RunError::from)?;
        let scope = RecordScope {
            capability: CapabilityId(CAPABILITY),
            project: PROJECT,
            invocation_ref: INVOCATION,
            deployment: &Allowed,
            cancel: &cancel,
        };
        let oracle = Oracle {
            base: ObjectId::parse(&self.base).unwrap(),
            root: WorkspacePath::parse(ORACLE_ROOT).unwrap(),
        };
        let validator = Validator {
            checks: vec![Check {
                program: "sh".to_string(),
                args: vec![CHECK.to_string()],
                success: Success::ExitZero,
            }],
            review: SemanticReview::NotDeclared,
        };
        let gate = validator.digest().unwrap();
        let chosen = AgentProfile::current(gate);
        let profile = Profiles::register(
            &Approval {
                tools: vec![],
                sensors: vec![],
                acceptance: gate,
                repairs: 0,
            },
            chosen.clone(),
            vec![],
        )
        .unwrap()
        .select(&chosen.id)
        .unwrap();
        let host = TrustedHost::new(&self.scratch, PATIENT, cancel.clone());
        let input = json!(REQUIREMENT);
        let descriptor = descriptor();
        let context = self.context();
        runner::run_edited(
            &authority,
            &scope,
            &self.clone,
            Work {
                descriptor: &descriptor,
                plan: plan().map_err(runner::RunError::Step)?,
                input: &input,
                request: RequestKey::derive(&work_key(), REQUIREMENT, &[], &[]).unwrap(),
                facts,
                acceptance: Some(Acceptance {
                    subject: None,
                    oracle: &oracle,
                    validator: &validator,
                    worker: &host,
                    reviewer: &Unreviewed,
                    profile: &profile,
                    developer: None,
                }),
                tail: Some(Tail {
                    context: &context,
                    trace: &Untraced,
                    steps,
                    rejected: &[],
                    no_change: &[],
                    needs_input: &[],
                    admission: Admission {
                        clock: Arc::new(WallClock),
                        owner: "publication-test",
                        term_ms: TERM_MS,
                    },
                    gate: None,
                }),
                budget: None,
                context: None,
                resources: Pools::default(),
            },
            Editing {
                editor: &self.editor,
                scratch: &self.scratch,
                bounds: HarvestBounds {
                    file_bytes: NonZeroU64::new(1024 * 1024).unwrap(),
                    total_bytes: NonZeroU64::new(8 * 1024 * 1024).unwrap(),
                },
            },
        )
        .await
    }

    fn record(&self) -> Value {
        let reference = format!("refs/fiddle/records/{NAMESPACE}/{}", work_key().as_str());
        let shown = Command::new("git")
            .current_dir(&self.remote)
            .args(["show", &format!("{reference}:record.json")])
            .output()
            .unwrap();
        serde_json::from_slice(&shown.stdout).unwrap_or(Value::Null)
    }

    fn claims(&self) -> Vec<Value> {
        self.record()["claims"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn candidate_in_record(&self) -> Option<String> {
        self.record()["outputs"]
            .as_array()?
            .iter()
            .filter(|output| output["key"]["node"] == json!("bump"))
            .flat_map(|output| output["artifacts"].as_array().cloned().unwrap_or_default())
            .find(|artifact| artifact["kind"] == json!("candidate"))
            .and_then(|artifact| artifact["object"].as_str().map(str::to_string))
    }

    fn forge_branch(&self) -> Option<String> {
        self.forge_ref(BRANCH)
    }

    fn forge_ref(&self, branch: &str) -> Option<String> {
        let out = Command::new("git")
            .current_dir(self.stub.join("remote.git"))
            .args([
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/{branch}"),
            ])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn dispatches(&self) -> usize {
        self.landed()
            .iter()
            .filter(|landed| {
                landed["key"]
                    .as_str()
                    .is_some_and(|key| key.starts_with("POST") && key.contains("dispatches"))
            })
            .count()
    }

    fn landed(&self) -> Vec<Value> {
        std::fs::read_to_string(self.stub.join("world"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn forge_pull_requests(&self) -> Vec<u64> {
        let created = self
            .landed()
            .iter()
            .filter(|landed| {
                landed["key"]
                    .as_str()
                    .is_some_and(|key| key.starts_with("POST") && key.ends_with("_pulls"))
            })
            .count();
        (0..created).map(|at| 7 + at as u64).collect()
    }

    fn counts(&self) -> Value {
        let pushes = std::fs::read_to_string(self.stub.join("pushes.log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.ends_with(&format!("refs/heads/{BRANCH}")))
            .count();
        json!({
            "edits": self.editor.edits(),
            "pushes": pushes,
            "pull_requests": self.forge_pull_requests().len(),
            "links": self.tracker.comments().len(),
            "transitions": self.tracker.transitions(),
        })
    }

    fn legacy_published(&self, candidate: &str, body: &str) {
        let pushed = Command::new("git")
            .current_dir(&self.clone)
            .args([
                "push",
                "-q",
                path(&self.stub.join("remote.git")),
                &format!("{candidate}:refs/heads/{BRANCH}"),
            ])
            .status()
            .unwrap();
        assert!(pushed.success(), "the legacy branch is pushed");
        std::fs::write(self.stub.join("pushes.log"), "").unwrap();
        std::fs::write(
            self.stub.join("pulls_seed"),
            json!([{
                "number": 41,
                "head": format!("{OWNER}:{BRANCH}"),
                "base": BASE_BRANCH,
                "title": TITLE,
                "body": body,
                "state": "open",
            }])
            .to_string(),
        )
        .unwrap();
        let updated = canonical_revision(UPDATED).unwrap();
        let marker = marker_for(&effect_id(
            PROJECT,
            INVOCATION,
            JIRA_PULL_REQUEST_LINKED,
            &format!("{ISSUE}@{updated}"),
        ));
        self.tracker
            .holds_a_legacy_link(&link_text(REPO, 41), &marker, FIDDLE_ACCOUNT);
        self.tracker.moves_to(REACHING);
    }

    fn legacy_pull_request(&self) {
        std::fs::write(
            self.stub.join("pulls_seed"),
            json!([{
                "number": 41,
                "head": format!("{OWNER}:{BRANCH}"),
                "base": BASE_BRANCH,
                "title": TITLE,
                "body": BODY,
                "state": "open",
            }])
            .to_string(),
        )
        .unwrap();
    }

    fn legacy_link(&self, number: u64, author: &str) {
        self.tracker
            .holds_a_legacy_link(&link_text(REPO, number), &link_marker(), author);
    }

    fn legacy_link_saying(&self, text: &str) {
        self.tracker
            .holds_a_legacy_link(text, &link_marker(), FIDDLE_ACCOUNT);
    }

    fn legacy_branch_at_base(&self) {
        git(
            &self.stub.join("remote.git"),
            &["update-ref", &format!("refs/heads/{BRANCH}"), &self.base],
        );
    }

    fn without_forge_origin(&self) {
        git(&self.forge_clone, &["remote", "remove", "origin"]);
    }
}

#[derive(Default)]
struct Held {
    lines: Vec<String>,
    posted: Vec<String>,
    legacy: Vec<(String, String)>,
    status: String,
    transitions: usize,
    comments_refused: bool,
    transitions_refused: bool,
}

struct Tracker {
    port: u16,
    state: Arc<Mutex<Held>>,
}

impl Tracker {
    fn start() -> Tracker {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(Held {
            status: READY.to_string(),
            ..Held::default()
        }));
        let serving = Arc::clone(&state);
        std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                let _ = answer(stream, &serving);
            }
        });
        Tracker { port, state }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn comments(&self) -> Vec<String> {
        self.held().posted.clone()
    }

    fn transitions(&self) -> usize {
        self.held().transitions
    }

    fn status(&self) -> String {
        self.held().status.clone()
    }

    fn refuses_comments(&self, refused: bool) {
        self.held().comments_refused = refused;
    }

    fn refuses_transitions(&self, refused: bool) {
        self.held().transitions_refused = refused;
    }

    fn holds_a_legacy_link(&self, text: &str, marker: &str, author: &str) {
        self.held().legacy.push((
            author.to_string(),
            json!({"body": {"type": "doc", "version": 1, "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": text}]},
                {"type": "paragraph", "content": [{"type": "text", "text": marker}]},
            ]}})
            .to_string(),
        ));
    }

    fn moves_to(&self, status: &str) {
        self.held().status = status.to_string();
    }
}

fn answer(mut stream: std::net::TcpStream, state: &Arc<Mutex<Held>>) -> std::io::Result<()> {
    use std::io::{Read, Write};
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    let boundary = loop {
        if let Some(at) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        request.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&request[..boundary]).into_owned();
    let length: usize = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap_or(0);
    while request.len() < boundary + length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..read]);
    }
    let sent = String::from_utf8_lossy(&request[boundary..]).into_owned();
    let line = head.lines().next().unwrap_or_default().to_string();
    let (status, body) = {
        let mut held = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        held.lines.push(line.clone());
        routed(&line, &sent, &mut held)
    };
    stream.write_all(
        format!(
            "HTTP/1.1 {status} Answered\r\ncontent-type: application/json\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )?;
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

fn status_named(name: &str) -> Value {
    match name {
        READY => {
            json!({"id": "10002", "name": name, "statusCategory": {"id": "2", "key": "new", "name": "To Do"}})
        }
        _ => {
            json!({"id": "10004", "name": name, "statusCategory": {"id": "4", "key": "indeterminate", "name": "In Progress"}})
        }
    }
}

fn routed(line: &str, sent: &str, held: &mut Held) -> (u16, String) {
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return (400, "{}".to_string());
    };
    let path = target.split('?').next().unwrap_or(target);
    let issue = format!("/rest/api/3/issue/{ISSUE}");
    let comment = format!("{issue}/comment");
    let transitions = format!("{issue}/transitions");
    let refused =
        json!({"errorMessages": ["this caller may not write here"], "errors": {}}).to_string();
    match (method, path) {
        ("GET", "/rest/api/3/myself") => (200, json!({"accountId": FIDDLE_ACCOUNT}).to_string()),
        ("GET", path) if path == issue => {
            let listed: Vec<Value> = held
                .legacy
                .iter()
                .cloned()
                .chain(
                    held.posted
                        .iter()
                        .map(|sent| (FIDDLE_ACCOUNT.to_string(), sent.clone())),
                )
                .enumerate()
                .map(|(at, (author, sent))| {
                    json!({
                        "id": format!("40{:03}", at + 1),
                        "author": {"accountId": author, "displayName": "someone"},
                        "body": serde_json::from_str::<Value>(&sent)
                            .ok()
                            .and_then(|sent| sent.get("body").cloned())
                            .unwrap_or(Value::Null),
                    })
                })
                .collect();
            (
                200,
                json!({"id": "10000", "key": ISSUE, "fields": {
                    "updated": UPDATED,
                    "status": status_named(&held.status),
                    "comment": {"comments": listed, "total": listed.len(), "maxResults": listed.len(), "startAt": 0},
                }})
                .to_string(),
            )
        }
        ("POST", path) if path == comment => match held.comments_refused {
            true => (403, refused),
            false => {
                held.posted.push(sent.to_string());
                (
                    201,
                    json!({"id": format!("40{:03}", held.legacy.len() + held.posted.len())})
                        .to_string(),
                )
            }
        },
        ("GET", path) if path == transitions => (
            200,
            json!({"transitions": [{"id": "31", "name": "Move", "to": status_named(REACHING)}]})
                .to_string(),
        ),
        ("POST", path) if path == transitions => match held.transitions_refused {
            true => (403, refused),
            false => {
                held.transitions += 1;
                held.status = REACHING.to_string();
                (204, String::new())
            }
        },
        _ => (404, json!({"errorMessages": ["unrouted"]}).to_string()),
    }
}

fn link_marker() -> String {
    let updated = canonical_revision(UPDATED).unwrap();
    marker_for(&effect_id(
        PROJECT,
        INVOCATION,
        JIRA_PULL_REQUEST_LINKED,
        &format!("{ISSUE}@{updated}"),
    ))
}

fn work_key() -> WorkKey {
    WorkKey::derive(PROJECT, &INVOCATION.parse::<InvocationRef>().unwrap()).unwrap()
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@invalid")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}
