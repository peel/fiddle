use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use fiddle_runtime::core::decision::{
    decision_request_id, DecisionBinding, InterpretedHumanDecision,
};
use fiddle_runtime::core::{
    effect_id, payload_hash, CapabilityId, DeploymentRule, Digest, EffectName, GenerationId,
    HumanDecisionRequirement, InvocationRef, RequestKey, WorkKey,
};
use fiddle_runtime::effect::{
    install, DeploymentPolicy, DynEffect, EffectContext, EffectDescriptor, EffectError,
    EffectTrace, ExecutionStep, Executor, ResolvedDecision, StepParams,
};
use fiddle_runtime::factory::artifact::ArtifactKind;
use fiddle_runtime::factory::claim::{ClaimPhase, Delivery, Inspection};
use fiddle_runtime::factory::effect_delivery::{
    Barrier, ByClaim, DeliveryError, Fault, Grant, GrantView,
};
use fiddle_runtime::factory::lease::Clock;
use fiddle_runtime::factory::legacy::{
    Changed, DestinationFacts, Held, Legacy, LegacyIdentity, Part, ReferenceRefused, Refusal,
    ShortRef,
};
use fiddle_runtime::factory::plan::{step, Plan, PureStep, StepFailure};
use fiddle_runtime::factory::record::{ClaimEntry, LeaseEntry, WorkRecord, RECORD_SCHEMA};
use fiddle_runtime::factory::record_authority::{RecordAuthority, RecordScope};
use fiddle_runtime::factory::registry::{
    CapabilityDescriptor, ContractRequirements, EffectAuthority,
};
use fiddle_runtime::factory::runner::{
    self, Admission, BuildClaimed, ClaimedDestination, Delivered, DeliveryClass, Ran, RunError,
    Tail, TailEffect, TailStep, Work,
};
use fiddle_runtime::factory::scheduler::Pools;
use fiddle_runtime::git::GitCli;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const NAMESPACE: &str = "fiddle/meta";
const PROJECT: &str = "fiddle";
const CAPABILITY: &str = "fixture.legacy";
const PULL: &str = "fixture.legacy_pull_request";
const SEGMENT: &str = "pull-request";
const ANSWER: &str = "the answer the legacy route published";
const OLDER_ANSWER: &str = "an older answer";
const BASE: &str = "main";
const SUSPENDED: &str = "suspended:unresolved_effect";
const FAILED: &str = "failed:legacy";
const PATIENT: Duration = Duration::from_secs(60);
const LEASE_TERM_MS: u64 = 60_000;
const CLAIM_ID: &str = "delivery.claim";
const PAYLOAD_DIGEST: &str = "delivery.payload";

const INSTALLED: &[EffectDescriptor] = &[EffectDescriptor {
    name: PULL,
    minimum: HumanDecisionRequirement::Automatic,
    construct: unshipped,
}];

#[test]
fn adopt_verified_legacy_outputs_without_duplicating_effects() {
    let measured =
        exercise(json!({"legacy_cases":["exact","ambiguous","payload-mismatch","stale-approval"]}));
    assert_eq!(measured["exact_adopted_without_write"], json!(true));
    assert_eq!(measured["ambiguous_refused"], json!(true));
    assert_eq!(measured["mismatched_not_adopted"], json!(true));
    assert_eq!(
        measured["old_approval_does_not_authorize_changed_v1"],
        json!(true)
    );
    assert_eq!(measured["duplicate_effects"], json!(0));
}

#[test]
fn write_once_where_no_legacy_result_exists_and_carry_only_an_unchanged_legacy_approval() {
    let measured = exercise(
        json!({"legacy_cases":["absent","unchanged-approval","postcondition-unmet","changed-payload-approval","claimed-before","foreign-identity","foreign-approval","unreadable-destination","resource-mismatch","foreign-identity-empty"]}),
    );
    assert_eq!(measured["absent_written_once"], json!(true));
    assert_eq!(measured["unchanged_approval_written_once"], json!(true));
    assert_eq!(measured["postcondition_unmet_not_adopted"], json!(true));
    assert_eq!(
        measured["changed_payload_approval_not_carried"],
        json!(true)
    );
    assert_eq!(
        measured["a_held_claim_is_settled_by_its_claim"],
        json!(true)
    );
    assert_eq!(measured["foreign_legacy_identity_not_adopted"], json!(true));
    assert_eq!(
        measured["approval_of_another_effect_not_carried"],
        json!(true)
    );
    assert_eq!(measured["unreadable_destination_not_written"], json!(true));
    assert_eq!(measured["resource_mismatch_not_adopted"], json!(true));
    assert_eq!(
        measured["foreign_identity_never_adopts_or_writes"],
        json!(true)
    );
    assert_eq!(measured["duplicate_effects"], json!(0));
}

