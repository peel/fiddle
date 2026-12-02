use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use fiddle_runtime::core::{
    CapabilityId, DeploymentRule, Digest, EffectName, GenerationId, InvocationRef, WorkKey,
};
use fiddle_runtime::effect::{describe, DeploymentPolicy};
use fiddle_runtime::factory::record::{CompareResult, LeaseEntry, WorkRecord, RECORD_SCHEMA};
use fiddle_runtime::factory::record_authority::{
    Proceeded, RecordAuthority, RecordScope, RecordUpdateError, RECORD_UPDATED,
};
use fiddle_runtime::git::GitCli;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const NAMESPACE: &str = "fiddle/meta";
const OTHER_NAMESPACE: &str = "fiddle/elsewhere";
const CAPABILITY: CapabilityId = CapabilityId("record.policy");

#[test]
fn authorize_record_updates_without_recursive_bookkeeping() {
    let measured = exercise(
        json!({"policies":["automatic","human","deny"],"tampered":["work","revision","digest","namespace"]}),
    );
    assert_eq!(
        measured["automatic_stores_once"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["tampered_refused"], json!(true), "{measured:#}");
    assert_eq!(measured["denied_paid_calls"], json!(0), "{measured:#}");
    assert_eq!(measured["denied_domain_effects"], json!(0), "{measured:#}");
    assert_eq!(measured["recursive_claim_writes"], json!(0), "{measured:#}");
}

#[test]
fn each_policy_and_each_tamper_is_stopped_for_its_own_reason() {
    let measured = exercise(
        json!({"policies":["automatic","human","deny"],"tampered":["work","revision","digest","namespace"]}),
    );
    assert_eq!(
        measured["policies"],
        json!({
            "automatic": {"outcome": "stored", "store_writes": 1, "policy_asked": 1, "paid": 1, "effects": 1, "self_claims": 0},
            "human": {"outcome": "awaiting_decision", "store_writes": 0, "policy_asked": 1, "paid": 0, "effects": 0, "self_claims": 0},
            "deny": {"outcome": "denied", "store_writes": 0, "policy_asked": 1, "paid": 0, "effects": 0, "self_claims": 0},
        }),
        "{measured:#}"
    );
    assert_eq!(
        measured["tampers"],
        json!({
            "work": {"refusal": "grant_diverged:work", "writes_after_refusal": 0, "twin": "stored"},
            "revision": {"refusal": "grant_diverged:revision", "writes_after_refusal": 2, "twin": "stored"},
            "digest": {"refusal": "grant_diverged:digest", "writes_after_refusal": 0, "twin": "stored"},
            "namespace": {"refusal": "grant_diverged:namespace", "writes_after_refusal": 0, "twin": "stored"},
        }),
        "{measured:#}"
    );
}

#[test]
fn an_unavailable_store_stops_observed_work_and_never_spells_the_remote_user() {
    let measured = exercise_unavailable();
    assert_eq!(
        measured,
        json!({
            "deleted_remote": {"outcome": "store_unavailable", "paid": 0, "effects": 0, "policy_asked": 1},
            "ssh_remote": {"outcome": "store_unavailable", "paid": 0, "effects": 0, "policy_asked": 1},
            "user_in_debug": false,
            "user_in_error": false,
        })
    );
}

#[test]
fn a_grant_minted_on_one_store_cannot_be_presented_to_another() {
    let remote = tamper("remote");
    assert_eq!(remote["refusal"], "grant_diverged:remote", "{remote:#}");
    assert_eq!(remote["writes_before_grant"], 0, "{remote:#}");
    assert_eq!(remote["writes_after_refusal"], 0, "{remote:#}");
    assert_eq!(remote["other_remote_after_refusal"], 0, "{remote:#}");
    assert_eq!(remote["twin"], "stored", "{remote:#}");
    assert_eq!(remote["other_remote_after_twin"], 1, "{remote:#}");

    let repository = tamper("repository");
    assert_eq!(
        repository["refusal"], "grant_diverged:repository",
        "{repository:#}"
    );
    assert_eq!(repository["writes_after_refusal"], 0, "{repository:#}");
    assert_eq!(repository["twin"], "stored", "{repository:#}");
}

#[test]
fn a_grant_refused_for_another_remote_never_spells_the_remote_user() {
    let world = World::new();
    let work = work_key("jira:ISP-42");
    let user = "deployuser";
    let open = |host: &str| {
        block(RecordAuthority::open(
            &world.repository,
            &format!("ssh://{user}@{host}/record.git"),
            NAMESPACE,
            work.clone(),
            git_cli(Duration::from_secs(20)),
            &world.cancel,
        ))
        .expect("an ssh remote with a user name is an allowed form")
    };
    let (first, second) = (open("first.invalid"), open("second.invalid"));
    let deployment = Counted::new(DeploymentRule::Allow);
    let record = leased(&work, &["ssh"]);
    let grant = block(first.authorize(&scope(&deployment, &world.cancel), None, &record))
        .expect("an Automatic update under an Allow rule is granted");
    let grant_debug = format!("{grant:?}");
    let refused = block(second.store(grant, None, &record, &world.cancel))
        .expect_err("a grant for another remote is refused");
    let error_text = format!("{refused} {refused:?}");
    assert_eq!(refusal(&refused), "grant_diverged:remote", "{error_text}");
    assert!(
        error_text.contains("[redacted]@first.invalid"),
        "{error_text}"
    );
    assert!(!error_text.contains(user), "{error_text}");
    assert!(!grant_debug.contains(user), "{grant_debug}");
}

#[test]
fn the_record_update_is_a_registered_automatic_effect() {
    let descriptor = describe(&EffectName::parse(RECORD_UPDATED).unwrap())
        .expect("the executor refuses an effect the registry does not hold");
    assert_eq!(descriptor.name, "factory.record_updated");
    assert_eq!(
        descriptor.minimum,
        fiddle_runtime::core::HumanDecisionRequirement::Automatic
    );
}

fn exercise(input: Value) -> Value {
    let policies: Vec<&str> = input["policies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|policy| policy.as_str().unwrap())
        .collect();
    let tampered: Vec<&str> = input["tampered"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kind| kind.as_str().unwrap())
        .collect();

    let mut by_policy = serde_json::Map::new();
    for policy in &policies {
        by_policy.insert(policy.to_string(), run_policy(policy));
    }
    let mut by_tamper = serde_json::Map::new();
    for kind in &tampered {
        by_tamper.insert(kind.to_string(), tamper(kind));
    }

    let automatic = &by_policy["automatic"];
    let automatic_stores_once = automatic["outcome"] == "stored"
        && automatic["store_writes"] == 1
        && automatic["policy_asked"] == 1;
    let stricter: Vec<&Value> = policies
        .iter()
        .filter(|policy| **policy != "automatic")
        .map(|policy| &by_policy[*policy])
        .collect();
    let sum = |field: &str| -> u64 {
        stricter
            .iter()
            .map(|measured| measured[field].as_u64().unwrap())
            .sum()
    };
    let recursive = automatic["store_writes"]
        .as_u64()
        .unwrap()
        .saturating_sub(1)
        + automatic["policy_asked"]
            .as_u64()
            .unwrap()
            .saturating_sub(1)
        + automatic["self_claims"].as_u64().unwrap();
    let tampered_refused = !by_tamper.is_empty()
        && by_tamper.iter().all(|(kind, measured)| {
            measured["refusal"] == format!("grant_diverged:{kind}")
                && measured["writes_after_refusal"] == measured["writes_before_grant"]
                && measured["twin"] == "stored"
        });

    let shown: serde_json::Map<String, Value> = by_tamper
        .iter()
        .map(|(kind, measured)| {
            (
                kind.clone(),
                json!({
                    "refusal": measured["refusal"],
                    "writes_after_refusal": measured["writes_after_refusal"],
                    "twin": measured["twin"],
                }),
            )
        })
        .collect();

    json!({
        "automatic_stores_once": automatic_stores_once,
        "tampered_refused": tampered_refused,
        "denied_paid_calls": sum("paid"),
        "denied_domain_effects": sum("effects"),
        "recursive_claim_writes": recursive,
        "policies": by_policy,
        "tampers": shown,
    })
}

fn run_policy(policy: &str) -> Value {
    let rule = match policy {
        "automatic" => DeploymentRule::Allow,
        "human" => DeploymentRule::RequireHuman,
        "deny" => DeploymentRule::Deny,
        other => panic!("`{other}` is not a policy this driver knows"),
    };
    let world = World::new();
    let work = work_key("jira:ISP-42");
    let authority = world.open(NAMESPACE, &work);
    let deployment = Counted::new(rule);
    let stubs = Stubs::default();
    let record = leased(&work, &["first"]);

    let outcome = block(authority.update_then(
        &scope(&deployment, &world.cancel),
        None,
        &record,
        |head| stubs.observe(head.revision().to_string()),
    ));
    let stored_head = world.head(NAMESPACE, &work);
    let self_claims = stored_head
        .as_ref()
        .map(|revision| {
            world
                .record_at(revision)
                .claims
                .iter()
                .filter(|claim| claim.operation == RECORD_UPDATED)
                .count()
        })
        .unwrap_or(0);
    let outcome = match outcome {
        Ok(Proceeded::Ran(revision)) if Some(&revision) == stored_head.as_ref() => {
            "stored".to_string()
        }
        Ok(Proceeded::Ran(revision)) => format!("ran_on_unstored:{revision}"),
        Ok(Proceeded::Conflict { .. }) => "conflict".to_string(),
        Err(error) => refusal(&error),
    };
    json!({
        "outcome": outcome,
        "store_writes": world.writes(),
        "policy_asked": deployment.asked(RECORD_UPDATED),
        "paid": stubs.model.requests(),
        "effects": stubs.effect.applied(),
        "self_claims": self_claims,
    })
}

fn tamper(kind: &str) -> Value {
    let world = World::new();
    let deployment = Counted::new(DeploymentRule::Allow);
    let scope = scope(&deployment, &world.cancel);
    let work = work_key("jira:ISP-42");
    let other_work = work_key("jira:ISP-43");
    let authority = world.open(NAMESPACE, &work);

    let case = match kind {
        "work" => {
            let record = leased(&work, &["first"]);
            Tamper {
                granted_by: world.open(NAMESPACE, &work),
                presented_to: world.open(NAMESPACE, &other_work),
                expected_at_grant: None,
                expected_presented: None,
                granted: record.clone(),
                presented: record,
                twin: leased(&other_work, &["first"]),
            }
        }
        "revision" => {
            let first = stored(block(authority.update(
                &scope,
                None,
                &leased(&work, &["a"]),
            )));
            let second = stored(block(authority.update(
                &scope,
                Some(&first),
                &leased(&work, &["a", "b"]),
            )));
            let next = leased(&work, &["a", "b", "c"]);
            Tamper {
                granted_by: world.open(NAMESPACE, &work),
                presented_to: world.open(NAMESPACE, &work),
                expected_at_grant: Some(first),
                expected_presented: Some(second),
                granted: next.clone(),
                presented: next.clone(),
                twin: next,
            }
        }
        "digest" => Tamper {
            granted_by: world.open(NAMESPACE, &work),
            presented_to: world.open(NAMESPACE, &work),
            expected_at_grant: None,
            expected_presented: None,
            granted: leased(&work, &["granted"]),
            presented: leased(&work, &["presented"]),
            twin: leased(&work, &["presented"]),
        },
        "namespace" => {
            let record = leased(&work, &["first"]);
            Tamper {
                granted_by: world.open(NAMESPACE, &work),
                presented_to: world.open(OTHER_NAMESPACE, &work),
                expected_at_grant: None,
                expected_presented: None,
                granted: record.clone(),
                presented: record.clone(),
                twin: record,
            }
        }
        "remote" => {
            let record = leased(&work, &["first"]);
            Tamper {
                granted_by: world.open(NAMESPACE, &work),
                presented_to: world.open_at(
                    &world.repository,
                    &world.other_remote,
                    NAMESPACE,
                    &work,
                ),
                expected_at_grant: None,
                expected_presented: None,
                granted: record.clone(),
                presented: record.clone(),
                twin: record,
            }
        }
        "repository" => {
            let record = leased(&work, &["first"]);
            Tamper {
                granted_by: world.open(NAMESPACE, &work),
                presented_to: world.open_at(
                    &world.other_repository,
                    &world.remote,
                    NAMESPACE,
                    &work,
                ),
                expected_at_grant: None,
                expected_presented: None,
                granted: record.clone(),
                presented: record.clone(),
                twin: record,
            }
        }
        other => panic!("`{other}` is not a tamper this driver knows"),
    };

    let writes_before_grant = world.writes();
    let grant = block(case.granted_by.authorize(
        &scope,
        case.expected_at_grant.as_deref(),
        &case.granted,
    ))
    .expect("an Automatic update under an Allow rule is granted");
    let refused = block(case.presented_to.store(
        grant,
        case.expected_presented.as_deref(),
        &case.presented,
        &world.cancel,
    ));
    let refused = match refused {
        Ok(result) => format!("written:{}", compare(&result)),
        Err(error) => refusal(&error),
    };
    let writes_after_refusal = world.writes();
    let other_remote_after_refusal = world.writes_on_other_remote();

    let twin = block(case.presented_to.update(
        &scope,
        case.expected_presented.as_deref(),
        &case.twin,
    ));
    let twin = match twin {
        Ok(result) => compare(&result),
        Err(error) => refusal(&error),
    };
    json!({
        "refusal": refused,
        "writes_before_grant": writes_before_grant,
        "writes_after_refusal": writes_after_refusal,
        "other_remote_after_refusal": other_remote_after_refusal,
        "other_remote_after_twin": world.writes_on_other_remote(),
        "twin": twin,
    })
}

struct Tamper {
    granted_by: RecordAuthority,
    presented_to: RecordAuthority,
    expected_at_grant: Option<String>,
    expected_presented: Option<String>,
    granted: WorkRecord,
    presented: WorkRecord,
    twin: WorkRecord,
}

fn exercise_unavailable() -> Value {
    let world = World::new();
    let work = work_key("jira:ISP-42");
    let deleted = world.open(NAMESPACE, &work);
    std::fs::remove_dir_all(&world.remote).unwrap();
    let deleted_remote = attempt(&deleted, &world, &work);

    let user = "deployuser";
    let ssh = format!("ssh://{user}@host.invalid/record.git");
    let ssh_authority = block(RecordAuthority::open(
        &world.repository,
        &ssh,
        NAMESPACE,
        work.clone(),
        git_cli(Duration::from_secs(20)),
        &world.cancel,
    ))
    .expect("an ssh remote with a user name is an allowed form");
    let debug = format!("{ssh_authority:?}");
    let deployment = Counted::new(DeploymentRule::Allow);
    let stubs = Stubs::default();
    let failed = block(ssh_authority.update_then(
        &scope(&deployment, &world.cancel),
        None,
        &leased(&work, &["ssh"]),
        |head| stubs.observe(head.revision().to_string()),
    ));
    let error_text = match &failed {
        Err(error) => format!("{error} {error:?}"),
        Ok(_) => String::new(),
    };
    let ssh_remote = json!({
        "outcome": match &failed {
            Err(error) => refusal(error),
            Ok(_) => "proceeded".to_string(),
        },
        "paid": stubs.model.requests(),
        "effects": stubs.effect.applied(),
        "policy_asked": deployment.asked(RECORD_UPDATED),
    });

    json!({
        "deleted_remote": deleted_remote,
        "ssh_remote": ssh_remote,
        "user_in_debug": debug.contains(user),
        "user_in_error": error_text.contains(user),
    })
}

fn attempt(authority: &RecordAuthority, world: &World, work: &WorkKey) -> Value {
    let deployment = Counted::new(DeploymentRule::Allow);
    let stubs = Stubs::default();
    let outcome = block(authority.update_then(
        &scope(&deployment, &world.cancel),
        None,
        &leased(work, &["unavailable"]),
        |head| stubs.observe(head.revision().to_string()),
    ));
    json!({
        "outcome": match outcome {
            Err(error) => refusal(&error),
            Ok(_) => "proceeded".to_string(),
        },
        "paid": stubs.model.requests(),
        "effects": stubs.effect.applied(),
        "policy_asked": deployment.asked(RECORD_UPDATED),
    })
}

fn refusal(error: &RecordUpdateError) -> String {
    match error {
        RecordUpdateError::Denied { .. } => "denied".to_string(),
        RecordUpdateError::AwaitingDecision { .. } => "awaiting_decision".to_string(),
        RecordUpdateError::GrantDiverged { part, .. } => format!("grant_diverged:{part}"),
        RecordUpdateError::Store(
            fiddle_runtime::factory::git_record::StoreError::Unavailable { .. },
        ) => "store_unavailable".to_string(),
        other => format!("other:{other}"),
    }
}

fn compare(result: &CompareResult) -> String {
    match result {
        CompareResult::Stored(_) => "stored".to_string(),
        CompareResult::Conflict { .. } => "conflict".to_string(),
    }
}

fn stored(result: Result<CompareResult, RecordUpdateError>) -> String {
    match result {
        Ok(CompareResult::Stored(head)) => head.revision().to_string(),
        other => panic!("the fixture update was not stored: {other:?}"),
    }
}

fn scope<'a>(deployment: &'a Counted, cancel: &'a CancellationToken) -> RecordScope<'a> {
    RecordScope {
        capability: CAPABILITY,
        project: "fiddle",
        invocation_ref: "jira:ISP-42",
        deployment,
        cancel,
    }
}

struct Counted {
    rule: DeploymentRule,
    asked: Mutex<Vec<String>>,
}

impl Counted {
    fn new(rule: DeploymentRule) -> Self {
        Counted {
            rule,
            asked: Mutex::new(Vec::new()),
        }
    }

    fn asked(&self, kind: &str) -> usize {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|asked| asked.as_str() == kind)
            .count()
    }
}

impl DeploymentPolicy for Counted {
    fn rule_for(&self, kind: &EffectName) -> DeploymentRule {
        self.asked.lock().unwrap().push(kind.to_string());
        self.rule
    }
}

#[derive(Default)]
struct PaidModel {
    requests: AtomicUsize,
}

impl PaidModel {
    async fn request(&self, prompt: &str) -> String {
        self.requests.fetch_add(1, Ordering::SeqCst);
        format!("an answer about {prompt}")
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct DomainEffect {
    applied: Mutex<Vec<String>>,
}

impl DomainEffect {
    async fn apply(&self, change: String) {
        self.applied.lock().unwrap().push(change);
    }

    fn applied(&self) -> usize {
        self.applied.lock().unwrap().len()
    }
}

#[derive(Default)]
struct Stubs {
    model: PaidModel,
    effect: DomainEffect,
}

impl Stubs {
    async fn observe(&self, revision: String) -> String {
        let answer = self.model.request(&revision).await;
        self.effect.apply(answer).await;
        revision
    }
}

struct World {
    _dir: tempfile::TempDir,
    remote: PathBuf,
    repository: PathBuf,
    other_remote: PathBuf,
    other_repository: PathBuf,
    cancel: CancellationToken,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bare = |name: &str| {
            let remote = dir.path().join(name);
            git(
                dir.path(),
                &["init", "-q", "--bare", "-b", "main", path(&remote)],
            );
            git(&remote, &["config", "core.logAllRefUpdates", "always"]);
            remote.canonicalize().unwrap()
        };
        let working = |name: &str| {
            let repository = dir.path().join(name);
            git(dir.path(), &["init", "-q", "-b", "main", path(&repository)]);
            repository
        };
        let (remote, other_remote) = (bare("remote.git"), bare("other-remote.git"));
        let (repository, other_repository) = (working("repository"), working("other-repository"));
        World {
            remote,
            repository,
            other_remote,
            other_repository,
            _dir: dir,
            cancel: CancellationToken::new(),
        }
    }

    fn open(&self, namespace: &str, work: &WorkKey) -> RecordAuthority {
        self.open_at(&self.repository, &self.remote, namespace, work)
    }

    fn open_at(
        &self,
        repository: &Path,
        remote: &Path,
        namespace: &str,
        work: &WorkKey,
    ) -> RecordAuthority {
        block(RecordAuthority::open(
            repository,
            path(remote),
            namespace,
            work.clone(),
            git_cli(Duration::from_secs(60)),
            &self.cancel,
        ))
        .expect("the fixture repository and remote are allowed")
    }

    fn writes(&self) -> usize {
        [&self.remote, &self.other_remote]
            .into_iter()
            .map(|remote| writes_on(remote))
            .sum()
    }

    fn writes_on_other_remote(&self) -> usize {
        writes_on(&self.other_remote)
    }

    fn head(&self, namespace: &str, work: &WorkKey) -> Option<String> {
        let record_ref = format!("refs/fiddle/records/{namespace}/{}", work.as_str());
        let output = test_git(&self.remote)
            .args(["rev-parse", "--verify", "--quiet", &record_ref])
            .output()
            .unwrap();
        match output.status.success() {
            true => Some(String::from_utf8(output.stdout).unwrap().trim().to_string()),
            false => None,
        }
    }

    fn record_at(&self, revision: &str) -> WorkRecord {
        let output = test_git(&self.remote)
            .args(["cat-file", "blob", &format!("{revision}:record.json")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        WorkRecord::decode(&output.stdout).unwrap()
    }
}

fn writes_on(remote: &Path) -> usize {
    let refs = git(
        remote,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/fiddle/records/",
        ],
    );
    refs.lines()
        .map(|name| {
            std::fs::read_to_string(remote.join("logs").join(name))
                .unwrap_or_default()
                .lines()
                .count()
        })
        .sum()
}

fn leased(work: &WorkKey, owners: &[&str]) -> WorkRecord {
    WorkRecord {
        schema: RECORD_SCHEMA.to_string(),
        work: work.clone(),
        generations: vec![],
        outputs: vec![],
        leases: owners
            .iter()
            .map(|owner| LeaseEntry {
                generation: GenerationId(Digest::of_fields("test.lease", &[owner.as_bytes()])),
                owner: owner.to_string(),
                epoch: 1,
                expires_at_ms: 1,
            })
            .collect(),
        reservations: vec![],
        claims: vec![],
        accounts: vec![],
        slots: vec![],
    }
}

fn work_key(invocation: &str) -> WorkKey {
    let invocation = invocation.parse::<InvocationRef>().unwrap();
    WorkKey::derive("fiddle", &invocation).unwrap()
}

fn git_cli(timeout: Duration) -> GitCli {
    GitCli::new(
        PathBuf::from("git"),
        String::new(),
        "FIDDLE_GITHUB_TOKEN",
        timeout,
    )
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
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}
