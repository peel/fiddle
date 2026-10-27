mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fiddle_runtime::core::{
    CapabilityId, DeploymentRule, EffectName, FactBinding, GenerationId, InvocationRef, RequestKey,
    WorkKey,
};
use fiddle_runtime::effect::DeploymentPolicy;
use fiddle_runtime::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::record_authority::{RecordAuthority, RecordScope};
use fiddle_runtime::factory::registry::{CapabilityDescriptor, ContractRequirements};
use fiddle_runtime::factory::runner::{self, Ran, Work};
use fiddle_runtime::factory::scheduler::Pools;
use fiddle_runtime::factory::sources::{
    self, FactSource, Facts, JiraIssue, PullRequestConversation, RequiredChecks, SourceError,
    GITHUB_CHECKS, GITHUB_CONVERSATION, JIRA_ISSUE,
};
use fiddle_runtime::git::GitCli;
use fiddle_runtime::jira::ConfiguredNames;
use fiddle_runtime::GhCli;
use serde_json::{json, Value};
use support::stub_jira::{client_for, said, StubJira, ENCODED, TOKEN};
use tokio_util::sync::CancellationToken;

const REPO: &str = "peel/r";
const PR: u64 = 41;
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HANDLE: &str = "fiddle-ai";
const KEY: &str = "ISP-7";
const NAMESPACE: &str = "fiddle/meta";
const INVOCATION: &str = "jira:ISP-7";
const CAPABILITY: &str = "fixture.sources";
const REQUIREMENT: &str = "bump the base image";
const GH_TOKEN: &str = "ghp_never_reaches_a_network";
const PATIENT: Duration = Duration::from_secs(60);
const FIRST_UPDATE: &str = "2026-08-26T07:00:00.000+0000";
const FIRST_REVISION: &str = "2026-08-26T07:00:00Z";
const SECOND_UPDATE: &str = "2026-08-26T08:30:00.000+0000";
const SECOND_REVISION: &str = "2026-08-26T08:30:00Z";
const ASKED: &str = "2026-08-26T09:00:00Z";
const COMMENTS: &str = "/repos/peel/r/issues/41/comments";
const REVIEWS: &str = "/repos/peel/r/pulls/41/reviews";
const CHECK_RUNS: &str =
    "/repos/peel/r/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/check-runs";