#[test]
fn a_destination_reference_refuses_a_url_or_credentials() {
    let parsed = |text: &str| ShortRef::parse(text).map(|reference| reference.as_str().to_string());
    assert_eq!(
        [
            parsed("pull/7"),
            parsed("https://forge.example/o/r/pull/7"),
            parsed("git://forge.example/o/r"),
            parsed("token@forge.example"),
            parsed("pull/7@other"),
            parsed("pull 7"),
            parsed("pull/7\n"),
            parsed(""),
        ],
        [
            Ok("pull/7".to_string()),
            Err(ReferenceRefused::Holds("a URL scheme")),
            Err(ReferenceRefused::Holds("a URL scheme")),
            Err(ReferenceRefused::Holds("an `@`")),
            Err(ReferenceRefused::Holds("an `@`")),
            Err(ReferenceRefused::Holds("whitespace")),
            Err(ReferenceRefused::Holds("whitespace")),
            Err(ReferenceRefused::Empty),
        ]
    );
    let shown = ShortRef::parse("https://user:secret@forge.example/pull/7")
        .unwrap_err()
        .to_string();
    assert!(
        !shown.contains("secret") && !shown.contains("forge.example"),
        "{shown}"
    );
}

fn exercise(input: Value) -> Value {
    registered();
    let cases: Vec<String> = input["legacy_cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| case.as_str().unwrap().to_string())
        .collect();
    let mut measured = serde_json::Map::new();
    let mut duplicates = 0;
    for case in &cases {
        let world = World::new();
        let observed = world.case(case);
        duplicates += observed.duplicates;
        let (field, value) = match case.as_str() {
            "exact" => (
                "exact_adopted_without_write",
                observed.adopted_without_write(),
            ),
            "ambiguous" => (
                "ambiguous_refused",
                observed.refused_without_write(SUSPENDED, "ambiguous", &[]),
            ),
            "payload-mismatch" => (
                "mismatched_not_adopted",
                observed.refused_without_write(SUSPENDED, "mismatched", &[Part::Payload]),
            ),
            "resource-mismatch" => (
                "resource_mismatch_not_adopted",
                observed.refused_without_write(SUSPENDED, "mismatched", &[Part::Resource]),
            ),
            "postcondition-unmet" => (
                "postcondition_unmet_not_adopted",
                observed.refused_without_write(SUSPENDED, "mismatched", &[Part::Postcondition]),
            ),
            "stale-approval" => (
                "old_approval_does_not_authorize_changed_v1",
                observed.awaiting_without_write(&[Changed::Head]),
            ),
            "changed-payload-approval" => (
                "changed_payload_approval_not_carried",
                observed.awaiting_without_write(&[Changed::Payload]),
            ),
            "claimed-before" => (
                "a_held_claim_is_settled_by_its_claim",
                observed.left_to_its_claim(),
            ),
            "foreign-identity" => (
                "foreign_legacy_identity_not_adopted",
                observed.refused_without_write(FAILED, "foreign", &[]),
            ),
            "foreign-identity-empty" => (
                "foreign_identity_never_adopts_or_writes",
                observed.refused_without_write(FAILED, "foreign", &[]),
            ),
            "foreign-approval" => (
                "approval_of_another_effect_not_carried",
                observed.awaiting_without_write(&[Changed::Effect]),
            ),
            "unreadable-destination" => (
                "unreadable_destination_not_written",
                observed.unread_without_write(),
            ),
            "absent" => ("absent_written_once", observed.written_once()),
            "unchanged-approval" => ("unchanged_approval_written_once", observed.written_once()),
            other => panic!("no legacy case is named {other}"),
        };
        measured.insert(field.to_string(), json!(value));
        measured.insert(case.clone(), observed.view);
    }
    measured.insert("duplicate_effects".to_string(), json!(duplicates));
    Value::Object(measured)
}

struct Observed {
    view: Value,
    duplicates: usize,
}

impl Observed {
    fn writes(&self) -> u64 {
        self.view["observed_writes"].as_u64().unwrap()
    }

    fn adopted_without_write(&self) -> bool {
        self.writes() == 0
            && self.view["runs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|run| run["outcome"] == json!("ran"))
            && self.view["runs"][0]["dispatched"] == json!(false)
            && self.view["runs"][1]["reused"] == json!(true)
            && self.view["adopted"]["effect_id"] == self.view["legacy_effect_id"]
            && self.view["adopted"]["legacy"] == self.view["legacy_identity"]
            && self.view["adopted"]["reference"] == self.view["legacy_reference"]
            && self.view["adopted"]["payload"] == self.view["payload_hash"]
    }

    fn refused_without_write(&self, outcome: &str, refusal: &str, parts: &[Part]) -> bool {
        let legacy = json!(format!(
            "legacy:{}",
            self.view["legacy_effect_id"].as_str().unwrap()
        ));
        self.writes() == 0
            && self.view["runs"].as_array().unwrap().iter().all(|run| {
                let Some(inspection) = run["inspection"].as_array() else {
                    return false;
                };
                run["outcome"] == json!(outcome)
                    && run["refusal"] == json!(refusal)
                    && run["parts"] == json!(parts)
                    && run["claim"].is_null()
                    && inspection.contains(&legacy)
                    && self.view["held_lines"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|line| inspection.contains(line))
            })
            && self.view["adopted"].is_null()
            && self.view["claims"] == json!(0)
    }

    fn awaiting_without_write(&self, changed: &[Changed]) -> bool {
        self.writes() == 0
            && self.view["runs"].as_array().unwrap().iter().all(|run| {
                run["outcome"] == json!("awaiting_decision") && run["changed"] == json!(changed)
            })
            && self.view["claims"] == json!(0)
    }

    fn unread_without_write(&self) -> bool {
        self.writes() == 0
            && self.view["runs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|run| run["outcome"] == json!("destination:unreadable"))
            && self.view["adopted"].is_null()
            && self.view["claims"] == json!(0)
    }

    fn left_to_its_claim(&self) -> bool {
        let claim = format!("claim:{}", self.view["claim_id"].as_str().unwrap());
        self.writes() == 0
            && self.view["runs"].as_array().unwrap().iter().all(|run| {
                run["outcome"] == json!("suspended:unresolved_effect")
                    && run["inspection"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(claim))
            })
            && self.view["adopted"].is_null()
    }

    fn written_once(&self) -> bool {
        self.writes() == 1
            && self.view["runs"][0]["outcome"] == json!("ran")
            && self.view["runs"][0]["dispatched"] == json!(true)
            && self.view["runs"][1]["outcome"] == json!("ran")
            && self.view["runs"][1]["reused"] == json!(true)
            && self.view["adopted"].is_null()
    }
}

struct Case {
    invocation: &'static str,
    branch: &'static str,
    issue: &'static str,
    legacy: Vec<Published>,
    legacy_invocation: &'static str,
    observed_head: Head,
    approval: Option<Approved>,
    gated: bool,
    claimed: bool,
    unreadable: bool,
}

struct Published {
    base: &'static str,
    payload: Payload,
    checked: bool,
    linked: bool,
}

#[derive(Clone, Copy)]
enum Payload {
    Current,
    Older,
}

#[derive(Clone, Copy)]
enum Head {
    Legacy,
    Moved,
}

struct Approved {
    invocation: &'static str,
    payload: Payload,
    head: Head,
}

fn exact() -> Published {
    Published {
        base: BASE,
        payload: Payload::Current,
        checked: true,
        linked: true,
    }
}

fn plan_of(name: &str) -> Case {
    let (invocation, branch, issue) = match name {
        "exact" => ("jira:ISP-901", "fiddle/exact", "ISP-901"),
        "ambiguous" => ("jira:ISP-902", "fiddle/ambiguous", "ISP-902"),
        "payload-mismatch" => ("jira:ISP-903", "fiddle/mismatch", "ISP-903"),
        "postcondition-unmet" => ("jira:ISP-904", "fiddle/unchecked", "ISP-904"),
        "stale-approval" => ("jira:ISP-905", "fiddle/stale", "ISP-905"),
        "absent" => ("jira:ISP-906", "fiddle/absent", "ISP-906"),
        "unchanged-approval" => ("jira:ISP-907", "fiddle/unchanged", "ISP-907"),
        "changed-payload-approval" => ("jira:ISP-908", "fiddle/changed", "ISP-908"),
        "claimed-before" => ("jira:ISP-909", "fiddle/claimed", "ISP-909"),
        "foreign-identity" => ("jira:ISP-910", "fiddle/foreign", "ISP-910"),
        "foreign-approval" => ("jira:ISP-911", "fiddle/elsewhere", "ISP-911"),
        "unreadable-destination" => ("jira:ISP-912", "fiddle/unreadable", "ISP-912"),
        "resource-mismatch" => ("jira:ISP-913", "fiddle/retargeted", "ISP-913"),
        "foreign-identity-empty" => ("jira:ISP-914", "fiddle/foreign-empty", "ISP-914"),
        other => panic!("no legacy case is named {other}"),
    };
    let base = Case {
        invocation,
        branch,
        issue,
        legacy: vec![],
        legacy_invocation: invocation,
        observed_head: Head::Legacy,
        approval: None,
        gated: false,
        claimed: false,
        unreadable: false,
    };
    let approved = |invocation, payload, head| {
        Some(Approved {
            invocation,
            payload,
            head,
        })
    };
    match name {
        "exact" => Case {
            legacy: vec![exact()],
            ..base
        },
        "ambiguous" => Case {
            legacy: vec![exact(), exact()],
            ..base
        },
        "payload-mismatch" => Case {
            legacy: vec![Published {
                payload: Payload::Older,
                ..exact()
            }],
            ..base
        },
        "postcondition-unmet" => Case {
            legacy: vec![Published {
                checked: false,
                ..exact()
            }],
            ..base
        },
        "stale-approval" => Case {
            observed_head: Head::Moved,
            approval: approved(invocation, Payload::Current, Head::Legacy),
            gated: true,
            ..base
        },
        "unchanged-approval" => Case {
            approval: approved(invocation, Payload::Current, Head::Legacy),
            gated: true,
            ..base
        },
        "changed-payload-approval" => Case {
            approval: approved(invocation, Payload::Older, Head::Legacy),
            gated: true,
            ..base
        },
        "foreign-approval" => Case {
            approval: approved("jira:ISP-999", Payload::Current, Head::Legacy),
            gated: true,
            ..base
        },
        "claimed-before" => Case {
            legacy: vec![exact()],
            claimed: true,
            ..base
        },
        "foreign-identity" => Case {
            legacy: vec![exact()],
            legacy_invocation: "jira:ISP-999",
            ..base
        },
        "resource-mismatch" => Case {
            legacy: vec![Published {
                base: "release",
                ..exact()
            }],
            ..base
        },
        "foreign-identity-empty" => Case {
            legacy_invocation: "jira:ISP-999",
            ..base
        },
        "unreadable-destination" => Case {
            legacy: vec![exact()],
            unreadable: true,
            ..base
        },
        _ => base,
    }
}

struct World {
    dir: tempfile::TempDir,
    records: PathBuf,
    forge: Forge,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let records = dir.path().join("records.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", path(&records)],
        );
        let seed = dir.path().join("records-seed");
        git(dir.path(), &["clone", "-q", path(&records), path(&seed)]);
        std::fs::write(seed.join("README"), "records\n").unwrap();
        git(&seed, &["add", "README"]);
        git(&seed, &["commit", "-q", "-m", "records"]);
        git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        let forge = Forge::new(&dir.path().join("forge"));
        World {
            dir,
            records,
            forge,
        }
    }

    fn case(&self, name: &str) -> Observed {
        let case = plan_of(name);
        let legacy_head = self.forge.commit(case.branch, "legacy head");
        let moved_head = self.forge.commit(case.branch, "moved head");
        let head_of = |head: Head| match head {
            Head::Legacy => legacy_head.clone(),
            Head::Moved => moved_head.clone(),
        };
        let payload_of = |payload: Payload| {
            canonical(
                case.issue,
                match payload {
                    Payload::Current => ANSWER,
                    Payload::Older => OLDER_ANSWER,
                },
            )
        };
        let resource = format!("pull:{}->{BASE}", case.branch);
        let kind = EffectName::shipped(PULL);
        let identity = LegacyIdentity {
            project: PROJECT.to_string(),
            invocation_ref: case.legacy_invocation.to_string(),
            effect: kind.clone(),
            target: resource.clone(),
        };
        let legacy_effect = effect_id(PROJECT, case.legacy_invocation, PULL, &resource);
        let observed_effect = effect_id(PROJECT, case.invocation, PULL, &resource);
        let mut legacy_reference = Value::Null;
        let mut held_lines = Vec::new();
        if !case.legacy.is_empty() {
            self.forge.publish_branch(case.branch, &legacy_head);
        }
        for published in &case.legacy {
            let payload = payload_of(published.payload);
            let number = self
                .forge
                .open_pull(case.branch, published.base, &legacy_head, &payload);
            held_lines.push(json!(format!(
                "held:pull/{number}@{}",
                payload_hash(&payload).0
            )));
            if published.checked {
                self.forge.request_check(&legacy_head);
            }
            if published.linked {
                self.forge.link(case.issue, number);
            }
            legacy_reference = json!(format!("pull/{number}"));
        }
        let approval = case.approval.as_ref().map(|approved| {
            let answered = effect_id(PROJECT, approved.invocation, PULL, &resource);
            ResolvedDecision::approved(
                DecisionBinding {
                    request: decision_request_id(PROJECT, approved.invocation, &answered),
                    effect: answered.clone(),
                    payload: payload_hash(&payload_of(approved.payload)),
                    head_sha: head_of(approved.head),
                },
                &InterpretedHumanDecision::Approve,
            )
            .unwrap()
        });
        let opener = Arc::new(Opening {
            forge: self.forge.clone(),
            branch: case.branch,
            issue: case.issue,
            head: head_of(case.observed_head),
            identity,
            approval,
            unreadable: case.unreadable,
        });
        let generation = GenerationId::of(
            &RequestKey::derive(&work_key(case.invocation), ANSWER, &[], &[]).unwrap(),
        );
        let claim_id =
            Digest::of_fields(CLAIM_ID, &[observed_effect.0.as_bytes(), &generation.0 .0]);
        if case.claimed {
            self.claim_in_hand(&case, claim_id, &payload_of(Payload::Current), &resource);
        }
        let pulls_before = self.forge.pulls_on(case.branch).len();
        let writes_before = self.forge.writes();
        let runs: Vec<Value> = (0..2)
            .map(|attempt| self.run(&case, &opener, attempt))
            .collect();
        let observed_writes = self.forge.writes() - writes_before;
        let pulls_after = self.forge.pulls_on(case.branch).len();
        let duplicates = match pulls_before {
            0 => pulls_after.saturating_sub(1),
            _ => pulls_after - pulls_before,
        };
        let record = self.record(case.invocation);
        let adopted = record
            .as_ref()
            .and_then(|record| self.evidence_of(record))
            .map(|evidence| evidence["adopted"].clone())
            .unwrap_or(Value::Null);
        let claims = record.as_ref().map_or(0, |record| record.claims.len());
        Observed {
            view: json!({
                "runs": runs,
                "observed_writes": observed_writes,
                "pulls_before": pulls_before,
                "pulls_after": pulls_after,
                "adopted": adopted,
                "claims": claims,
                "legacy_effect_id": legacy_effect.0,
                "claim_id": claim_id.to_string(),
                "legacy_identity": {
                    "project": PROJECT,
                    "invocation_ref": case.legacy_invocation,
                    "effect": PULL,
                    "target": resource,
                },
                "legacy_reference": legacy_reference,
                "held_lines": held_lines,
                "payload_hash": payload_hash(&payload_of(Payload::Current)).0,
            }),
            duplicates,
        }
    }

    fn run(&self, case: &Case, opener: &Arc<Opening>, attempt: u64) -> Value {
        let clone = self
            .dir
            .path()
            .join(format!("{}-attempt-{attempt}", case.issue));
        git(
            self.dir.path(),
            &["clone", "-q", path(&self.records), path(&clone)],
        );
        let cancel = CancellationToken::new();
        let authority = block(RecordAuthority::open(
            &clone,
            path(&self.records),
            NAMESPACE,
            work_key(case.invocation),
            record_git(),
            &cancel,
        ))
        .unwrap();
        let policy = Policy { gated: case.gated };
        let scope = RecordScope {
            capability: CapabilityId(CAPABILITY),
            project: PROJECT,
            invocation_ref: case.invocation,
            deployment: &policy,
            cancel: &cancel,
        };
        let context = EffectContext {
            gh: None,
            git: None,
            jira: None,
            work: clone.clone(),
            cancel: cancel.clone(),
        };
        let build = building(opener);
        let steps = [TailStep {
            segment: SEGMENT,
            kind: EffectName::shipped(PULL),
            delivery: DeliveryClass::Claimed,
            effect: TailEffect::Claimed(build.as_ref()),
        }];
        let descriptor = descriptor();
        let input = json!({"text": ANSWER});
        let ran = block(runner::run(
            &authority,
            &scope,
            &clone,
            Work {
                descriptor: &descriptor,
                plan: Plan::new(
                    Brief {
                        text: ANSWER.to_string(),
                    },
                    step("answer", Echo).unwrap(),
                )
                .erase(),
                input: &input,
                request: RequestKey::derive(&work_key(case.invocation), ANSWER, &[], &[]).unwrap(),
                facts: &[],
                acceptance: None,
                tail: Some(Tail {
                    context: &context,
                    trace: &Silent,
                    steps: &steps,
                    rejected: &[],
                    no_change: &[],
                    needs_input: &[],
                    admission: Admission {
                        clock: Arc::new(Still((attempt + 1) * LEASE_TERM_MS * 2)),
                        owner: "legacy",
                        term_ms: LEASE_TERM_MS,
                    },
                }),
                budget: None,
                context: None,
                resources: Pools::default(),
            },
        ));
        outcome(&ran)
    }

    fn claim_in_hand(&self, case: &Case, id: Digest, payload: &str, resource: &str) {
        let clone = self.dir.path().join(format!("{}-seed", case.issue));
        git(
            self.dir.path(),
            &["clone", "-q", path(&self.records), path(&clone)],
        );
        let cancel = CancellationToken::new();
        let work = work_key(case.invocation);
        let authority = block(RecordAuthority::open(
            &clone,
            path(&self.records),
            NAMESPACE,
            work.clone(),
            record_git(),
            &cancel,
        ))
        .unwrap();
        let policy = Policy { gated: false };
        let scope = RecordScope {
            capability: CapabilityId(CAPABILITY),
            project: PROJECT,
            invocation_ref: case.invocation,
            deployment: &policy,
            cancel: &cancel,
        };
        let generation = GenerationId::of(&RequestKey::derive(&work, ANSWER, &[], &[]).unwrap());
        let record = WorkRecord {
            schema: RECORD_SCHEMA.to_string(),
            work,
            generations: vec![],
            outputs: vec![],
            leases: vec![LeaseEntry {
                generation,
                owner: "an earlier observed run".to_string(),
                epoch: 1,
                expires_at_ms: 1,
            }],
            reservations: vec![],
            claims: vec![ClaimEntry {
                id,
                operation: PULL.to_string(),
                resource: resource.to_string(),
                payload: Digest::of_fields(PAYLOAD_DIGEST, &[payload.as_bytes()]),
                approval: None,
                epoch: 1,
                phase: ClaimPhase::Applying,
                receipt: None,
                bar: None,
            }],
            accounts: vec![],
            slots: vec![],
        };
        block(authority.update(&scope, None, &record)).unwrap();
    }

    fn record(&self, invocation: &str) -> Option<WorkRecord> {
        let clone = self
            .dir
            .path()
            .join(format!("read-{}", invocation.replace(':', "-")));
        if !clone.exists() {
            git(
                self.dir.path(),
                &["clone", "-q", path(&self.records), path(&clone)],
            );
        }
        let authority = block(RecordAuthority::open(
            &clone,
            path(&self.records),
            NAMESPACE,
            work_key(invocation),
            record_git(),
            &CancellationToken::new(),
        ))
        .unwrap();
        block(authority.read(&CancellationToken::new()))
            .unwrap()
            .map(|head| head.into_record())
    }

    fn evidence_of(&self, record: &WorkRecord) -> Option<Value> {
        let evidence = record
            .outputs
            .iter()
            .filter(|output| output.key.node.as_str().ends_with(&format!("/{SEGMENT}")))
            .flat_map(|output| output.artifacts.clone())
            .find(|artifact| artifact.kind == ArtifactKind::Evidence)?;
        let bytes = git_bytes(
            &self.records,
            &["cat-file", "blob", evidence.object.as_str()],
        );
        serde_json::from_slice(&bytes).ok()
    }
}

fn outcome(ran: &Result<Ran, RunError>) -> Value {
    match ran {
        Ok(ran) => {
            let stage = ran.effects.first();
            match &ran.suspended {
                Some(suspension) => json!({
                    "outcome": format!("suspended:{}", suspension.reason),
                    "detail": suspension.detail,
                    "refusal": suspension.refusal.as_ref().map(kind),
                    "parts": suspension.refusal.as_ref().map(|refusal| refusal.parts()),
                    "inspection": suspension.inspection,
                    "claim": stage
                        .and_then(|stage| stage.claim.as_ref())
                        .map(|claim| serde_json::to_value(claim.phase).unwrap()),
                }),
                None => json!({
                    "outcome": "ran",
                    "reused": stage.map(|stage| stage.reused),
                    "dispatched": stage.and_then(|stage| stage.claim.as_ref()).map(|claim| claim.dispatched),
                }),
            }
        }
        Err(RunError::Claim { source, .. }) => match source.as_ref() {
            DeliveryError::Destination {
                fault: Fault::Unreadable,
                ..
            } => json!({"outcome": "destination:unreadable"}),
            DeliveryError::AwaitingDecision {
                reason, changed, ..
            } => json!({
                "outcome": "awaiting_decision",
                "changed": changed,
                "reason": reason,
            }),
            other => json!({"outcome": format!("claim:{other}")}),
        },
        Err(RunError::Legacy { refusal, .. }) => json!({
            "outcome": "failed:legacy",
            "refusal": kind(refusal),
            "parts": refusal.parts(),
            "inspection": refusal.inspection(),
        }),
        Err(other) => json!({"outcome": format!("error:{other}")}),
    }
}

fn kind(refusal: &Refusal) -> &'static str {
    match refusal {
        Refusal::Foreign { .. } => "foreign",
        Refusal::Ambiguous { .. } => "ambiguous",
        Refusal::Mismatched { .. } => "mismatched",
    }
}

