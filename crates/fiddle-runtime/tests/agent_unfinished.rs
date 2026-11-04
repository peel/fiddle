mod fixture;

use fiddle_runtime::agent::{
    attempt_briefed, AgentBudget, AgentError, Brief, Declarations, Held, RepairReport, ToolHost,
    ToolReceipts,
};
use fiddle_runtime::core::AttemptId;
use fiddle_runtime::workspace::{Workspace, WorkspaceCommand};
use fiddle_runtime::Redaction;
use rig_core::test_utils::{MockCompletionModel, MockTurn};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const EDITED: &str = "pub fn f() -> u8 { 1 }\n";

const QUESTION: &str = "which of the two helpers does the review mean";

fn host() -> (ToolHost, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let repo = fixture::trivial_repo(dir.path());
    let cancel = CancellationToken::new();
    let workspace = Workspace::create(
        &repo,
        &dir.path().join("ws"),
        &AttemptId("01JQZX0000000000000000001".to_string()),
        cancel.clone(),
    )
    .expect("a workspace");
    let host = ToolHost {
        workspace: Arc::new(workspace),
        cancel,
        check: WorkspaceCommand {
            program: "git".to_string(),
            args: vec!["rev-parse".to_string(), "--is-inside-work-tree".to_string()],
            timeout: Duration::from_secs(30),
        },
        commands: Arc::new(Vec::new()),
        command_timeout: Duration::from_secs(30),
        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
    };
    (host, dir)
}

fn budget() -> AgentBudget {
    AgentBudget {
        max_turns: 40,
        max_tokens: 4096,
        max_tokens_total: None,
        deadline: Duration::from_secs(60),
        max_changed_files: 16,
        tool_timeout: Duration::from_secs(60),
    }
}

fn declared_without_changing() -> MockTurn {
    MockTurn::text(
        json!({
            "changed_files": ["src/lib.rs"],
            "summary": "added the line the review asked for",
            "claimed_complete": true,
            "commit_message": null,
            "findings": [],
            "quoted_from_a_comment": null,
            "stopped_by_this_question": null,
        })
        .to_string(),
    )
}

fn not_yet_applied() -> MockTurn {
    MockTurn::text(
        json!({
            "changed_files": [],
            "claimed_complete": false,
            "commit_message": null,
            "findings": [],
            "quoted_from_a_comment": null,
            "stopped_by_this_question": null,
            "summary": "I reported src/lib.rs as changed but had not actually applied the edit yet. Applying it now.",
        })
        .to_string(),
    )
}

fn edit() -> MockTurn {
    MockTurn::tool_call(
        "c2",
        "write_file",
        json!({"path": "src/lib.rs", "contents": EDITED}),
    )
}

fn reported_edit() -> MockTurn {
    MockTurn::text(
        json!({
            "changed_files": ["src/lib.rs"],
            "summary": "added the line the review asked for",
            "claimed_complete": true,
        })
        .to_string(),
    )
}

fn stopped_by_a_question() -> MockTurn {
    MockTurn::text(
        json!({
            "changed_files": [],
            "summary": "the review can mean either helper, so this attempt wrote nothing",
            "claimed_complete": false,
            "stopped_by_this_question": QUESTION,
        })
        .to_string(),
    )
}

async fn attempted(
    turns: Vec<MockTurn>,
) -> (
    Result<RepairReport, AgentError>,
    usize,
    String,
    tempfile::TempDir,
) {
    attempted_showing(turns, &[]).await
}

async fn attempted_showing(
    turns: Vec<MockTurn>,
    shown: &[&str],
) -> (
    Result<RepairReport, AgentError>,
    usize,
    String,
    tempfile::TempDir,
) {
    let (host, dir) = host();
    let model = MockCompletionModel::new(turns);
    let outcome = attempt_briefed(
        model.clone(),
        &Redaction::of("sk-mock-unfinished-must-not-appear-7a2c"),
        host.clone(),
        budget(),
        Brief {
            preamble: "make the change the review asks for",
            task: "add the line the review asks for to src/lib.rs",
        },
        Held {
            shown,
            declarations: Declarations::held(&host.workspace, &[]),
            described: false,
        },
        None,
    )
    .await;
    let contents = std::fs::read_to_string(host.workspace.root().join("src/lib.rs")).unwrap();
    (outcome, model.requests().len(), contents, dir)
}

#[tokio::test]
async fn a_reply_that_has_not_applied_the_edit_after_a_refused_report_is_returned_and_the_edit_lands(
) {
    let (outcome, requests, contents, _dir) = attempted(vec![
        MockTurn::tool_call("c1", "read_file", json!({"path": "src/lib.rs"})),
        declared_without_changing(),
        not_yet_applied(),
        edit(),
        reported_edit(),
    ])
    .await;

    let report = outcome.expect("the attempt continues to the edit and its report");
    assert_eq!(report.changed_files, vec!["src/lib.rs".to_string()]);
    assert!(report.claimed_complete);
    assert_eq!(contents, EDITED, "the edit the model promised must land");
    assert_eq!(
        requests, 5,
        "five paid model calls: read, two returned replies, edit, report"
    );
}

