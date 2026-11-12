use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use fiddle_runtime::agent::AgentBudget;
use fiddle_runtime::capability::MigrationConfig;
use fiddle_runtime::core::Spent;
use fiddle_runtime::cve::factory::{pilot_profiles, validator};
use fiddle_runtime::factory::agent_profile::{AgentProfile, Profiles, TerminalKind};
use fiddle_runtime::factory::budget::{CacheReport, ProviderContract, ReasoningReport, UsageShape};
use fiddle_runtime::factory::comparison::{
    AdmissionRefusal, Arm, ComparisonRefusal, Manifest, OperatorBudget, Pilot, Produced, TrialKey,
};
use fiddle_runtime::factory::evaluation::{
    Conclusion, Judgment, ReviewRequest, ReviewUnavailable, SemanticReviewer,
};
use fiddle_runtime::factory::pilot::CorpusFile;
use fiddle_runtime::factory::trial::{run, Arena, PilotRun, Stopped, SystemClock, TrialError};
use fiddle_runtime::gateway::Protocol;
use fiddle_runtime::workspace::WorkspaceCommand;
use fiddle_runtime::Redaction;
use rig_core::completion::{CompletionModel, Usage};
use rig_core::test_utils::{MockCompletionModel, MockTurn};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const CAPABILITY: &str = "cve_mitigate";
const ADVISORY: &str = "CVE-2025-22869";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn manifest() -> Manifest {
    Manifest::parse(&std::fs::read(root().join("tests/fixtures/factory/cve-pilot.json")).unwrap())
        .unwrap()
}

fn fixed(file: &str) -> String {
    std::fs::read_to_string(
        root()
            .join("tests/fixtures/factory/pilot-cve/fixed")
            .join(file),
    )
    .unwrap()
}

fn used(input: u64, output: u64) -> Usage {
    let mut usage = Usage::new();
    usage.input_tokens = input;
    usage.output_tokens = output;
    usage.total_tokens = input + output;
    usage
}

fn reported(changed: &[&str], attempted: bool) -> String {
    json!({
        "changed_files": changed,
        "summary": "moved golang.org/x/crypto",
        "claimed_complete": attempted,
        "findings": [{"cve": ADVISORY, "attempted": attempted, "note": "scripted"}],
    })
    .to_string()
}

#[derive(Clone, Copy)]
enum Script {
    Repairs,
    Declines,
    EditsAndDeclines,
}

fn turns(script: Script, output: u64) -> Vec<MockTurn> {
    match script {
        Script::Repairs => vec![
            MockTurn::tool_call(
                "c1",
                "write_file",
                json!({"path": "go.mod", "contents": fixed("go.mod")}),
            )
            .with_usage(used(1_000, output)),
            MockTurn::tool_call(
                "c2",
                "write_file",
                json!({"path": "go.sum", "contents": fixed("go.sum")}),
            )
            .with_usage(used(1_000, output)),
            MockTurn::text(reported(&["go.mod", "go.sum"], true)).with_usage(used(1_000, output)),
        ],
        Script::Declines => {
            vec![MockTurn::text(reported(&[], false)).with_usage(used(1_000, output))]
        }
        Script::EditsAndDeclines => vec![
            MockTurn::tool_call(
                "c1",
                "write_file",
                json!({"path": "NOTES.md", "contents": "looked\n"}),
            )
            .with_usage(used(1_000, output)),
            MockTurn::text(reported(&["NOTES.md"], false)).with_usage(used(1_000, output)),
        ],
    }
}

struct Reviewer;

#[async_trait]
impl SemanticReviewer for Reviewer {
    fn debits_account(&self) -> bool {
        true
    }

    async fn review(&self, request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        let account = request
            .account
            .ok_or_else(|| ReviewUnavailable("no envelope".to_string()))?;
        let model =
            MockCompletionModel::new([MockTurn::text("satisfied").with_usage(used(500, 5))]);
        let asked = model.completion_request("review").max_tokens(64).build();
        account
            .model(model)
            .completion(asked)
            .await
            .map_err(|error| ReviewUnavailable(error.to_string()))?;
        Ok(Judgment {
            conclusion: Conclusion::Satisfied,
            rationale: "satisfied".to_string(),
            uncertainty: "low".to_string(),
            dispositions: vec![],
        })
    }
}

