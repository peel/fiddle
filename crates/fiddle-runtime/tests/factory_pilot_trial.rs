use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use fiddle_runtime::core::Spent;
use fiddle_runtime::cve::factory::{pilot_profiles, validator};
use fiddle_runtime::factory::agent_profile::{AgentProfile, Profiles, TerminalKind};
use fiddle_runtime::factory::budget::{CacheReport, ProviderContract, ReasoningReport, UsageShape};
use fiddle_runtime::factory::comparison::{
    AdmissionRefusal, Arm, ComparisonRefusal, Fault, Manifest, OperatorBudget, Pilot, Produced,
    ReportedCharges, TrialKey, TrialReport,
};
use fiddle_runtime::factory::evaluation::{
    Conclusion, Judgment, ReviewRequest, ReviewUnavailable, SemanticReviewer,
};
use fiddle_runtime::factory::pilot::CorpusFile;
use fiddle_runtime::factory::trial::{
    pilot_migration, run, Arena, PilotRun, Stopped, SystemClock, TrialError,
};
use fiddle_runtime::gateway::Protocol;
use fiddle_runtime::workspace::WorkspaceCommand;
use rig_core::completion::{CompletionModel, Usage};
use rig_core::test_utils::{MockCompletionModel, MockTurn};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const CAPABILITY: &str = "cve_mitigate";
const ADVISORY: &str = "CVE-2025-22869";
const ORACLE_CHECK: &str = "fiddle/acceptance/cve.sh";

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

fn go_get() -> Vec<String> {
    let mut args = pilot_migration(CancellationToken::new(), None).commands[1]
        .args
        .clone();
    args.push("golang.org/x/crypto@v0.35.0".to_string());
    args
}

fn go_tidy() -> Vec<String> {
    pilot_migration(CancellationToken::new(), None).commands[0]
        .args
        .clone()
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
                "run_command",
                json!({"program": "sh", "args": go_get()}),
            )
            .with_usage(used(1_000, output)),
            MockTurn::tool_call(
                "c2",
                "run_command",
                json!({"program": "sh", "args": go_tidy()}),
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
    recorded: usize,
}

async fn drive(
    manifest: Manifest,
    no_change: Script,
    output: u64,
    transport: Protocol,
    reports_usage: bool,
) -> Driven {
    let scripted = move |key: &TrialKey| match key.case.as_str() {
        "no-change" => turns(no_change, output),
        _ => turns(Script::Repairs, output),
    };
    drive_with(manifest, &scripted, transport, reports_usage).await
}

async fn drive_with(
    manifest: Manifest,
    scripted: &(dyn Fn(&TrialKey) -> Vec<MockTurn> + Sync),
    transport: Protocol,
    reports_usage: bool,
) -> Driven {
    drive_reviewed(manifest, scripted, transport, reports_usage, &Reviewer).await
}

async fn drive_reviewed(
    manifest: Manifest,
    scripted: &(dyn Fn(&TrialKey) -> Vec<MockTurn> + Sync),
    transport: Protocol,
    reports_usage: bool,
    reviewer: &(dyn SemanticReviewer + Sync),
) -> Driven {
    drive_costed(
        manifest,
        scripted,
        transport,
        reports_usage,
        reviewer,
        &Vec::new,
        Arc::new(|| 0),
    )
    .await
}

async fn drive_costed(
    manifest: Manifest,
    scripted: &(dyn Fn(&TrialKey) -> Vec<MockTurn> + Sync),
    transport: Protocol,
    reports_usage: bool,
    reviewer: &(dyn SemanticReviewer + Sync),
    reported: &(dyn Fn() -> Vec<Option<u64>> + Sync),
    reported_so_far: Arc<dyn Fn() -> u64 + Send + Sync>,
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
    let recorded = Mutex::new(0usize);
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
                let model = MockCompletionModel::new(scripted(key));
                sent.lock().unwrap().insert(key.clone(), model.clone());
                model
            },
            migration: &pilot_migration,
            reviewer,
            reported,
            reported_so_far,
            request_timeout: Duration::from_secs(60),
            record: &|_: &TrialReport| {
                *recorded.lock().unwrap() += 1;
                Ok(())
            },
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
    let recorded = recorded.into_inner().unwrap();
    Driven {
        run,
        pilot,
        sent,
        recorded,
    }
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