#[derive(Clone)]
struct Forge {
    root: PathBuf,
    remote: PathBuf,
}

impl Forge {
    fn new(root: &Path) -> Forge {
        let remote = root.join("forge.git");
        for dir in ["pulls", "checks", "tracker", "work"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        git(root, &["init", "-q", "--bare", "-b", "main", path(&remote)]);
        git(
            root,
            &["init", "-q", "-b", "main", path(&root.join("work"))],
        );
        Forge {
            root: root.to_path_buf(),
            remote,
        }
    }

    fn commit(&self, branch: &str, message: &str) -> String {
        let work = self.root.join("work");
        std::fs::write(work.join("change"), format!("{branch}: {message}\n")).unwrap();
        git(&work, &["add", "change"]);
        git(&work, &["commit", "-q", "-m", message]);
        git(&work, &["rev-parse", "HEAD"])
    }

    fn publish_branch(&self, branch: &str, head: &str) {
        let work = self.root.join("work");
        git(
            &work,
            &[
                "push",
                "-q",
                path(&self.remote),
                &format!("{head}:refs/heads/{branch}"),
            ],
        );
        self.wrote(&format!("branch {branch}"));
    }

    fn tip(&self, branch: &str) -> Option<String> {
        let listed = git(
            &self.root,
            &[
                "ls-remote",
                path(&self.remote),
                &format!("refs/heads/{branch}"),
            ],
        );
        listed.split_whitespace().next().map(str::to_string)
    }

    fn open_pull(&self, branch: &str, base: &str, head: &str, payload: &str) -> usize {
        let number = std::fs::read_dir(self.root.join("pulls")).unwrap().count() + 1;
        std::fs::write(
            self.root.join("pulls").join(format!("{number}.json")),
            json!({"head": branch, "base": base, "head_sha": head, "payload": payload}).to_string(),
        )
        .unwrap();
        self.wrote(&format!("pull {branch}"));
        number
    }

    fn request_check(&self, head: &str) {
        std::fs::write(self.root.join("checks").join(head), "requested").unwrap();
        self.wrote(&format!("check {head}"));
    }

    fn link(&self, issue: &str, number: usize) {
        append(&self.root.join("tracker").join(issue), &number.to_string());
        self.wrote(&format!("tracker {issue}"));
    }

    fn pulls_on(&self, branch: &str) -> Vec<(usize, Value)> {
        let mut pulls: Vec<(usize, Value)> = std::fs::read_dir(self.root.join("pulls"))
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap().path();
                let number = entry
                    .file_stem()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                let pull: Value =
                    serde_json::from_str(&std::fs::read_to_string(&entry).unwrap()).unwrap();
                (number, pull)
            })
            .filter(|(_, pull)| pull["head"] == json!(branch))
            .collect();
        pulls.sort_by_key(|(number, _)| *number);
        pulls
    }

    fn state(&self, branch: &str, issue: &str, number: usize, head: &str) -> String {
        let tip = self.tip(branch).unwrap_or_else(|| "nothing".to_string());
        let checked = match self.root.join("checks").join(head).exists() {
            true => "requested",
            false => "missing",
        };
        let linked = std::fs::read_to_string(self.root.join("tracker").join(issue))
            .unwrap_or_default()
            .lines()
            .any(|line| line == number.to_string());
        let linked = match linked {
            true => "links",
            false => "omits",
        };
        postcondition(branch, &tip, checked, head, issue, linked)
    }

    fn wrote(&self, line: &str) {
        append(&self.root.join("writes.log"), line);
    }

    fn writes(&self) -> u64 {
        std::fs::read_to_string(self.root.join("writes.log"))
            .map(|text| text.lines().count() as u64)
            .unwrap_or(0)
    }
}