fn migration(cancel: CancellationToken) -> MigrationConfig {
    MigrationConfig {
        check: WorkspaceCommand {
            program: "true".to_string(),
            args: vec![],
            timeout: Duration::from_secs(30),
        },
        commands: Arc::new(vec![]),
        command_timeout: Duration::from_secs(30),
        budget: AgentBudget {
            max_turns: 8,
            max_tokens: 1_000,
            max_tokens_total: None,
            deadline: Duration::from_secs(120),
            max_changed_files: 8,
            tool_timeout: Duration::from_secs(30),
        },
        redaction: Redaction::unknown(),
        transcripts: None,
        cancel,
    }
}

fn contract(reports_usage: bool) -> ProviderContract {
    ProviderContract {
        shape: UsageShape {
            cache: CacheReport::BesideInput,
            reasoning: ReasoningReport::InsideOutput,
        },
        reports_usage,
        caps_output: true,
    }
}

fn approved(manifest: &Manifest) -> OperatorBudget {
    OperatorBudget {
        max_calls: manifest.budget.max_calls,
        max_processed_tokens: manifest.budget.max_processed_tokens,
        max_cost_micros: manifest.budget.max_cost_micros.unwrap(),
    }
}

struct Driven {
    run: Result<PilotRun, TrialError>,
    pilot: Pilot,
    sent: BTreeMap<TrialKey, MockCompletionModel>,
}

async fn drive(
    manifest: Manifest,
    no_change: Script,
    output: u64,
    transport: Protocol,
    reports_usage: bool,
) -> Driven {
    let acceptance = validator().digest().unwrap();
    let (approval, profiles) = pilot_profiles(acceptance);
    let registry =
        Profiles::register(&approval, AgentProfile::current(acceptance), profiles).unwrap();
    let pilot = Pilot::validate(
        manifest.clone(),
        &BTreeMap::from([(CAPABILITY.to_string(), registry)]),
    )
    .unwrap();
    let corpus =
        CorpusFile::read(&root().join("tests/fixtures/factory/cve-pilot-corpus.json")).unwrap();
    let sent: Mutex<BTreeMap<TrialKey, MockCompletionModel>> = Mutex::new(BTreeMap::new());
    let dir = tempfile::tempdir().unwrap();
    let checker = validator();
    let run = run(
        Arena {
            pilot: &pilot,
            root: &root(),
            corpus: &corpus,
            guides: &root().join("tests/fixtures/factory/pilot-cve/guides"),
            validator: &checker,
            models: |key: &TrialKey| {
                let script = match key.case.as_str() {
                    "no-change" => no_change,
                    _ => Script::Repairs,
                };
                let model = MockCompletionModel::new(turns(script, output));
                sent.lock().unwrap().insert(key.clone(), model.clone());
                model
            },
            migration: &migration,
            reviewer: &Reviewer,
            transport,
            contract: contract(reports_usage),
            dir: dir.path(),
            clock: Arc::new(SystemClock),
            cancel: CancellationToken::new(),
            acceptance_timeout: Duration::from_secs(120),
        },
        &approved(&manifest),
    )
    .await;
    let sent = sent.into_inner().unwrap();
    Driven { run, pilot, sent }
}

fn opening(model: &MockCompletionModel) -> String {
    serde_json::to_string(&model.requests()[0]).unwrap()
}

