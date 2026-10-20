use std::collections::BTreeMap;
use std::ffi::OsString;
use std::num::NonZeroU64;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fiddle_runtime::factory::worker::{
    preflight, Bounds, Cache, ConfinedDeclaration, Declaration, DockerCli, ImageCommand,
    IsolationProfile, Unavailable, WorkerPort, WorkerSpec,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const IMAGE_VARIABLE: &str = "FIDDLE_WORKER_IMAGE";
const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const OTHER_DIGEST: &str =
    "sha256:2222222222222222222222222222222222222222222222222222222222222222";
const IMAGE_ID: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";
const SEPARATOR: char = '\u{1f}';
const WORKER_VERBS: [&str; 5] = ["run", "create", "start", "exec", "pull"];

#[test]
fn validate_confined_prerequisites_without_silent_fallback() {
    let measured = exercise(
        json!({"invalid":["no-docker","unsupported-security","mutable-image","host-path","missing-cache"],"trusted_host":true}),
    );
    assert_eq!(measured["invalid_confined_refused"], json!(true));
    assert_eq!(measured["fallback_to_host"], json!(false));
    assert_eq!(measured["trusted_host_needs_docker"], json!(false));
    assert_eq!(measured["image_resolved_before_admission"], json!(true));
}

#[test]
fn each_refusal_names_its_own_fault_and_reaches_docker_only_when_its_inputs_are_valid() {
    let measured = exercise(json!({
        "invalid": [
            "no-docker", "unsupported-security", "mutable-image", "host-path", "missing-cache",
            "host-path-argument", "unset-image", "absent-image", "unrecorded-digest",
            "daemon-down", "no-seccomp"
        ],
        "trusted_host": true
    }));
    assert_eq!(
        measured["refusals"],
        json!({
            "no-docker": "docker_missing",
            "unsupported-security": "unsupported_security",
            "mutable-image": "unpinned_image",
            "host-path": "host_path",
            "missing-cache": "missing_cache",
            "host-path-argument": "host_path",
            "unset-image": "image_unset",
            "absent-image": "image_absent",
            "unrecorded-digest": "image_mismatch",
            "daemon-down": "docker_unavailable",
            "no-seccomp": "unsupported_security",
        })
    );
    assert_eq!(
        measured["docker_verbs"],
        json!({
            "valid": ["info", "image"],
            "no-docker": [],
            "unsupported-security": ["info"],
            "mutable-image": [],
            "host-path": [],
            "missing-cache": [],
            "host-path-argument": [],
            "unset-image": [],
            "absent-image": ["info", "image"],
            "unrecorded-digest": ["info", "image"],
            "daemon-down": ["info"],
            "no-seccomp": ["info"],
        })
    );
    assert_eq!(measured["valid_profile"], json!("confined"));
    assert_eq!(measured["trusted_host_profile"], json!("trusted-host"));
    assert_eq!(measured["trusted_host_confinement"], json!(null));
    assert_eq!(measured["leaked"], json!([]));
}

struct Scenario {
    docker: bool,
    info: Value,
    info_status: i32,
    image: Option<Value>,
    reference: Option<String>,
    commands: Vec<ImageCommand>,
    cache: PathBuf,
}

fn base(root: &Path) -> Scenario {
    let cache = root.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    Scenario {
        docker: true,
        info: json!({
            "ServerVersion": "27.0.0",
            "MemoryLimit": true,
            "PidsLimit": true,
            "CpuCfsQuota": true,
            "SecurityOptions": ["name=seccomp,profile=builtin", "name=cgroupns"],
        }),
        info_status: 0,
        image: Some(json!({
            "Id": IMAGE_ID,
            "RepoDigests": [format!("registry.test/tool@{DIGEST}")],
        })),
        reference: Some(format!("registry.test/tool@{DIGEST}")),
        commands: vec![ImageCommand {
            program: "cargo".to_string(),
            args: vec!["test".to_string(), "--offline".to_string()],
        }],
        cache,
    }
}

fn mutated(root: &Path, case: &str) -> Scenario {
    let mut scenario = base(root);
    match case {
        "valid" => {}
        "no-docker" => scenario.docker = false,
        "unsupported-security" => scenario.info["PidsLimit"] = json!(false),
        "no-seccomp" => scenario.info["SecurityOptions"] = json!(["name=cgroupns"]),
        "daemon-down" => scenario.info_status = 1,
        "mutable-image" => scenario.reference = Some("registry.test/tool:latest".to_string()),
        "unset-image" => scenario.reference = None,
        "host-path" => scenario.commands[0].program = "/usr/bin/cargo".to_string(),
        "host-path-argument" => scenario.commands[0]
            .args
            .push("--manifest-path=/srv/host/Cargo.toml".to_string()),
        "missing-cache" => scenario.cache = root.join("absent"),
        "absent-image" => scenario.image = None,
        "unrecorded-digest" => {
            scenario.image = Some(json!({
                "Id": IMAGE_ID,
                "RepoDigests": [format!("registry.test/tool@{OTHER_DIGEST}")],
            }))
        }
        other => panic!("no scenario is named {other}"),
    }
    scenario
}

fn declaration(scenario: &Scenario) -> Declaration {
    Declaration::Confined(ConfinedDeclaration {
        image: IMAGE_VARIABLE.to_string(),
        bounds: Bounds {
            cpus: NonZeroU64::new(2).unwrap(),
            memory_bytes: NonZeroU64::new(1 << 30).unwrap(),
            pids: NonZeroU64::new(256).unwrap(),
            tmp_bytes: NonZeroU64::new(64 << 20).unwrap(),
        },
        commands: scenario.commands.clone(),
        caches: vec![Cache {
            name: "cargo".to_string(),
            source: scenario.cache.clone(),
        }],
    })
}

fn fake_docker(dir: &Path, scenario: &Scenario) -> (OsString, PathBuf) {
    let bin = dir.join("bin");
    let empty = dir.join("empty");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&empty).unwrap();
    let log = dir.join("docker.log");
    let info = dir.join("info.json");
    let image = dir.join("image.json");
    std::fs::write(&log, "").unwrap();
    std::fs::write(&info, scenario.info.to_string()).unwrap();
    if let Some(answer) = &scenario.image {
        std::fs::write(&image, answer.to_string()).unwrap();
    }
    let script = format!(
        "#!/bin/sh\n\
         for a in \"$@\"; do printf '%s\\037' \"$a\"; done >> '{log}'\n\
         printf '\\n' >> '{log}'\n\
         case \"$1 $2\" in\n\
         \"info --format\") cat '{info}'; exit {status} ;;\n\
         \"image inspect\") [ -f '{image}' ] || exit 1; cat '{image}'; exit 0 ;;\n\
         esac\n\
         exit 99\n",
        log = log.display(),
        info = info.display(),
        image = image.display(),
        status = scenario.info_status,
    );
    let program = bin.join("docker");
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = match scenario.docker {
        true => std::env::join_paths([&empty, &bin]).unwrap(),
        false => std::env::join_paths([&empty]).unwrap(),
    };
    (path, log)
}