fn postcondition(
    branch: &str,
    tip: &str,
    checked: &str,
    head: &str,
    issue: &str,
    linked: &str,
) -> String {
    format!(
        "branch {branch} at {tip}; check {checked} on {head}; tracker {issue} {linked} the pull request"
    )
}

fn canonical(issue: &str, answer: &str) -> String {
    json!({"title": format!("Answer {issue}"), "body": answer}).to_string()
}

struct Opening {
    forge: Forge,
    branch: &'static str,
    issue: &'static str,
    head: String,
    identity: LegacyIdentity,
    approval: Option<ResolvedDecision>,
    unreadable: bool,
}

struct Opener {
    opening: Arc<Opening>,
    payload: String,
}

fn building(opening: &Arc<Opening>) -> Box<BuildClaimed> {
    let opening = opening.clone();
    Box::new(
        move |delivered: &Delivered<'_>| -> Result<Box<dyn ClaimedDestination>, EffectError> {
            let answer = delivered.output["answer"].as_str().unwrap_or_default();
            Ok(Box::new(Opener {
                opening: opening.clone(),
                payload: canonical(opening.issue, answer),
            }))
        },
    )
}

#[async_trait]
impl ClaimedDestination for Opener {
    fn barrier(&self) -> Barrier {
        Barrier::Unbarred
    }

