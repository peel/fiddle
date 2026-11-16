use std::path::{Path, PathBuf};
use std::process::Command;

use fiddle_runtime::cve::factory::validator;
use fiddle_runtime::factory::comparison::{Corpus, Manifest};
use fiddle_runtime::factory::pilot::{pin, CorpusFile, Fixture};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn manifest() -> Manifest {
    Manifest::parse(&std::fs::read(root().join("tests/fixtures/factory/cve-pilot.json")).unwrap())
        .unwrap()
}

fn corpus_file(manifest: &Manifest) -> CorpusFile {
    CorpusFile::read(
        &root()
            .join("tests/fixtures/factory")
            .join(&manifest.corpus_file),
    )
    .unwrap()
}

#[test]
fn the_cve_pilot_pins_recompute_from_the_fixture_files() {
    let manifest = manifest();
    let file = corpus_file(&manifest);
    assert_eq!(manifest.cases.len(), 2);
    let mut pinned = Vec::new();
    for case in &manifest.cases {
        let entry = file.case(&case.name).unwrap();
        let fixture = entry.fixture(&root()).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let recomputed = pin(
            &fixture,
            &scratch.path().join("repo"),
            &case.name,
            &validator(),
        )
        .unwrap();
        assert_eq!(
            recomputed.base.as_str(),
            entry.revision().unwrap(),
            "{}: the corpus file names the revision the fixture builds, {}",
            case.name,
            recomputed.base.as_str()
        );
        assert_eq!(
            Some(recomputed.corpus),
            case.corpus,
            "{}: the manifest pins the corpus the fixture recomputes, {}",
            case.name,
            serde_json::to_string(&recomputed.corpus).unwrap()
        );
        assert_eq!(entry.corpus(), case.corpus);
        pinned.push(recomputed.corpus);
    }
    assert_ne!(
        pinned[0].source, pinned[1].source,
        "the two cases start from different bases"
    );
    assert_eq!(
        pinned[0].acceptance, pinned[1].acceptance,
        "the two cases share one acceptance oracle"
    );
    assert_ne!(
        pinned[0].case, pinned[1].case,
        "each case has its own request"
    );
}

#[test]
fn a_changed_fixture_file_moves_its_pin() {
    let manifest = manifest();
    let file = corpus_file(&manifest);
    let case = &manifest.cases[0];
    let fixture = file.case(&case.name).unwrap().fixture(&root()).unwrap();
    let copy = tempfile::tempdir().unwrap();
    copied(&fixture.root, copy.path());
    let moved = |relative: &str, field: fn(&Corpus) -> fiddle_runtime::core::Digest| {
        let tree = tempfile::tempdir().unwrap();
        copied(copy.path(), tree.path());
        let path = tree.path().join(relative);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push('\n');
        std::fs::write(&path, text).unwrap();
        let changed = Fixture {
            root: tree.path().to_path_buf(),
            ..fixture.clone()
        };
        let scratch = tempfile::tempdir().unwrap();
        let repinned = pin(
            &changed,
            &scratch.path().join("repo"),
            &case.name,
            &validator(),
        )
        .unwrap()
        .corpus;
        field(&repinned) != field(&case.corpus.unwrap())
    };
    assert!(moved(&format!("{}/main.go", fixture.tree), |c| c.source));
    assert!(moved(&fixture.input, |c| c.case));
    assert!(moved(
        &format!("{}/fiddle/acceptance/cve.sh", fixture.oracle),
        |c| c.acceptance
    ));
}

#[test]
fn the_cve_oracle_fails_the_vulnerable_base_and_passes_the_fixed_base() {
    assert!(
        Command::new("go")
            .arg("version")
            .output()
            .is_ok_and(|out| out.status.success()),
        "the CVE oracle runs `go test`; run this suite inside `nix develop`"
    );
    let manifest = manifest();
    let file = corpus_file(&manifest);
    let mut outcomes = Vec::new();
    for case in &manifest.cases {
        let fixture = file.case(&case.name).unwrap().fixture(&root()).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let repository = scratch.path().join("repo");
        pin(&fixture, &repository, &case.name, &validator()).unwrap();
        let ran = Command::new("sh")
            .arg("fiddle/acceptance/cve.sh")
            .current_dir(&repository)
            .output()
            .unwrap();
        outcomes.push((case.name.clone(), ran.status.success()));
    }
    assert_eq!(
        outcomes,
        vec![
            ("cve-repair".to_string(), false),
            ("no-change".to_string(), true)
        ]
    );
}

fn copied(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copied(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[test]
fn the_cve_route_names_the_selected_advisory_of_its_input() {
    let input: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root().join("tests/fixtures/factory/pilot-cve/advisory.json"))
            .unwrap(),
    )
    .unwrap();
    let subject = fiddle_runtime::cve::factory::subject_of(&input).unwrap();
    assert!(subject.contains("CVE-2025-22869"), "{subject}");
    assert!(subject.contains("golang.org/x/crypto"), "{subject}");
    assert!(subject.contains("v0.35.0"), "{subject}");
    assert_eq!(
        fiddle_runtime::cve::factory::subject_of(&serde_json::json!({"not": "a cve request"})),
        None
    );
}

#[test]
fn the_fixed_module_files_carry_their_own_checksums() {
    let module_hash = |tree: &str| {
        std::fs::read_to_string(
            root()
                .join("tests/fixtures/factory/pilot-cve")
                .join(tree)
                .join("go.sum"),
        )
        .unwrap()
        .lines()
        .find(|line| line.contains("/go.mod "))
        .map(|line| line.rsplit(' ').next().unwrap().to_string())
        .unwrap()
    };
    let vulnerable = module_hash("vulnerable");
    let fixed = module_hash("fixed");
    assert_ne!(
        vulnerable, fixed,
        "v0.31.0 and v0.35.0 share one /go.mod checksum"
    );
    for tree in ["vulnerable", "fixed"] {
        let manifest = std::fs::read_to_string(
            root()
                .join("tests/fixtures/factory/pilot-cve")
                .join(tree)
                .join("go.mod"),
        )
        .unwrap();
        assert!(
            manifest.lines().any(|line| line == "go 1.23.0"),
            "{tree}: {manifest}"
        );
    }
}