#[test]
fn read_jira_and_github_facts_as_bound_sources() {
    let measured =
        exercise(json!({"cases":["issue","conversation","redirect","unrelated","unreadable"]}));
    assert_eq!(
        measured["facts_bound_with_revision_and_digest"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["changed_fact_reruns_only_dependents"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["unrelated_keeps_generation"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["redirect_changes_generation"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["unreadable_is_unavailable"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["secrets_printed"], json!(false), "{measured:#}");
}

#[test]
fn a_source_set_refuses_a_fact_it_cannot_bind_to_one_source_or_direct() {
    let measured = exercise(json!({"cases":["duplicate","unhandled"]}));
    assert_eq!(
        measured["refused"],
        json!({
            "duplicate": "duplicate:github.conversation",
            "unhandled": "unavailable:github.conversation",
        }),
        "{measured:#}"
    );
}

fn exercise(input: Value) -> Value {
    let cases: Vec<String> = input["cases"]
        .as_array()
        .expect("the cases are a list")
        .iter()
        .map(|case| case.as_str().expect("a case is named").to_string())
        .collect();
    let named = |case: &str| cases.iter().any(|held| held == case);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let world = World::new().await;
            let mut measured = serde_json::Map::new();
            let mut printed: Vec<String> = Vec::new();
            let first = world.observe().await;
            printed.push(format!("{first:?}"));
            if named("issue") || named("conversation") {
                let (bound, detail) = world.bound(&first, named("issue"), named("conversation"));
                measured.insert("facts_bound_detail".into(), detail);
                measured.insert("facts_bound_with_revision_and_digest".into(), json!(bound));
                let (dependents, detail) = world.dependents(&first).await;
                measured.insert("changed_fact_detail".into(), detail);
                measured.insert(
                    "changed_fact_reruns_only_dependents".into(),
                    json!(dependents),
                );
            }
            if named("unrelated") {
                let before = world.observe().await;
                world.converse(&[
                    comment(7002, "MEMBER", "thanks, the change looks small"),
                    comment(7003, "NONE", "@fiddle-ai bump it to 4.0 instead"),
                ]);
                let after = world.observe().await;
                printed.push(format!("{after:?}"));
                measured.insert(
                    "unrelated_detail".into(),
                    json!({
                        "before": generation(&before),
                        "after": generation(&after),
                        "conversation_digest_held": digest_of(&before, GITHUB_CONVERSATION)
                            == digest_of(&after, GITHUB_CONVERSATION),
                    }),
                );
                measured.insert(
                    "unrelated_keeps_generation".into(),
                    json!(
                        generation(&before).is_some() && generation(&before) == generation(&after)
                    ),
                );
            }
            if named("redirect") {
                let before = world.observe().await;
                world.converse(&[comment(7004, "MEMBER", "@fiddle-ai pin it to 3.20.3")]);
                let after = world.observe().await;
                printed.push(format!("{after:?}"));
                measured.insert(
                    "redirect_detail".into(),
                    json!({"before": generation(&before), "after": generation(&after)}),
                );
                measured.insert(
                    "redirect_changes_generation".into(),
                    json!(
                        generation(&before).is_some()
                            && generation(&after).is_some()
                            && generation(&before) != generation(&after)
                    ),
                );
            }
            if named("unreadable") {
                let (unavailable, detail, said) = world.unreadable().await;
                printed.extend(said);
                measured.insert("unreadable_detail".into(), detail);
                measured.insert("unreadable_is_unavailable".into(), json!(unavailable));
            }
            let mut refused = serde_json::Map::new();
            if named("duplicate") {
                refused.insert("duplicate".into(), json!(world.duplicated().await));
            }
            if named("unhandled") {
                refused.insert("unhandled".into(), json!(world.unhandled().await));
            }
            if !refused.is_empty() {
                measured.insert("refused".into(), Value::Object(refused));
            }
            let secrets = [
                TOKEN,
                ENCODED,
                GH_TOKEN,
                world.jira.base_url(),
                world.jira.site(),
            ];
            measured.insert(
                "secrets_printed".into(),
                json!(printed
                    .iter()
                    .any(|text| secrets.iter().any(|secret| text.contains(secret)))),
            );
            Value::Object(measured)
        })
}

struct World {
    dir: tempfile::TempDir,
    jira: StubJira,
    gh: GhCli,
    required: Vec<String>,
}

impl World {
    async fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let jira = StubJira::start().await;
        jira.holds_issue_carrying(
            KEY,
            json!({
                "summary": REQUIREMENT,
                "description": said("bump alpine to 3.20"),
                "updated": FIRST_UPDATE,
            }),
        )
        .await;
        let forge = dir.path().join("forge");
        std::fs::create_dir_all(forge.join("config")).unwrap();
        for collection in ["reviews", "issue-comments"] {
            std::fs::create_dir_all(forge.join(collection)).unwrap();
        }
        std::fs::write(forge.join("reviews").join("page-1.json"), "[]").unwrap();
        std::fs::write(
            forge.join("checks_seed"),
            json!([{"name": "build", "head_sha": HEAD, "status": "completed", "conclusion": "success"}])
                .to_string(),
        )
        .unwrap();
        let gh = GhCli::new(
            PathBuf::from(env!("CARGO_BIN_EXE_gh_stub")),
            vec!["--stub-dir".to_string(), forge.display().to_string()],
            GH_TOKEN.to_string(),
            "FIDDLE_GITHUB_TOKEN",
            forge.join("config"),
            PATIENT,
        );
        let world = World {
            dir,
            jira,
            gh,
            required: vec!["build".to_string()],
        };
        world.converse(&[comment(7001, "OWNER", "@fiddle-ai bump alpine to 3.20")]);
        world
    }

    fn forge(&self) -> PathBuf {
        self.dir.path().join("forge")
    }

    fn converse(&self, added: &[Value]) {
        let page = self.forge().join("issue-comments").join("page-1.json");
        let mut held: Vec<Value> = std::fs::read_to_string(&page)
            .ok()
            .map(|text| serde_json::from_str(&text).unwrap())
            .unwrap_or_default();
        held.extend(added.iter().cloned());
        std::fs::write(&page, Value::Array(held).to_string()).unwrap();
    }

    fn issue(&self) -> JiraIssue {
        JiraIssue::new(
            JIRA_ISSUE,
            client_for(&self.jira),
            ConfiguredNames::new(None, None, None, None, None),
            self.jira.site(),
            KEY,
        )
    }

    async fn observe(&self) -> Facts {
        let issue = self.issue();
        let conversation = PullRequestConversation {
            fact: GITHUB_CONVERSATION,
            gh: &self.gh,
            repo: REPO,
            pr: PR,
            handle: HANDLE,
        };
        let checks = RequiredChecks {
            fact: GITHUB_CHECKS,
            gh: &self.gh,
            repo: REPO,
            head: HEAD,
            required: &self.required,
        };
        let listed: [&dyn FactSource; 3] = [&issue, &conversation, &checks];
        sources::observe(&listed, &CancellationToken::new())
            .await
            .expect("each fact has one source")
    }

    async fn duplicated(&self) -> String {
        let speaking = |handle| PullRequestConversation {
            fact: GITHUB_CONVERSATION,
            gh: &self.gh,
            repo: REPO,
            pr: PR,
            handle,
        };
        let (one, other) = (speaking(HANDLE), speaking("fiddle-bot"));
        let listed: [&dyn FactSource; 2] = [&one, &other];
        match sources::observe(&listed, &CancellationToken::new()).await {
            Err(SourceError::Duplicate(fact)) => format!("duplicate:{fact}"),
            Err(other) => format!("error: {other}"),
            Ok(facts) => format!("observed {}", facts.bindings().len()),
        }
    }

    async fn unhandled(&self) -> String {
        let unhandled = PullRequestConversation {
            fact: GITHUB_CONVERSATION,
            gh: &self.gh,
            repo: REPO,
            pr: PR,
            handle: " ",
        };
        let listed: [&dyn FactSource; 1] = [&unhandled];
        let facts = sources::observe(&listed, &CancellationToken::new())
            .await
            .expect("one source names the fact");
        match facts.request(&work_key(), REQUIREMENT) {
            Err(SourceError::Unavailable(missing)) => format!(
                "unavailable:{}",
                missing
                    .iter()
                    .map(|it| it.fact.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            Err(other) => format!("error: {other}"),
            Ok(request) => format!("derived {}", request.0),
        }
    }

    fn requested(&self) -> Vec<String> {
        let held = self.forge().join("requests");
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&held)
            .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
            .unwrap_or_default();
        paths.sort();
        paths
            .into_iter()
            .map(|path| {
                let request: Value =
                    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
                request["argv"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .find(|arg| arg.starts_with('/'))
                    .unwrap_or_default()
                    .split('?')
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    fn bound(&self, facts: &Facts, issue: bool, conversation: bool) -> (bool, Value) {
        let recomputed = |fact: &str| {
            facts.observed(fact).map(|observed| {
                let bytes = serde_json::to_vec(&observed.content).unwrap();
                FactBinding::observe(fact, &observed.binding.revision, &bytes).unwrap()
                    == observed.binding
            })
        };
        let requested = self.requested();
        let jira = facts.observed(JIRA_ISSUE);
        let talk = facts.observed(GITHUB_CONVERSATION);
        let checks = facts.observed(GITHUB_CHECKS);
        let detail = json!({
            "jira": jira.map(|observed| json!({
                "source": observed.binding.source,
                "revision": observed.binding.revision,
                "digest_over_content": recomputed(JIRA_ISSUE),
                "description": observed.content["description"],
            })),
            "conversation": talk.map(|observed| json!({
                "source": observed.binding.source,
                "revision": observed.binding.revision,
                "digest_over_content": recomputed(GITHUB_CONVERSATION),
                "directions": observed.content["directions"],
            })),
            "checks": checks.map(|observed| json!({
                "source": observed.binding.source,
                "revision": observed.binding.revision,
                "digest_over_content": recomputed(GITHUB_CHECKS),
                "failed": observed.content["failed"],
                "pending": observed.content["pending"],
            })),
            "forge_requests": requested,
            "unavailable": facts.unavailable().len(),
        });
        let issue_bound = jira.is_some_and(|observed| {
            observed.binding.source == JIRA_ISSUE
                && observed.binding.revision == FIRST_REVISION
                && observed.content["description"] == json!("bump alpine to 3.20")
        }) && recomputed(JIRA_ISSUE) == Some(true);
        let conversation_bound = talk.is_some_and(|observed| {
            observed.binding.source == GITHUB_CONVERSATION
                && observed.binding.revision == ASKED
                && observed.content["directions"]
                    .as_array()
                    .is_some_and(|directions| {
                        directions.len() == 1
                            && directions[0]["body"] == json!("@fiddle-ai bump alpine to 3.20")
                    })
        }) && recomputed(GITHUB_CONVERSATION) == Some(true)
            && requested.iter().any(|path| path == COMMENTS)
            && requested.iter().any(|path| path == REVIEWS);
        let checks_bound = checks.is_some_and(|observed| {
            observed.binding.revision == HEAD
                && observed.content["failed"] == json!([])
                && observed.content["pending"] == json!([])
        }) && recomputed(GITHUB_CHECKS) == Some(true)
            && requested.iter().any(|path| path == CHECK_RUNS);
        let bound = (!issue || issue_bound)
            && (!conversation || conversation_bound)
            && checks_bound
            && facts.unavailable().is_empty();
        (bound, detail)
    }

    async fn dependents(&self, first: &Facts) -> (bool, Value) {
        let records = Records::new(self.dir.path());
        let ran_first = records.run(first).await;
        self.jira
            .holds_issue_carrying(
                KEY,
                json!({
                    "summary": REQUIREMENT,
                    "description": said("bump alpine to 3.20.3, the patch release"),
                    "updated": SECOND_UPDATE,
                }),
            )
            .await;
        let second = self.observe().await;
        let ran_second = records.run(&second).await;
        let changed = facts_of(&second, JIRA_ISSUE);
        let held_conversation =
            digest_of(first, GITHUB_CONVERSATION) == digest_of(&second, GITHUB_CONVERSATION);
        let issue_binding_recorded = ran_second.as_ref().is_ok_and(|ran| {
            ran.outputs.iter().any(|output| {
                output.key.node.as_str() == "issue"
                    && changed
                        .as_ref()
                        .is_some_and(|binding| output.facts.contains(binding))
            })
        });
        let names = |ran: &Result<Ran, String>, executed: bool| -> Value {
            match ran {
                Ok(ran) => json!(match executed {
                    true => &ran.executed,
                    false => &ran.reused,
                }
                .iter()
                .map(|node| node.as_str().to_string())
                .collect::<Vec<_>>()),
                Err(error) => json!(error),
            }
        };
        let detail = json!({
            "first_executed": names(&ran_first, true),
            "second_executed": names(&ran_second, true),
            "second_reused": names(&ran_second, false),
            "second_revision": changed.as_ref().map(|binding| binding.revision.clone()),
            "issue_digest_changed": digest_of(first, JIRA_ISSUE) != digest_of(&second, JIRA_ISSUE),
            "conversation_digest_held": held_conversation,
            "issue_binding_recorded": issue_binding_recorded,
        });
        let only = detail["first_executed"] == json!(["conversation", "issue"])
            && detail["second_executed"] == json!(["issue"])
            && detail["second_reused"] == json!(["conversation"])
            && detail["second_revision"] == json!(SECOND_REVISION)
            && detail["issue_digest_changed"] == json!(true)
            && held_conversation
            && issue_binding_recorded;
        (only, detail)
    }

    async fn unreadable(&self) -> (bool, Value, Vec<String>) {
        let readable = self.observe().await;
        std::fs::write(self.forge().join("issue-comments-unreadable"), "500").unwrap();
        self.jira.refuses_with(503).await;
        let facts = self.observe().await;
        let unavailable: Vec<(String, bool, String)> = facts
            .unavailable()
            .iter()
            .map(|it| (it.fact.clone(), it.directs, it.reason.clone()))
            .collect();
        let request = facts.request(&work_key(), REQUIREMENT);
        let required = facts.required(dependent_plan().unwrap().nodes());
        let empty_conversation = RequestKey::derive(&work_key(), REQUIREMENT, &[], &[]).unwrap();
        let detail = json!({
            "unavailable": unavailable,
            "conversation_bound": facts.observed(GITHUB_CONVERSATION).is_some(),
            "issue_bound": facts.observed(JIRA_ISSUE).is_some(),
            "checks_bound": facts.observed(GITHUB_CHECKS).is_some(),
            "request": request.as_ref().map(|key| key.0.to_string()).map_err(ToString::to_string),
            "required": required.as_ref().map(Vec::len).map_err(ToString::to_string),
        });
        let held = readable.request(&work_key(), REQUIREMENT).ok();
        let unavailable = facts.observed(GITHUB_CONVERSATION).is_none()
            && facts.observed(JIRA_ISSUE).is_none()
            && facts.observed(GITHUB_CHECKS).is_some()
            && refused_as_unavailable(&request, &[GITHUB_CONVERSATION])
            && refused_as_unavailable(&required, &[JIRA_ISSUE, GITHUB_CONVERSATION])
            && held.is_some()
            && held != Some(empty_conversation);
        let said = vec![
            format!("{facts:?}"),
            format!("{:?}", request),
            request
                .map(|_| String::new())
                .unwrap_or_else(|e| e.to_string()),
            required
                .map(|_| String::new())
                .unwrap_or_else(|e| e.to_string()),
        ];
        (unavailable, detail, said)
    }
}

fn refused_as_unavailable<T>(result: &Result<T, SourceError>, facts: &[&str]) -> bool {
    match result {
        Err(SourceError::Unavailable(missing)) => {
            let named: Vec<&str> = missing.iter().map(|it| it.fact.as_str()).collect();
            named == facts
        }
        _ => false,
    }
}

fn comment(id: u64, association: &str, body: &str) -> Value {
    json!({
        "id": id,
        "body": body,
        "created_at": ASKED,
        "updated_at": ASKED,
        "author_association": association,
        "performed_via_github_app": Value::Null,
        "user": {"login": format!("person-{id}"), "id": id, "type": "User"},
    })
}

fn work_key() -> WorkKey {
    WorkKey::derive("fiddle", &INVOCATION.parse::<InvocationRef>().unwrap()).unwrap()
}

fn generation(facts: &Facts) -> Option<String> {
    facts
        .request(&work_key(), REQUIREMENT)
        .ok()
        .map(|request| GenerationId::of(&request).0.to_string())
}

fn facts_of(facts: &Facts, fact: &str) -> Option<FactBinding> {
    facts
        .observed(fact)
        .map(|observed| observed.binding.clone())
}

fn digest_of(facts: &Facts, fact: &str) -> Option<String> {
    facts_of(facts, fact).map(|binding| binding.digest.to_string())
}

struct ReadConversation;

impl PureStep for ReadConversation {
    type Input = String;
    type Output = String;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![GITHUB_CONVERSATION.to_string()],
            authority: vec![],
            resources: vec![],
            acceptance: "the direction is read".to_string(),
        }
    }

    fn run(&self, input: String) -> Result<String, StepFailure> {
        Ok(format!("directed: {input}"))
    }
}

struct ReadIssue;

impl PureStep for ReadIssue {
    type Input = String;
    type Output = String;

    fn requirements(&self) -> ContractRequirements {
        ContractRequirements {
            facts: vec![JIRA_ISSUE.to_string()],
            authority: vec![],
            resources: vec![],
            acceptance: "the issue is read".to_string(),
        }
    }

    fn run(&self, input: String) -> Result<String, StepFailure> {
        Ok(format!("issued: {input}"))
    }
}

fn dependent_plan() -> Result<Plan<Value>, PlanError> {
    Ok(Plan::new(
        REQUIREMENT.to_string(),
        step("conversation", ReadConversation)?.then("issue", ReadIssue)?,
    )
    .erase())
}

fn descriptor() -> CapabilityDescriptor {
    CapabilityDescriptor {
        id: CapabilityId(CAPABILITY),
        revision: 1,
        input_schema: json!({}),
        output_schema: json!({}),
        requirements: ContractRequirements {
            facts: vec![],
            authority: vec![],
            resources: vec![],
            acceptance: "the issue and its direction are read".to_string(),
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

struct Records {
    remote: PathBuf,
    clone: PathBuf,
}

impl Records {
    fn new(dir: &Path) -> Records {
        let remote = dir.join("remote.git");
        git(dir, &["init", "-q", "--bare", "-b", "main", path(&remote)]);
        let clone = dir.join("clone");
        git(dir, &["clone", "-q", path(&remote), path(&clone)]);
        Records { remote, clone }
    }

    async fn run(&self, facts: &Facts) -> Result<Ran, String> {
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
        .map_err(|error| error.to_string())?;
        let scope = RecordScope {
            capability: CapabilityId(CAPABILITY),
            project: "fiddle",
            invocation_ref: INVOCATION,
            deployment: &Allowed,
            cancel: &cancel,
        };
        let plan = dependent_plan().map_err(|error| error.to_string())?;
        let bindings = facts
            .required(plan.nodes())
            .map_err(|error| error.to_string())?;
        let request = facts
            .request(&work_key(), REQUIREMENT)
            .map_err(|error| error.to_string())?;
        let input = json!(REQUIREMENT);
        let descriptor = descriptor();
        runner::run(
            &authority,
            &scope,
            &self.clone,
            Work {
                descriptor: &descriptor,
                plan,
                input: &input,
                request,
                facts: &bindings,
                acceptance: None,
                tail: None,
                budget: None,
                context: None,
                resources: Pools::default(),
            },
        )
        .await
        .map_err(|error| error.to_string())
    }
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}