    fn resource(&self) -> String {
        format!("pull:{}->{BASE}", self.opening.branch)
    }

    fn payload(&self) -> String {
        self.payload.clone()
    }

    async fn dispatch(&self, _grant: &Grant<ByClaim>) -> Delivery {
        let number = self.opening.forge.open_pull(
            self.opening.branch,
            BASE,
            &self.opening.head,
            &self.payload,
        );
        Delivery::Delivered {
            receipt: format!("pull/{number}"),
        }
    }

    async fn inspect(&self, _grant: &GrantView<'_>) -> Inspection {
        Inspection::Unresolved {
            reason: "the fixture forge answers no inspection".to_string(),
        }
    }

    fn legacy(&self) -> Option<Legacy<'_>> {
        Some(Legacy {
            identity: self.opening.identity.clone(),
            postcondition: postcondition(
                self.opening.branch,
                &self.opening.head,
                "requested",
                &self.opening.head,
                self.opening.issue,
                "links",
            ),
            head: self.opening.head.clone(),
            approval: self.opening.approval.as_ref(),
            facts: self,
        })
    }
}

#[async_trait]
impl DestinationFacts for Opener {
    async fn held(&self, _identity: &LegacyIdentity) -> Result<Vec<Held>, Fault> {
        if self.opening.unreadable {
            return Err(Fault::Unreadable);
        }
        let forge = &self.opening.forge;
        forge
            .pulls_on(self.opening.branch)
            .into_iter()
            .map(|(number, pull)| {
                Ok(Held {
                    resource: format!(
                        "pull:{}->{}",
                        pull["head"].as_str().unwrap(),
                        pull["base"].as_str().unwrap()
                    ),
                    payload: pull["payload"].as_str().unwrap().to_string(),
                    state: forge.state(
                        self.opening.branch,
                        self.opening.issue,
                        number,
                        pull["head_sha"].as_str().unwrap(),
                    ),
                    reference: ShortRef::parse(&format!("pull/{number}"))
                        .map_err(|_| Fault::Unreadable)?,
                })
            })
            .collect()
    }
}