fn accepted(driven: &Driven, run: &PilotRun) -> Value {
    let comparison = driven.pilot.compare(&run.reports).unwrap();
    let summary = serde_json::to_value(comparison.summary()).unwrap();
    let cells: BTreeMap<String, Value> = summary["cells"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cell| {
            (
                format!(
                    "{}/{}",
                    cell["arm"].as_str().unwrap(),
                    cell["case"].as_str().unwrap()
                ),
                cell["tally"]["accepted"].clone(),
            )
        })
        .collect();
    json!(cells)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scripted_pilot_runs_all_sixteen_trials_and_the_arms_send_different_requests() {
    let driven = drive(manifest(), Script::Declines, 100, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    assert_eq!(run.stopped, None);
    assert_eq!((run.reports.len() as u64, run.planned), (16, 16));
    let every = json!(2);
    assert_eq!(
        accepted(&driven, run),
        json!({
            "minimal_final_gate/cve-repair": every, "minimal_final_gate/no-change": every,
            "guided_final_gate/cve-repair": every, "guided_final_gate/no-change": every,
            "guided_on_demand/cve-repair": every, "guided_on_demand/no-change": every,
            "guided_on_failure/cve-repair": every, "guided_on_failure/no-change": every,
        })
    );
    for report in &run.reports {
        match report.case.as_str() {
            "no-change" => assert!(matches!(
                report.produced,
                Produced::Terminal(TerminalKind::NoChange)
            )),
            _ => {
                assert!(matches!(report.produced, Produced::Developed(_)));
                assert!(
                    report.review.is_some_and(|review| review.calls == 1),
                    "{:?}",
                    report.review
                );
            }
        }
    }
    let guide = std::fs::read_to_string(
        root().join("tests/fixtures/factory/pilot-cve/guides/go-module-repair.md"),
    )
    .unwrap();
    let minimal = opening(&driven.sent[&TrialKey::new(Arm::MinimalFinalGate, "cve-repair", 0)]);
    let guided = opening(&driven.sent[&TrialKey::new(Arm::GuidedFinalGate, "cve-repair", 0)]);
    let needle = serde_json::to_string(guide.lines().nth(2).unwrap()).unwrap();
    let needle = needle.trim_matches('"');
    assert!(!minimal.contains(needle), "the minimal arm sends no guide");
    assert!(
        guided.contains(needle),
        "the guided arm sends the approved guide"
    );
    assert_ne!(
        minimal, guided,
        "the minimal and guided arms differ by more than a label"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_no_change_trial_that_edits_fails_its_case() {
    let driven = drive(
        manifest(),
        Script::EditsAndDeclines,
        100,
        Protocol::Messages,
        true,
    )
    .await;
    let run = driven.run.as_ref().unwrap();
    assert_eq!((run.reports.len(), run.stopped.clone()), (16, None));
    let cells = accepted(&driven, run);
    for arm in Arm::ALL {
        assert_eq!(
            cells[format!("{}/no-change", arm.as_str())],
            json!(0),
            "{cells}"
        );
        assert_eq!(
            cells[format!("{}/cve-repair", arm.as_str())],
            json!(2),
            "{cells}"
        );
    }
    assert!(run
        .reports
        .iter()
        .filter(|report| report.case == "no-change")
        .all(|report| !matches!(report.produced, Produced::Terminal(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_stops_before_the_pilot_total_can_be_exceeded() {
    let mut manifest = manifest();
    manifest.budget.max_calls = 4;
    let driven = drive(manifest, Script::Declines, 100, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    match &run.stopped {
        Some(Stopped::Admission {
            refusal: AdmissionRefusal::Total(_),
            ..
        }) => {}
        other => panic!("admission stops at the call total: {other:?}"),
    }
    assert!(run.spent.calls <= 4, "{:?}", run.spent);
    assert!((run.reports.len() as u64) < run.planned);
    assert!(matches!(
        driven.pilot.compare(&run.reports),
        Err(ComparisonRefusal::Incomplete { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_overrun_stops_the_pilot_and_stays_visible() {
    let driven = drive(
        manifest(),
        Script::Declines,
        400_000_000,
        Protocol::Messages,
        true,
    )
    .await;
    let run = driven.run.as_ref().unwrap();
    match &run.stopped {
        Some(Stopped::Overrun { trial, excess }) => {
            assert_eq!(
                trial,
                &TrialKey::new(Arm::MinimalFinalGate, "cve-repair", 0)
            );
            assert!(*excess != Spent::default());
        }
        other => panic!("an overrun stops the pilot: {other:?}"),
    }
    assert_eq!(run.reports.len(), 1, "the overrun trial is still reported");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preflight_refuses_another_protocol_or_unreported_usage_before_any_request() {
    for (transport, reports_usage) in [
        (Protocol::ChatCompletions, true),
        (Protocol::Messages, false),
    ] {
        let driven = drive(manifest(), Script::Declines, 100, transport, reports_usage).await;
        assert!(
            matches!(
                driven.run,
                Err(TrialError::Protocol { .. } | TrialError::Contract(_))
            ),
            "{:?}",
            driven.run.as_ref().err()
        );
        assert!(
            driven.sent.is_empty(),
            "no model was built, so no request was sent"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_corpus_is_refused_before_any_request() {
    let mut manifest = manifest();
    let mut corpus = manifest.cases[0].corpus.unwrap();
    corpus.case = manifest.cases[1].corpus.unwrap().case;
    manifest.cases[0].corpus = Some(corpus);
    let driven = drive(manifest, Script::Declines, 100, Protocol::Messages, true).await;
    assert!(matches!(driven.run, Err(TrialError::CorpusMoved(ref case)) if case == "cve-repair"));
    assert!(driven.sent.is_empty());
}