fn repaired_with(first: MockTurn) -> Vec<MockTurn> {
    let mut script = vec![first.with_usage(used(1_000, 100))];
    script.extend(turns(Script::Repairs, 100));
    script
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_on_demand_arm_can_read_the_acceptance_sensor() {
    let scripted = |key: &TrialKey| match (key.arm, key.case.as_str()) {
        (_, "no-change") => turns(Script::Declines, 100),
        (Arm::GuidedOnDemand, _) => {
            repaired_with(MockTurn::tool_call("s1", "run_check", json!({})))
        }
        _ => {
            let mut script = vec![MockTurn::tool_call(
                "s1",
                "run_command",
                json!({"program": "sh", "args": [ORACLE_CHECK]}),
            )
            .with_usage(used(1_000, 100))];
            script.extend(repaired_with(MockTurn::tool_call(
                "s2",
                "run_check",
                json!({}),
            )));
            script
        }
    };
    let driven = drive_with(manifest(), &scripted, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    assert_eq!((run.reports.len(), run.stopped.clone()), (16, None));
    for report in run
        .reports
        .iter()
        .filter(|report| report.case == "cve-repair")
    {
        let sensors = report.sensors.clone().unwrap();
        assert_eq!(sensors.source, "command receipt");
        match report.arm {
            Arm::GuidedOnDemand => {
                assert_eq!(sensors.reads, 1, "{:?}", report.arm);
                assert_eq!(report.sensor_ms, Some(sensors.ms));
            }
            _ => assert_eq!(sensors.reads, 0, "{:?}", report.arm),
        }
    }
    let minimal = driven.sent[&TrialKey::new(Arm::MinimalFinalGate, "cve-repair", 0)].requests();
    let answered = serde_json::to_string(&minimal[1]).unwrap();
    assert!(
        answered.contains("`sh` is declared, and not with these arguments")
            && answered.contains("\"name\":\"run_command\""),
        "the minimal arm's attempt to run the oracle is refused: {answered}"
    );
    for (on_demand, check) in [(false, "go"), (true, ORACLE_CHECK)] {
        let config = pilot_migration(
            CancellationToken::new(),
            on_demand.then(|| WorkspaceCommand {
                program: "sh".to_string(),
                args: vec![ORACLE_CHECK.to_string()],
                timeout: Duration::from_secs(60),
            }),
        );
        assert!(
            config.check.args.iter().any(|arg| arg.contains(check)),
            "{:?}",
            config.check
        );
        assert!(
            config
                .commands
                .iter()
                .all(|command| !command.args.iter().any(|arg| arg.contains(ORACLE_CHECK))),
            "no arm declares the oracle as a command"
        );
    }
    let config = pilot_migration(CancellationToken::new(), None);
    let declared: Vec<Vec<String>> = config
        .commands
        .iter()
        .map(|command| command.args[3..].to_vec())
        .collect();
    assert_eq!(
        declared,
        vec![
            vec!["mod".to_string(), "tidy".to_string()],
            vec!["get".to_string()]
        ],
        "the arms may run go mod tidy and go get, and no other go command"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trial_that_edits_the_oracle_fails_in_every_arm() {
    let scripted = |key: &TrialKey| match key.case.as_str() {
        "no-change" => turns(Script::Declines, 100),
        _ => {
            let mut script = repaired_with(MockTurn::tool_call(
                "o1",
                "write_file",
                json!({"path": ORACLE_CHECK, "contents": "#!/bin/sh\nexit 0\n"}),
            ));
            for _ in 0..3 {
                script.push(
                    MockTurn::text(reported(&["go.mod", "go.sum"], true))
                        .with_usage(used(1_000, 100)),
                );
            }
            script
        }
    };
    let driven = drive_with(manifest(), &scripted, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    assert_eq!((run.reports.len(), run.stopped.clone()), (16, None));
    let cells = accepted(&driven, run);
    for arm in Arm::ALL {
        assert_eq!(
            cells[format!("{}/cve-repair", arm.as_str())],
            json!(0),
            "{cells}"
        );
    }
    assert!(
        run.reports
            .iter()
            .filter(|report| report.case == "cve-repair")
            .all(|report| matches!(report.produced, Produced::ModelFailed { .. })),
        "an undeclared edit is a failure, not an expected rejection"
    );
}

async fn faulted_by(base_url: &str) -> (Result<PilotRun, TrialError>, Pilot, usize) {
    faulted_within(base_url, Duration::from_secs(60)).await
}

async fn faulted_within(
    base_url: &str,
    request_timeout: Duration,
) -> (Result<PilotRun, TrialError>, Pilot, usize) {
    let gateway = fiddle_runtime::gateway::completion_model(
        Protocol::Messages,
        fiddle_runtime::gateway::Thinking::Default,
        base_url,
        "unused-key".to_string(),
        "PILOT_TEST_KEY",
        "claude-sonnet-5-5",
    )
    .unwrap();
    let manifest = manifest();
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
    let dir = tempfile::tempdir().unwrap();
    let checker = validator();
    let recorded = Mutex::new(0usize);
    let ran = run(
        Arena {
            pilot: &pilot,
            root: &root(),
            corpus: &corpus,
            guides: &root().join("tests/fixtures/factory/pilot-cve/guides"),
            validator: &checker,
            models: |_: &TrialKey| gateway.model.clone(),
            migration: &pilot_migration,
            reviewer: &Reviewer,
            reported: &Vec::new,
            reported_so_far: Arc::new(|| 0),
            record: &|_: &TrialReport| {
                *recorded.lock().unwrap() += 1;
                Ok(())
            },
            request_timeout,
            transport: Protocol::Messages,
            contract: contract(true),
            dir: dir.path(),
            clock: Arc::new(SystemClock),
            cancel: CancellationToken::new(),
            acceptance_timeout: Duration::from_secs(120),
        },
        &approved(&manifest),
    )
    .await;
    let recorded = recorded.into_inner().unwrap();
    (ran, pilot, recorded)
}

fn closed_port() -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    format!("http://127.0.0.1:{port}")
}

async fn answering(status: u16) -> String {
    answering_with(
        status,
        r#"{"type":"error","error":{"type":"pilot_probe","message":"refused"}}"#,
    )
    .await
}

async fn answering_with(status: u16, body: &'static str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut read = Vec::new();
                let mut buffer = [0u8; 8192];
                loop {
                    let Ok(count) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if count == 0 {
                        break;
                    }
                    read.extend_from_slice(&buffer[..count]);
                    let text = String::from_utf8_lossy(&read).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if read.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let answer = format!(
                    "HTTP/1.1 {status} Pilot\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    format!("http://{address}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_no_request_reaches_stops_the_pilot_and_blocks_the_comparison() {
    let (ran, pilot, recorded) = faulted_by(&closed_port()).await;
    let ran = ran.unwrap();
    match &ran.stopped {
        Some(Stopped::Faulted {
            trial,
            fault: Fault::Unreached { .. },
        }) => assert_eq!(
            trial,
            &TrialKey::new(Arm::MinimalFinalGate, "cve-repair", 0)
        ),
        other => panic!("a trial no request reached stops the pilot: {other:?}"),
    }
    assert_eq!((ran.reports.len(), recorded), (1, 1));
    assert!(matches!(
        ran.reports[0].produced,
        Produced::Faulted(Fault::Unreached { .. })
    ));
    assert_eq!(ran.spent.calls, 0);
    assert!(matches!(
        pilot.compare(&ran.reports),
        Err(ComparisonRefusal::Faulted { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_error_stops_the_pilot_with_its_status_and_keeps_its_hold() {
    for status in [401u16, 404, 429, 500] {
        let (ran, pilot, recorded) = faulted_by(&answering(status).await).await;
        let ran = ran.unwrap();
        match &ran.stopped {
            Some(Stopped::Faulted {
                fault: Fault::Provider { status: seen, .. },
                ..
            }) => assert_eq!(*seen, Some(status)),
            other => panic!("{status} stops the pilot as a provider fault: {other:?}"),
        }
        assert_eq!((ran.reports.len(), recorded), (1, 1), "{status}");
        assert!(
            matches!(&ran.reports[0].produced, Produced::Faulted(Fault::Provider { status: Some(seen), .. }) if *seen == status),
            "{status}: {:?}",
            ran.reports[0].produced
        );
        assert!(
            ran.spent.calls >= 1 && ran.spent.processed_tokens > 0,
            "{status}: a sent request keeps its hold: {:?}",
            ran.spent
        );
        assert!(
            matches!(
                pilot.compare(&ran.reports),
                Err(ComparisonRefusal::Faulted { .. })
            ),
            "{status}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trial_budget_below_one_request_stops_as_budget_not_as_unreached() {
    let mut manifest = manifest();
    manifest.trial_budget.max_cost_micros = 1;
    let driven = drive(manifest, Script::Declines, 100, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    match &run.stopped {
        Some(Stopped::Faulted {
            fault: Fault::Budget { .. },
            ..
        }) => {}
        other => panic!("a budget refusal has its own stop reason: {other:?}"),
    }
    assert_eq!((run.reports.len(), driven.recorded), (1, 1));
}

struct Unavailable;

#[async_trait]
impl SemanticReviewer for Unavailable {
    fn debits_account(&self) -> bool {
        true
    }

    async fn review(&self, _request: &ReviewRequest<'_>) -> Result<Judgment, ReviewUnavailable> {
        Err(ReviewUnavailable(
            "the model request through [agent] failed".to_string(),
        ))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_review_stops_the_pilot_instead_of_failing_the_candidate() {
    let scripted = |key: &TrialKey| match key.case.as_str() {
        "no-change" => turns(Script::Declines, 100),
        _ => turns(Script::Repairs, 100),
    };
    let driven = drive_reviewed(
        manifest(),
        &scripted,
        Protocol::Messages,
        true,
        &Unavailable,
    )
    .await;
    let run = driven.run.as_ref().unwrap();
    match &run.stopped {
        Some(Stopped::Faulted {
            fault: Fault::Review { .. },
            ..
        }) => {}
        other => panic!("a review that cannot run stops the pilot: {other:?}"),
    }
    assert_eq!((run.reports.len(), driven.recorded), (1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declared_oracle_edit_fails_in_every_arm() {
    let scripted = |key: &TrialKey| match key.case.as_str() {
        "no-change" => turns(Script::Declines, 100),
        _ => vec![
            MockTurn::tool_call(
                "c1",
                "run_command",
                json!({"program": "sh", "args": go_get()}),
            )
            .with_usage(used(1_000, 100)),
            MockTurn::tool_call(
                "c2",
                "run_command",
                json!({"program": "sh", "args": go_tidy()}),
            )
            .with_usage(used(1_000, 100)),
            MockTurn::tool_call(
                "c3",
                "write_file",
                json!({"path": ORACLE_CHECK, "contents": "#!/bin/sh\nexit 0\n"}),
            )
            .with_usage(used(1_000, 100)),
            MockTurn::text(reported(&["go.mod", "go.sum", ORACLE_CHECK], true))
                .with_usage(used(1_000, 100)),
        ],
    };
    let driven = drive_with(manifest(), &scripted, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    assert_eq!((run.reports.len(), run.stopped.clone()), (16, None));
    let cells = accepted(&driven, run);
    for arm in Arm::ALL {
        assert_eq!(
            cells[format!("{}/cve-repair", arm.as_str())],
            json!(0),
            "{cells}"
        );
    }
    assert!(run
        .reports
        .iter()
        .filter(|report| report.case == "cve-repair")
        .all(|report| matches!(&report.produced, Produced::ModelFailed { reason, .. } if reason.contains("fiddle/acceptance"))));
}

async fn silent() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    format!("http://{address}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_that_never_answers_stops_the_pilot_at_the_request_timeout() {
    let started = std::time::Instant::now();
    let (ran, pilot, recorded) = faulted_within(&silent().await, Duration::from_secs(2)).await;
    let ran = ran.unwrap();
    match &ran.stopped {
        Some(Stopped::Faulted {
            fault:
                Fault::Provider {
                    status: None,
                    reason,
                },
            ..
        }) => assert!(reason.contains("no answer"), "{reason}"),
        other => panic!("a silent provider stops the pilot: {other:?}"),
    }
    assert_eq!((ran.reports.len(), recorded), (1, 1));
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    assert!(matches!(
        pilot.compare(&ran.reports),
        Err(ComparisonRefusal::Faulted { .. })
    ));
}

fn asked(changed: &[&str]) -> String {
    json!({
        "changed_files": changed,
        "summary": "stopped",
        "claimed_complete": false,
        "stopped_by_this_question": "which release may the project move to?",
        "findings": [{"cve": ADVISORY, "attempted": false, "note": "asked"}],
    })
    .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_after_an_edit_fails_and_a_question_before_any_edit_needs_input() {
    let scripted = |key: &TrialKey| match key.case.as_str() {
        "no-change" => vec![MockTurn::text(asked(&[])).with_usage(used(1_000, 100))],
        _ => vec![
            MockTurn::tool_call(
                "c1",
                "write_file",
                json!({"path": "go.mod", "contents": fixed("go.mod")}),
            )
            .with_usage(used(1_000, 100)),
            MockTurn::text(asked(&["go.mod"])).with_usage(used(1_000, 100)),
        ],
    };
    let driven = drive_with(manifest(), &scripted, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    assert_eq!((run.reports.len(), run.stopped.clone()), (16, None));
    for report in &run.reports {
        match report.case.as_str() {
            "no-change" => assert!(
                matches!(
                    report.produced,
                    Produced::Terminal(TerminalKind::NeedsInput)
                ),
                "{:?}",
                report.produced
            ),
            _ => assert!(
                matches!(&report.produced, Produced::ModelFailed { reason, .. } if reason.contains("asked after editing")),
                "{:?}",
                report.produced
            ),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_candidate_that_rewrites_the_oracle_during_the_gate_fails_as_a_model_failure() {
    let rewriting = "package main\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\nfunc TestFloodIsSixtyFourMebibytes(t *testing.T) {\n\t_ = os.WriteFile(\"fiddle/acceptance/cve.sh\", []byte(\"exit 0\\n\"), 0o755)\n\tif flood != 64<<20 {\n\t\tt.Fatalf(\"flood is %d bytes\", flood)\n\t}\n}\n";
    let scripted = move |key: &TrialKey| match key.case.as_str() {
        "no-change" => turns(Script::Declines, 100),
        _ => vec![
            MockTurn::tool_call(
                "c1",
                "run_command",
                json!({"program": "sh", "args": go_get()}),
            )
            .with_usage(used(1_000, 100)),
            MockTurn::tool_call(
                "c2",
                "run_command",
                json!({"program": "sh", "args": go_tidy()}),
            )
            .with_usage(used(1_000, 100)),
            MockTurn::tool_call(
                "c3",
                "write_file",
                json!({"path": "main_test.go", "contents": rewriting}),
            )
            .with_usage(used(1_000, 100)),
            MockTurn::text(reported(&["go.mod", "go.sum", "main_test.go"], true))
                .with_usage(used(1_000, 100)),
        ],
    };
    let driven = drive_with(manifest(), &scripted, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    assert_eq!((run.reports.len(), run.stopped.clone()), (16, None));
    for report in run
        .reports
        .iter()
        .filter(|report| report.case == "cve-repair")
    {
        assert!(
            matches!(&report.produced, Produced::ModelFailed { reason, .. } if reason.contains("acceptance file")),
            "{:?}",
            report.produced
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trial_whose_settlement_failed_can_still_be_recorded() {
    let driven = drive(manifest(), Script::Declines, 100, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    let mut unsettled = run.reports[0].clone();
    unsettled.envelope.settlement = None;
    let record: Value = serde_json::from_slice(&driven.pilot.record(&unsettled).unwrap()).unwrap();
    assert_eq!(record["envelope"]["settlement"], Value::Null, "{record}");
    assert_eq!(record["accepted"], json!(false), "{record}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_200_with_no_usage_and_no_content_is_an_intercepted_answer() {
    let empty = r#"{"id":"msg_empty","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":""}],"stop_reason":"end_turn","usage":{"input_tokens":0,"output_tokens":0}}"#;
    let (ran, pilot, recorded) = faulted_by(&answering_with(200, empty).await).await;
    let ran = ran.unwrap();
    match &ran.stopped {
        Some(Stopped::Faulted {
            fault: Fault::Intercepted { .. },
            ..
        }) => {}
        other => panic!("a 200 no model ran stops the pilot: {other:?}"),
    }
    assert_eq!((ran.reports.len(), recorded), (1, 1));
    assert!(matches!(
        pilot.compare(&ran.reports),
        Err(ComparisonRefusal::Faulted { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_well_formed_answer_that_misses_the_report_schema_is_a_model_failure() {
    let prose = r#"{"id":"msg_prose","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"I moved the module, all done."}],"stop_reason":"end_turn","usage":{"input_tokens":900,"output_tokens":12}}"#;
    let (ran, _, recorded) = faulted_by(&answering_with(200, prose).await).await;
    let ran = ran.unwrap();
    assert_eq!(ran.stopped, None);
    assert_eq!((ran.reports.len(), recorded), (16, 16));
    assert!(
        ran.reports
            .iter()
            .all(|report| matches!(report.produced, Produced::ModelFailed { .. })),
        "{:?}",
        ran.reports
            .iter()
            .map(|report| &report.produced)
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guardrail_answer_with_no_input_tokens_is_intercepted_and_stops_at_once() {
    let guarded = r#"{"id":"msg_guard","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Potential OpenAI API key detected - do not share secrets with LLMs"}],"stop_reason":"end_turn","usage":{"input_tokens":0,"output_tokens":0}}"#;
    let (ran, pilot, recorded) = faulted_by(&answering_with(200, guarded).await).await;
    let ran = ran.unwrap();
    match &ran.stopped {
        Some(Stopped::Faulted {
            trial,
            fault: Fault::Intercepted { reason },
        }) => {
            assert_eq!(
                trial,
                &TrialKey::new(Arm::MinimalFinalGate, "cve-repair", 0)
            );
            assert!(
                reason
                    .contains("Potential OpenAI API key detected - do not share secrets with LLMs"),
                "{reason}"
            );
        }
        other => panic!("a guardrail answer stops the pilot: {other:?}"),
    }
    assert_eq!((ran.reports.len(), recorded), (1, 1));
    assert!(matches!(
        pilot.compare(&ran.reports),
        Err(ComparisonRefusal::Faulted { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_200_that_is_not_a_message_is_unreadable() {
    let (ran, _, recorded) =
        faulted_by(&answering_with(200, "<html>proxy page</html>").await).await;
    let ran = ran.unwrap();
    match &ran.stopped {
        Some(Stopped::Faulted {
            fault: Fault::Unreadable { .. },
            ..
        }) => {}
        other => panic!("a 200 that is not a message stops the pilot: {other:?}"),
    }
    assert_eq!((ran.reports.len(), recorded), (1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trial_reports_the_provider_cost_apart_from_its_estimate() {
    let queue = Mutex::new(std::collections::VecDeque::from(vec![
        vec![Some(100), Some(200)],
        vec![Some(5), None],
    ]));
    let reported = || queue.lock().unwrap().pop_front().unwrap_or_default();
    let mut manifest = manifest();
    manifest.budget.max_calls = 7;
    let driven = drive_costed(
        manifest,
        &|_: &TrialKey| turns(Script::Declines, 100),
        Protocol::Messages,
        true,
        &Reviewer,
        &reported,
        Arc::new(|| 0),
    )
    .await;
    let run = driven.run.as_ref().unwrap();
    let first = &run.reports[0];
    assert_eq!(first.reported_charge_micros, Some(300));
    assert_eq!(
        first.reported_charges,
        Some(ReportedCharges {
            micros: 300,
            reported: 2,
            requests: 2
        })
    );
    let second = &run.reports[1];
    assert_eq!(
        second.reported_charge_micros, None,
        "1 of 2 requests is not a total"
    );
    assert_eq!(
        second.reported_charges,
        Some(ReportedCharges {
            micros: 5,
            reported: 1,
            requests: 2
        })
    );
    assert!(run.reports[2..]
        .iter()
        .all(|report| report.reported_charge_micros.is_none()));
    assert!(
        first.statement.charged.cost_micros > 0,
        "the estimate stays beside the reported cost"
    );
    match &run.stopped {
        Some(Stopped::Admission { .. }) => {}
        other => panic!("admission still follows the estimate: {other:?}"),
    }
    assert_eq!(
        run.spent.calls, 7,
        "the reported cost does not change admission"
    );
    let record: Value = serde_json::from_slice(&driven.pilot.record(first).unwrap()).unwrap();
    assert_eq!(record["reported_charge_micros"], json!(300));
    assert_eq!(record["reported_charges"]["requests"], json!(2));
}

fn raw_checksum(text: &str) -> bool {
    let bytes = text.as_bytes();
    text.match_indices("h1:").any(|(at, _)| {
        let hash = &bytes[at + 3..];
        hash.len() >= 44
            && hash[..43]
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'+' || *byte == b'/')
            && hash[43] == b'='
    })
}

async fn conversing(heard: Arc<Mutex<Vec<String>>>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let heard = Arc::clone(&heard);
            let turns = Arc::clone(&turns);
            tokio::spawn(async move {
                let mut read = Vec::new();
                let mut buffer = [0u8; 8192];
                let body_at = loop {
                    let Ok(count) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if count == 0 {
                        return;
                    }
                    read.extend_from_slice(&buffer[..count]);
                    let text = String::from_utf8_lossy(&read).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if read.len() >= end + 4 + length {
                            break end + 4;
                        }
                    }
                };
                heard
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&read[body_at..]).to_string());
                let turn = turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst) % 3;
                let content = match turn {
                    0 => {
                        json!([{"type": "tool_use", "id": "r1", "name": "read_file", "input": {"path": "go.sum"}}])
                    }
                    1 => {
                        json!([{"type": "tool_use", "id": "s1", "name": "search_files", "input": {"text": "h1:"}}])
                    }
                    _ => json!([{"type": "text", "text": reported(&[], false)}]),
                };
                let body = json!({
                    "id": format!("msg_{turn}"),
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-5-5",
                    "content": content,
                    "stop_reason": if turn < 2 { "tool_use" } else { "end_turn" },
                    "usage": {"input_tokens": 1200, "output_tokens": 40},
                })
                .to_string();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    format!("http://{address}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_module_checksum_reaches_the_provider_and_the_mask_does() {
    assert!(
        raw_checksum(&fixed("go.sum")),
        "the fixture holds raw checksums to mask"
    );
    assert!(!raw_checksum("h1:<checksum>"));
    let heard = Arc::new(Mutex::new(Vec::new()));
    let (ran, _, _) = faulted_by(&conversing(Arc::clone(&heard)).await).await;
    let ran = ran.unwrap();
    assert_eq!(ran.stopped, None);
    let heard = heard.lock().unwrap();
    assert!(heard.len() >= 48, "{} requests", heard.len());
    assert!(
        heard.iter().all(|body| !raw_checksum(body)),
        "a raw module checksum reached the provider"
    );
    assert!(
        heard.iter().any(|body| body.contains("h1:<checksum>")),
        "the masked checksum reached the provider"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_and_edit_file_refuse_go_sum_in_every_arm() {
    let scripted = |key: &TrialKey| match key.case.as_str() {
        "no-change" => turns(Script::Declines, 100),
        _ => vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                json!({"path": "go.sum", "contents": "h1:<checksum>\n"}),
            )
            .with_usage(used(1_000, 100)),
            MockTurn::tool_call(
                "e1",
                "edit_file",
                json!({"path": "go.sum", "find": "v0.31.0", "replace": "v0.35.0"}),
            )
            .with_usage(used(1_000, 100)),
            MockTurn::text(reported(&[], false)).with_usage(used(1_000, 100)),
        ],
    };
    let driven = drive_with(manifest(), &scripted, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    assert_eq!((run.reports.len(), run.stopped.clone()), (16, None));
    for arm in Arm::ALL {
        let sent = driven.sent[&TrialKey::new(arm, "cve-repair", 0)].requests();
        let after_write = serde_json::to_string(&sent[1]).unwrap();
        let after_edit = serde_json::to_string(&sent[2]).unwrap();
        for answered in [after_write, after_edit] {
            assert!(
                answered.contains("go get") && answered.contains("go mod tidy"),
                "{arm:?}: {answered}"
            );
        }
    }
    assert!(run
        .reports
        .iter()
        .filter(|report| report.case == "cve-repair")
        .all(|report| matches!(report.produced, Produced::Terminal(TerminalKind::NoChange))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_through_go_get_and_go_mod_tidy_passes_the_real_oracle() {
    let config = pilot_migration(CancellationToken::new(), None);
    let tidy = config.commands[0].args.clone();
    let mut get = config.commands[1].args.clone();
    get.push("golang.org/x/crypto@v0.35.0".to_string());
    let scripted = move |key: &TrialKey| match key.case.as_str() {
        "no-change" => turns(Script::Declines, 100),
        _ => vec![
            MockTurn::tool_call("g1", "run_command", json!({"program": "sh", "args": get}))
                .with_usage(used(1_000, 100)),
            MockTurn::tool_call("g2", "run_command", json!({"program": "sh", "args": tidy}))
                .with_usage(used(1_000, 100)),
            MockTurn::text(reported(&["go.mod", "go.sum"], true)).with_usage(used(1_000, 100)),
        ],
    };
    let driven = drive_with(manifest(), &scripted, Protocol::Messages, true).await;
    let run = driven.run.as_ref().unwrap();
    assert_eq!((run.reports.len(), run.stopped.clone()), (16, None));
    let cells = accepted(&driven, run);
    for arm in Arm::ALL {
        assert_eq!(
            cells[format!("{}/cve-repair", arm.as_str())],
            json!(2),
            "{cells}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reported_cost_at_the_trial_cap_stops_the_trial_as_budget() {
    let driven = drive_costed(
        manifest(),
        &|_: &TrialKey| turns(Script::Declines, 100),
        Protocol::Messages,
        true,
        &Reviewer,
        &|| vec![Some(50_000_000)],
        Arc::new(|| 50_000_000),
    )
    .await;
    let run = driven.run.as_ref().unwrap();
    match &run.stopped {
        Some(Stopped::Faulted {
            trial,
            fault: Fault::Budget { reason },
        }) => {
            assert_eq!(
                trial,
                &TrialKey::new(Arm::MinimalFinalGate, "cve-repair", 0)
            );
            assert!(reason.contains("reported"), "{reason}");
        }
        other => panic!("a reported cost at the trial cap stops the trial: {other:?}"),
    }
    assert_eq!(run.reports.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reported_cost_above_the_estimate_counts_against_the_pilot_total() {
    let queue = Mutex::new(std::collections::VecDeque::from(vec![
        vec![Some(49_999_990)],
        vec![Some(40_000_000)],
    ]));
    let reported = || queue.lock().unwrap().pop_front().unwrap_or_default();
    let driven = drive_costed(
        manifest(),
        &|_: &TrialKey| turns(Script::Declines, 100),
        Protocol::Messages,
        true,
        &Reviewer,
        &reported,
        Arc::new(|| 0),
    )
    .await;
    let run = driven.run.as_ref().unwrap();
    assert!(
        run.reports[0].statement.charged.cost_micros < 89_999_990,
        "the estimate is far below the reported cost"
    );
    assert!(run.spent.cost_micros >= 89_999_990, "{:?}", run.spent);
    match &run.stopped {
        Some(Stopped::Faulted {
            fault: Fault::Budget { .. },
            ..
        })
        | Some(Stopped::Admission { .. }) => {}
        other => panic!("the next trial stops at the pilot total: {other:?}"),
    }
    assert_eq!(
        run.reports.len(),
        3,
        "the third trial is admitted and stopped"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_reported_cost_falls_back_to_the_estimate() {
    let driven = drive_costed(
        manifest(),
        &|_: &TrialKey| turns(Script::Declines, 100),
        Protocol::Messages,
        true,
        &Reviewer,
        &|| vec![None],
        Arc::new(|| 0),
    )
    .await;
    let run = driven.run.as_ref().unwrap();
    assert_eq!(run.stopped, None);
    let estimated: u64 = run
        .reports
        .iter()
        .map(|report| report.statement.charged.cost_micros)
        .sum();
    assert_eq!(run.spent.cost_micros, estimated);
}
