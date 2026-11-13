mod support;

use std::path::Path;
use std::process::{Command, Output};

use support::{fiddle_binary, repo_root, toml_string};

const CALLS: &str = "FIDDLE_PILOT_MAX_CALLS";
const TOKENS: &str = "FIDDLE_PILOT_MAX_TOKENS";
const MONEY: &str = "FIDDLE_PILOT_MAX_COST_MICROS";
const APPROVED: [(&str, &str); 3] = [(CALLS, "2000"), (TOKENS, "900000000"), (MONEY, "90000000")];

fn document(dir: &Path) -> std::path::PathBuf {
    let stub = dir.join("stub");
    let report = dir.join("report");
    std::fs::create_dir_all(&stub).unwrap();
    let path = dir.join("fiddle.toml");
    std::fs::write(
        &path,
        format!(
            "[project]\nname = \"pilot\"\n\n[stub]\nroot = {}\n\n[report]\ndir = {}\n",
            toml_string(&stub),
            toml_string(&report)
        ),
    )
    .unwrap();
    path
}

fn pilot(config: &Path, evidence: &Path, env: &[(&str, &str)]) -> Output {
    let root = repo_root();
    Command::new(fiddle_binary())
        .arg("--config")
        .arg(config)
        .arg("pilot")
        .arg("--manifest")
        .arg(root.join("tests/fixtures/factory/cve-pilot.json"))
        .arg("--evidence")
        .arg(evidence)
        .arg("--root")
        .arg(&root)
        .env_remove(CALLS)
        .env_remove(TOKENS)
        .env_remove(MONEY)
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

fn refused(output: &Output, words: &str) {
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(2), "{said}");
    assert!(said.contains(words), "expected `{words}` in: {said}");
}

#[test]
fn the_pilot_command_refuses_before_any_request_until_every_prerequisite_holds() {
    let dir = tempfile::tempdir().unwrap();
    let config = document(dir.path());
    let evidence = dir.path().join("evidence");
    std::fs::create_dir_all(&evidence).unwrap();

    refused(
        &pilot(&config, &evidence, &[]),
        "FIDDLE_PILOT_MAX_CALLS is not set",
    );
    refused(
        &pilot(
            &config,
            &evidence,
            &[(CALLS, "2000"), (TOKENS, "450000000"), (MONEY, "90000000")],
        ),
        "max_processed_tokens: the operator approves 450000000, below the manifest total 900000000",
    );
    refused(
        &pilot(&config, &evidence, &APPROVED),
        "names no [factory] table",
    );

    std::fs::write(evidence.join("left-over"), "x").unwrap();
    refused(&pilot(&config, &evidence, &APPROVED), "is not empty");
    assert_eq!(
        std::fs::read_dir(&evidence).unwrap().count(),
        1,
        "a refused pilot writes no evidence"
    );
}

fn example(dir: &Path, edit: impl Fn(String) -> String) -> std::path::PathBuf {
    let text =
        std::fs::read_to_string(repo_root().join("tests/fixtures/factory/cve-pilot-fiddle.toml"))
            .unwrap();
    let path = dir.join("fiddle.toml");
    std::fs::write(&path, edit(text)).unwrap();
    std::fs::create_dir_all(dir.join(".fiddle/pilot/stub")).unwrap();
    path
}

fn closed_port() -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    format!("http://127.0.0.1:{port}")
}

fn in_dir(dir: &Path, command: &mut Command, base_url: &str) -> Output {
    command
        .current_dir(dir)
        .env("FIDDLE_PILOT_BASE_URL", base_url)
        .env("LITELLM_API_KEY", "sk-pilot-example-not-a-key")
        .output()
        .unwrap()
}

fn pilot_in(dir: &Path, config: &Path, evidence: &Path, base_url: &str) -> Output {
    let root = repo_root();
    in_dir(
        dir,
        Command::new(fiddle_binary())
            .arg("--config")
            .arg(config)
            .arg("pilot")
            .arg("--manifest")
            .arg(root.join("tests/fixtures/factory/cve-pilot.json"))
            .arg("--evidence")
            .arg(evidence)
            .arg("--root")
            .arg(&root)
            .envs(APPROVED),
        base_url,
    )
}

#[test]
fn the_example_document_parses_and_a_gateway_no_request_reaches_stops_the_pilot() {
    let dir = tempfile::tempdir().unwrap();
    let config = example(dir.path(), |text| text);
    let checked = in_dir(
        dir.path(),
        Command::new(fiddle_binary())
            .arg("--config")
            .arg(&config)
            .args(["config", "check"]),
        "http://127.0.0.1:1",
    );
    assert_eq!(
        checked.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&checked.stdout),
        String::from_utf8_lossy(&checked.stderr)
    );

    let evidence = dir.path().join("evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    let ran = pilot_in(dir.path(), &config, &evidence, &closed_port());
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(ran.status.code(), Some(10), "{said}");
    assert!(
        said.contains("STOPPED") && said.contains("no request reached the provider"),
        "{said}"
    );
    assert!(!said.contains("COMPARISON"), "{said}");
    assert!(!evidence.join("comparison.json").exists());
    assert_eq!(
        std::fs::read_dir(evidence.join("trials")).unwrap().count(),
        1,
        "the unreached trial keeps its record"
    );
}

#[test]
fn an_agent_on_another_protocol_than_the_pilot_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let config = example(dir.path(), |text| {
        text.replacen("protocol = \"messages\"\nmax_turns", "max_turns", 1)
    });
    let evidence = dir.path().join("evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    let ran = pilot_in(dir.path(), &config, &evidence, &closed_port());
    refused(&ran, "[agent] speaks chat-completions");
    refused(&ran, "protocol = \"messages\"");
    assert_eq!(std::fs::read_dir(&evidence).unwrap().count(), 0);

    let other = tempfile::tempdir().unwrap();
    let config = example(other.path(), |text| {
        text.replacen(
            "[factory.provider]\nprotocol = \"messages\"",
            "[factory.provider]\nprotocol = \"chat-completions\"",
            1,
        )
    });
    let evidence = other.path().join("evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    let ran = pilot_in(other.path(), &config, &evidence, &closed_port());
    refused(&ran, "[factory.provider] declares chat-completions");
    assert_eq!(std::fs::read_dir(&evidence).unwrap().count(), 0);
}

#[test]
fn a_captured_pilot_keeps_each_exchange_and_never_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let config = example(dir.path(), |text| text);
    let evidence = dir.path().join("evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    let root = repo_root();
    let ran = in_dir(
        dir.path(),
        Command::new(fiddle_binary())
            .arg("--config")
            .arg(&config)
            .arg("pilot")
            .arg("--manifest")
            .arg(root.join("tests/fixtures/factory/cve-pilot.json"))
            .arg("--evidence")
            .arg(&evidence)
            .arg("--root")
            .arg(&root)
            .arg("--capture")
            .envs(APPROVED),
        &closed_port(),
    );
    assert_eq!(ran.status.code(), Some(10));
    let captured: Vec<(String, String)> = std::fs::read_dir(evidence.join("capture"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&path).unwrap(),
            )
        })
        .collect();
    let names: Vec<&str> = captured.iter().map(|(name, _)| name.as_str()).collect();
    assert!(
        names.contains(&"minimal_final_gate-cve-repair-0-000-request.json")
            && names.contains(&"minimal_final_gate-cve-repair-0-000-response.json"),
        "{names:?}"
    );
    for (name, text) in &captured {
        assert!(
            !text.contains("sk-pilot-example-not-a-key"),
            "{name} holds the key"
        );
    }
}
