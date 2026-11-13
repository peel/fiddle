use std::path::Path;

use fiddle_runtime::capture::Capture;
use fiddle_runtime::gateway::captured_messages_model;
use rig_core::completion::CompletionModel;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KEY: &str = "sk-capture-sentinel-must-never-be-written-7d2c";

async fn echoing() -> String {
    echoing_with("").await
}

async fn echoing_with(extra: &'static str) -> String {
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
                let heard = String::from_utf8_lossy(&read).to_string();
                let body = serde_json::json!({
                    "id": "msg_capture",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-5-5",
                    "content": [{"type": "text", "text": heard}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 3, "output_tokens": 2},
                })
                .to_string();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nset-cookie: session={KEY}\r\nx-litellm-model: claude-sonnet-5-5\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    format!("http://{address}")
}

fn written(dir: &Path) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&path).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn a_capture_keeps_each_exchange_and_never_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let capture = Capture::new(dir.path(), KEY).unwrap();
    capture.label("minimal_final_gate-cve-repair-0");
    let model = captured_messages_model(
        &echoing().await,
        KEY.to_string(),
        "PILOT_CAPTURE_KEY",
        "claude-sonnet-5-5",
        Some(capture.clone()),
    )
    .unwrap()
    .0;
    let request = model
        .completion_request("pilot-capture-question")
        .max_tokens(16)
        .build();
    let answered = model.completion(request).await.unwrap();
    assert!(
        format!("{:?}", answered.choice).contains("x-api-key")
            || format!("{:?}", answered.choice).contains(KEY),
        "the fake gateway echoes the key, so the capture has something to scrub"
    );
    let files = written(dir.path());
    let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "minimal_final_gate-cve-repair-0-000-request.json",
            "minimal_final_gate-cve-repair-0-000-response.json"
        ]
    );
    for (name, text) in &files {
        assert!(!text.contains(KEY), "{name} holds the key: {text}");
        assert!(
            !text.to_ascii_lowercase().contains("set-cookie"),
            "{name} keeps a cookie header"
        );
    }
    let request: serde_json::Value = serde_json::from_str(&files[0].1).unwrap();
    assert!(request["body"]
        .as_str()
        .unwrap()
        .contains("pilot-capture-question"));
    let response: serde_json::Value = serde_json::from_str(&files[1].1).unwrap();
    assert_eq!(response["status"], 200);
    assert_eq!(response["headers"]["x-litellm-model"], "claude-sonnet-5-5");
    assert!(response["body"].as_str().unwrap().contains("msg_capture"));
}

async fn reported_by(extra: &'static str) -> Vec<Option<u64>> {
    let (model, costs) = captured_messages_model(
        &echoing_with(extra).await,
        KEY.to_string(),
        "PILOT_CAPTURE_KEY",
        "claude-sonnet-5-5",
        None,
    )
    .unwrap();
    for _ in 0..2 {
        let request = model.completion_request("cost").max_tokens(16).build();
        model.completion(request).await.unwrap();
    }
    costs.drain()
}

#[tokio::test]
async fn the_litellm_cost_header_is_read_per_request_and_its_absence_stays_unknown() {
    assert_eq!(
        reported_by("x-litellm-response-cost: 0.0001234\r\n").await,
        vec![Some(124), Some(124)]
    );
    assert_eq!(reported_by("").await, vec![None, None]);
}
