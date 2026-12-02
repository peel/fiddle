mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use support::{toml_string, Scenario};

const VARIABLE: &str = "FIDDLE_RECORD_CREDENTIAL_TOKEN";
const TOKEN: &str = "ghs_tk9xq7AcceptanceRecordSentinel";
const HEADER_KEY: &str = "http.https://github.com/.extraHeader";
const FACTORY: &str = "[factory]\nmode = \"observed\"\nrecord_prefix = \"fiddle/meta\"\nlease = \"5m\"\n\
     isolation_profile = \"trusted-host\"\nagent_profile = \"current\"\n\n[factory.budget]\n\
     max_calls = 64\nmax_processed_tokens = 2000000\ndeadline = \"2h\"\nverification_calls = 8\n\n\
     [factory.resources]\nmodel_requests = 3\ncommands = 2\nprovider_requests = 3\n\n\
     [factory.context]\nmax_prompt_tokens = 32000\nmax_result_bytes = 16384\nmax_repeated_queries = 3\n";
const RECORDING_GIT: &str = r#"#!/bin/sh
op=local
for a in "$@"; do case "$a" in ls-remote|fetch|push) op=$a;; esac; done
got=
n=0
while [ "$n" -lt "${GIT_CONFIG_COUNT:-0}" ]; do
  eval "got=\"\$got\${GIT_CONFIG_KEY_$n-}=\${GIT_CONFIG_VALUE_$n-}|\""
  n=$((n + 1))
done
if [ "$got" = '@WANT@' ]; then h=match; else h=other; fi
printf '%s %s %s\n' "$op" "$h" "$*" >> '@CALLS@'
if [ "$op" != local ]; then echo "fatal: unable to access: $GIT_CONFIG_VALUE_1" >&2; exit 128; fi
exec '@GIT@' "$@"
"#;

fn header() -> String {
    use base64::Engine;
    format!(
        "Authorization: Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{TOKEN}"))
    )
}

fn real_git() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join("git"))
        .find(|candidate| candidate.is_file())
        .expect("git is on PATH")
}

fn shadowed_path(dir: &Path) -> std::ffi::OsString {
    let mut directories = vec![dir.join("bin")];
    directories.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    std::env::join_paths(directories).unwrap()
}

fn recorder(dir: &Path, calls: &Path) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let recorder = bin.join("git");
    let want = format!(
        "{HEADER_KEY}=|{HEADER_KEY}={}|credential.helper=|",
        header()
    );
    std::fs::write(
        &recorder,
        RECORDING_GIT
            .replace("@WANT@", &want)
            .replace("@CALLS@", calls.to_str().unwrap())
            .replace("@GIT@", real_git().to_str().unwrap()),
    )
    .unwrap();
    std::fs::set_permissions(&recorder, std::fs::Permissions::from_mode(0o755)).unwrap();
    recorder
}

fn world(remote: &str, repo: Option<&str>) -> (Scenario, PathBuf) {
    let scenario = Scenario::new();
    let calls = scenario.dir().join("calls");
    let checkout = scenario.write_fixture_repo();
    let recorder = recorder(scenario.dir(), &calls);
    if let Some(repo) = repo {
        scenario.append_config(&format!(
            "[github]\nrepo = \"{repo}\"\nbase = \"main\"\ntoken = {{ env = \"{VARIABLE}\" }}\ngit = {}\n",
            toml_string(&recorder)
        ));
    }
    scenario.append_config(&format!(
        "{FACTORY}\n[factory.record]\nrepository = {}\nremote = \"{remote}\"\n",
        toml_string(&checkout)
    ));
    (scenario, calls)
}

fn check(scenario: &Scenario) -> std::process::Output {
    scenario
        .command()
        .env(VARIABLE, TOKEN)
        .env("PATH", shadowed_path(scenario.dir()))
        .args([
            "config",
            "check",
            "--config",
            scenario.config_path().to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap()
}

#[test]
fn config_check_reaches_a_github_record_remote_with_the_github_token_and_prints_none_of_it() {
    let (scenario, calls) = world("https://github.com/acme/widgets.git", Some("acme/widgets"));
    let checked = check(&scenario);
    let stderr = String::from_utf8_lossy(&checked.stderr).to_string();
    let stdout = String::from_utf8_lossy(&checked.stdout).to_string();
    let log = std::fs::read_to_string(&calls).unwrap_or_default();
    let (local, networked): (Vec<&str>, Vec<&str>) =
        log.lines().partition(|line| line.starts_with("local "));
    assert_eq!(checked.status.code(), Some(11), "stderr = {stderr}");
    assert!(stderr.contains("record_unavailable"), "{stderr}");
    assert_eq!(
        networked.len(),
        1,
        "one ls-remote of {} logged calls: {log}",
        log.lines().count()
    );
    assert!(networked[0].starts_with("ls-remote match "), "{log}");
    assert!(!local.is_empty(), "{log}");
    for line in &local {
        assert!(
            line.starts_with("local other "),
            "a local call carried the header: {line}"
        );
    }
    for leak in [TOKEN.to_string(), header()] {
        assert!(
            !stderr.contains(&leak) && !stdout.contains(&leak),
            "the output holds a credential: {stderr}"
        );
        assert!(!log.contains(&leak), "an argv holds a credential: {log}");
    }
    assert!(stderr.contains("[redacted]"), "{stderr}");
    assert!(
        !stderr.contains("no SSH agent"),
        "a credentialed remote is not told it has none: {stderr}"
    );
}

#[test]
fn a_github_record_remote_of_another_repository_is_refused_before_git_runs() {
    let (scenario, calls) = world("https://github.com/acme/other.git", Some("acme/widgets"));
    let checked = check(&scenario);
    let stderr = String::from_utf8_lossy(&checked.stderr).to_string();
    assert_eq!(checked.status.code(), Some(2), "stderr = {stderr}");
    assert!(
        stderr.contains("record_refused") && stderr.contains("[github] repo"),
        "{stderr}"
    );
    assert!(
        !calls.exists(),
        "git ran: {}",
        std::fs::read_to_string(&calls).unwrap()
    );
}

#[test]
fn a_github_record_remote_without_a_github_table_is_refused_before_git_runs() {
    let (scenario, calls) = world("https://github.com/acme/widgets.git", None);
    let checked = check(&scenario);
    let stderr = String::from_utf8_lossy(&checked.stderr).to_string();
    assert_eq!(checked.status.code(), Some(2), "stderr = {stderr}");
    assert!(stderr.contains("no [github] table"), "{stderr}");
    assert!(!calls.exists());
}