#[tokio::test]
async fn a_model_that_keeps_replying_unfinished_ends_with_a_typed_refusal_once_the_returns_are_spent(
) {
    let (outcome, requests, contents, _dir) = attempted(vec![
        declared_without_changing(),
        not_yet_applied(),
        not_yet_applied(),
    ])
    .await;

    match outcome {
        Err(AgentError::Protocol { reason }) => {
            assert!(
                reason.contains("ended its attempt without finishing"),
                "the reason must name the unfinished reply: {reason}"
            );
            assert!(
                reason.contains("after 2 of its turns were returned")
                    && reason.contains("the unfinished rule"),
                "the reason must name the spent returns: {reason}"
            );
        }
        other => {
            panic!("an unfinished reply past the returns must be a protocol refusal: {other:?}")
        }
    }
    assert_eq!(requests, 3, "no paid call after the returns are spent");
    assert_ne!(contents, EDITED, "nothing was edited");
}

#[tokio::test]
async fn a_question_after_a_refused_report_still_ends_the_attempt() {
    let (outcome, requests, contents, _dir) =
        attempted(vec![declared_without_changing(), stopped_by_a_question()]).await;

    let report = outcome.expect("a stopping question is a final answer");
    assert_eq!(report.question(), Some(QUESTION));
    assert!(report.changed_files.is_empty());
    assert_eq!(requests, 2);
    assert_ne!(contents, EDITED);
}

#[tokio::test]
async fn a_decline_that_accounts_for_a_finding_after_a_refused_report_still_ends_the_attempt() {
    let declined = MockTurn::text(
        json!({
            "changed_files": [],
            "summary": "clearing this needs a major bump I am not confident in",
            "claimed_complete": false,
            "findings": [{"cve": "CVE-2026-0001", "attempted": false, "note": "I changed nothing"}],
        })
        .to_string(),
    );
    let (outcome, requests, contents, _dir) =
        attempted(vec![declared_without_changing(), declined]).await;

    let report = outcome.expect("a decline that names its finding is a final answer");
    assert_eq!(report.findings.len(), 1);
    assert!(!report.findings[0].attempted);
    assert_eq!(requests, 2);
    assert_ne!(contents, EDITED);
}

const SHOWN: &str = "CVE-2026-0001";

fn disposed(attempted: bool, note: &str) -> serde_json::Value {
    json!([{"cve": SHOWN, "attempted": attempted, "note": note}])
}

fn declared_without_changing_the_advisory() -> MockTurn {
    MockTurn::text(
        json!({
            "changed_files": ["src/lib.rs"],
            "summary": "applied the bump the advisory needs",
            "claimed_complete": true,
            "findings": disposed(true, "the bump clears it"),
        })
        .to_string(),
    )
}

#[tokio::test]
async fn a_reply_that_has_not_applied_the_edit_is_returned_even_when_it_accounts_for_the_advisory()
{
    let not_yet_applied_but_attempted = MockTurn::text(
        json!({
            "changed_files": [],
            "summary": "I had not applied the edit yet. Applying it now.",
            "claimed_complete": false,
            "findings": disposed(true, "applying the bump now"),
        })
        .to_string(),
    );
    let reported = MockTurn::text(
        json!({
            "changed_files": ["src/lib.rs"],
            "summary": "applied the bump the advisory needs",
            "claimed_complete": true,
            "findings": disposed(true, "the bump clears it"),
        })
        .to_string(),
    );
    let (outcome, requests, contents, _dir) = attempted_showing(
        vec![
            declared_without_changing_the_advisory(),
            not_yet_applied_but_attempted,
            edit(),
            reported,
        ],
        &[SHOWN],
    )
    .await;

    let report = outcome.expect("the attempt continues to the edit and its report");
    assert_eq!(report.changed_files, vec!["src/lib.rs".to_string()]);
    assert_eq!(contents, EDITED, "the edit the model promised must land");
    assert_eq!(
        requests, 4,
        "four paid model calls: two returned replies, edit, report"
    );
}

#[tokio::test]
async fn a_decline_of_every_shown_advisory_after_a_refused_report_still_ends_the_attempt() {
    let declined = MockTurn::text(
        json!({
            "changed_files": [],
            "summary": "clearing this needs a major bump I am not confident in",
            "claimed_complete": false,
            "findings": disposed(false, "I changed nothing"),
        })
        .to_string(),
    );
    let (outcome, requests, contents, _dir) = attempted_showing(
        vec![declared_without_changing_the_advisory(), declined],
        &[SHOWN],
    )
    .await;

    let report = outcome.expect("a decline of every shown advisory is a final answer");
    assert!(report.findings.iter().all(|finding| !finding.attempted));
    assert_eq!(requests, 2);
    assert_ne!(contents, EDITED);
}

#[tokio::test]
async fn a_first_reply_that_changes_nothing_ends_the_attempt_when_nothing_was_returned() {
    let (outcome, requests, contents, _dir) = attempted(vec![not_yet_applied()]).await;

    let report = outcome.expect("with no returned declaration, an empty first reply is final");
    assert!(report.changed_files.is_empty());
    assert_eq!(requests, 1, "nothing was returned, so no second paid call");
    assert_ne!(contents, EDITED);
}