fn calls(log: &Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| {
            line.split(SEPARATOR)
                .filter(|arg| !arg.is_empty())
                .map(str::to_string)
                .collect()
        })
        .collect()
}

fn run(
    runtime: &tokio::runtime::Runtime,
    dir: &Path,
    scenario: &Scenario,
    declared: &Declaration,
) -> (Result<WorkerSpec, Unavailable>, Vec<Vec<String>>) {
    let (path, log) = fake_docker(dir, scenario);
    let docker = DockerCli::locate(&path, Duration::from_secs(60), CancellationToken::new());
    let reference = scenario.reference.clone();
    let env = move |name: &str| {
        (name == IMAGE_VARIABLE)
            .then(|| reference.clone())
            .flatten()
    };
    let result = runtime.block_on(preflight(
        declared,
        docker.as_ref().map(|docker| docker as &dyn WorkerPort),
        &env,
    ));
    (result, calls(&log))
}

fn exercise(input: Value) -> Value {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let expected: BTreeMap<&str, &str> = BTreeMap::from([
        ("no-docker", "docker_missing"),
        ("unsupported-security", "unsupported_security"),
        ("no-seccomp", "unsupported_security"),
        ("daemon-down", "docker_unavailable"),
        ("mutable-image", "unpinned_image"),
        ("unset-image", "image_unset"),
        ("host-path", "host_path"),
        ("host-path-argument", "host_path"),
        ("missing-cache", "missing_cache"),
        ("absent-image", "image_absent"),
        ("unrecorded-digest", "image_mismatch"),
    ]);
    let invalid: Vec<String> = input["invalid"]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| case.as_str().unwrap().to_string())
        .collect();

    let mut refusals = serde_json::Map::new();
    let mut verbs = serde_json::Map::new();
    let mut leaked = Vec::new();
    let mut all_refused = !invalid.is_empty();
    let mut fallback = false;
    let mut valid_profile = Value::Null;
    let mut resolved = false;

    let mut cases = vec!["valid".to_string()];
    cases.extend(invalid.iter().cloned());
    for case in &cases {
        let dir = root.path().join(case);
        let scenario = mutated(&dir, case);
        let declared = declaration(&scenario);
        let (result, made) = run(&runtime, &dir, &scenario, &declared);
        verbs.insert(
            case.clone(),
            json!(made.iter().map(|call| call[0].clone()).collect::<Vec<_>>()),
        );
        fallback |= made
            .iter()
            .any(|call| call.iter().any(|arg| WORKER_VERBS.contains(&arg.as_str())));
        let shown = match &result {
            Ok(spec) => format!("{spec:?}"),
            Err(refusal) => format!("{refusal} {refusal:?}"),
        };
        let secrets = [
            root.path().display().to_string(),
            "registry.test".to_string(),
        ];
        if secrets.iter().any(|secret| shown.contains(secret.as_str())) {
            leaked.push(case.clone());
        }
        if case == "valid" {
            if let Ok(spec) = &result {
                valid_profile = json!(spec.profile().as_str());
                let reference = scenario.reference.clone().unwrap();
                let expected_calls = vec![
                    vec!["info", "--format", "{{json .}}"],
                    vec![
                        "image",
                        "inspect",
                        "--format",
                        "{{json .}}",
                        reference.as_str(),
                    ],
                ];
                resolved = spec.confinement().is_some_and(|confined| {
                    confined.image().digest() == DIGEST
                        && confined.image().id() == IMAGE_ID
                        && confined.image().reference() == reference
                        && confined.caches().len() == 1
                        && confined.bounds().pids.get() == 256
                }) && made == expected_calls;
            }
            continue;
        }
        match &result {
            Ok(spec) => {
                all_refused = false;
                fallback |= spec.profile() == IsolationProfile::TrustedHost;
                refusals.insert(case.clone(), json!(null));
            }
            Err(refusal) => {
                all_refused &= expected.get(case.as_str()) == Some(&refusal.kind());
                refusals.insert(case.clone(), json!(refusal.kind()));
            }
        }
    }

    let mut measured = json!({
        "invalid_confined_refused": all_refused,
        "fallback_to_host": fallback,
        "image_resolved_before_admission": resolved,
        "valid_profile": valid_profile,
        "refusals": refusals,
        "docker_verbs": verbs,
        "leaked": leaked,
    });

    if input["trusted_host"] == json!(true) {
        let without = root.path().join("trusted-without-docker");
        let mut scenario = base(&without);
        scenario.docker = false;
        let (bare, _) = run(&runtime, &without, &scenario, &Declaration::TrustedHost);
        let with = root.path().join("trusted-with-docker");
        let scenario = base(&with);
        let (beside, made) = run(&runtime, &with, &scenario, &Declaration::TrustedHost);
        let explicit = |result: &Result<WorkerSpec, Unavailable>| matches!(result, Ok(spec) if spec.profile() == IsolationProfile::TrustedHost);
        measured["trusted_host_needs_docker"] =
            json!(!(explicit(&bare) && explicit(&beside) && made.is_empty()));
        measured["trusted_host_profile"] =
            json!(bare.as_ref().ok().map(|spec| spec.profile().as_str()));
        measured["trusted_host_confinement"] = json!(bare
            .as_ref()
            .ok()
            .and_then(WorkerSpec::confinement)
            .map(|confined| confined.image().digest().to_string()));
    }
    measured
}
