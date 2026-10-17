use std::path::Path;
use std::process::Command;

use fiddle_runtime::factory::artifact::{
    artifact_digest, ArtifactError, ArtifactKind, ArtifactRef, ObjectId, ObjectReader,
};
use serde_json::{json, Value};

const REDIRECTS: [&str; 4] = [
    "GIT_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
];
const CONTENT: &[u8] = b"{\"verdict\":\"held only by the other repository\"}";

#[test]
fn a_redirecting_environment_does_not_resolve_an_object_from_another_repository() {
    let measured = exercise();
    assert_eq!(
        measured,
        json!({
            "redirect_reaches_other_repository": {
                "GIT_DIR": true,
                "GIT_OBJECT_DIRECTORY": true,
                "GIT_ALTERNATE_OBJECT_DIRECTORIES": true,
                "GIT_COMMON_DIR": true,
            },
            "redirected": "missing",
            "corrected_twin": "accepted",
        })
    );
}

fn exercise() -> Value {
    let dir = tempfile::tempdir().unwrap();
    let named = dir.path().join("named");
    let other = dir.path().join("other");
    for repository in [&named, &other] {
        std::fs::create_dir_all(repository).unwrap();
        git(repository, &["init", "-q"], &[]);
    }
    let staged = dir.path().join("content.json");
    std::fs::write(&staged, CONTENT).unwrap();
    let object = String::from_utf8(git(
        &other,
        &["hash-object", "-w", staged.to_str().unwrap()],
        &[],
    ))
    .unwrap()
    .trim()
    .to_string();

    let other_git = other.join(".git");
    let other_objects = other_git.join("objects");
    let values = [
        ("GIT_DIR", other_git.clone()),
        ("GIT_OBJECT_DIRECTORY", other_objects.clone()),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", other_objects.clone()),
        ("GIT_COMMON_DIR", other_git.clone()),
    ];
    assert_eq!(
        values.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        REDIRECTS
    );

    let mut reaches = serde_json::Map::new();
    for (name, value) in &values {
        let found = Command::new("git")
            .args(["cat-file", "-e", &object])
            .current_dir(&named)
            .env_remove("GIT_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_COMMON_DIR")
            .env(name, value)
            .status()
            .unwrap()
            .success();
        reaches.insert(name.to_string(), json!(found));
    }

    let reference = ArtifactRef {
        object: ObjectId::parse(&object).unwrap(),
        digest: artifact_digest(ArtifactKind::Json, CONTENT),
        kind: ArtifactKind::Json,
    };
    let reader = ObjectReader::new(&named).unwrap();
    for (name, value) in &values {
        std::env::set_var(name, value);
    }
    let redirected = outcome(reader.resolve(&reference));
    let stored = String::from_utf8(git(
        &named,
        &["hash-object", "-w", staged.to_str().unwrap()],
        &REDIRECTS,
    ))
    .unwrap();
    assert_eq!(stored.trim(), object);
    let corrected = outcome(reader.resolve(&reference));
    for name in REDIRECTS {
        std::env::remove_var(name);
    }

    json!({
        "redirect_reaches_other_repository": reaches,
        "redirected": redirected,
        "corrected_twin": corrected,
    })
}

fn outcome(result: Result<impl Sized, ArtifactError>) -> &'static str {
    match result {
        Ok(_) => "accepted",
        Err(ArtifactError::Missing { .. }) => "missing",
        Err(ArtifactError::WrongType { .. }) => "wrong_type",
        Err(ArtifactError::Oversize { .. }) => "oversize",
        Err(ArtifactError::DigestMismatch { .. }) => "digest_mismatch",
        Err(ArtifactError::MalformedJson { .. }) => "malformed_json",
        Err(ArtifactError::NoArtifacts) => "no_artifacts",
        Err(ArtifactError::Unreadable { .. }) => "unreadable",
    }
}

fn git(dir: &Path, args: &[&str], scrub: &[&str]) -> Vec<u8> {
    let mut command = Command::new("git");
    command.args(args).current_dir(dir);
    for name in scrub {
        command.env_remove(name);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}
