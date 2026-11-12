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