#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Brief {
    text: String,
}

#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Draft {
    answer: String,
}

struct Echo;

impl PureStep for Echo {
    type Input = Brief;
    type Output = Draft;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "the brief is echoed".to_string(),
        }
    }

    fn run(&self, input: Brief) -> Result<Draft, StepFailure> {
        Ok(Draft { answer: input.text })
    }
}

fn descriptor() -> CapabilityDescriptor {
    CapabilityDescriptor {
        id: CapabilityId(CAPABILITY),
        revision: 1,
        input_schema: json!({}),
        output_schema: json!({}),
        requirements: ContractRequirements {
            facts: vec![],
            authority: vec![EffectAuthority {
                effect: EffectName::shipped(PULL),
                minimum: HumanDecisionRequirement::Automatic,
            }],
            resources: vec![],
            acceptance: "the answer is published as one pull request".to_string(),
        },
        compose: |_, _| {
            Err(fiddle_runtime::factory::plan::PlanError::WiringMismatch(
                CAPABILITY.to_string(),
            ))
        },
    }
}

struct Policy {
    gated: bool,
}

impl DeploymentPolicy for Policy {
    fn rule_for(&self, kind: &EffectName) -> DeploymentRule {
        match self.gated && kind.as_str() == PULL {
            true => DeploymentRule::RequireHuman,
            false => DeploymentRule::Allow,
        }
    }
}

struct Silent;

impl EffectTrace for Silent {
    fn step(&self, _kind: &EffectName, _step: ExecutionStep) {}
}

struct Still(u64);

impl Clock for Still {
    fn now_ms(&self) -> u64 {
        self.0
    }
}

fn registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| install(INSTALLED).expect("the fixture effect installs once"));
}

fn unshipped(
    _executor: &Executor<'_>,
    _params: &StepParams,
) -> Result<Box<dyn DynEffect>, EffectError> {
    Err(EffectError::Unbuildable {
        kind: EffectName::shipped(PULL),
        reason: "the runner builds this effect from the retained candidate".to_string(),
    })
}

fn work_key(invocation: &str) -> WorkKey {
    WorkKey::derive(PROJECT, &invocation.parse::<InvocationRef>().unwrap()).unwrap()
}

fn record_git() -> GitCli {
    GitCli::new(PathBuf::from("git"), String::new(), "", PATIENT)
}

fn append(log: &Path, line: &str) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn block<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_bytes(dir, args))
        .unwrap()
        .trim()
        .to_string()
}

fn git_bytes(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fiddle test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "fiddle test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    output.stdout
}
