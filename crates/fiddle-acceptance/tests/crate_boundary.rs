mod support;

use std::path::{Path, PathBuf};

use support::{cargo_metadata, resolved_closure, Edges, CORE_FORBIDDEN};

const FORBIDDEN: &[&str] = CORE_FORBIDDEN;

const THE_LIBRARY_UNDER_TEST: &[&str] = &["fiddle-core", "fiddle-runtime"];

const THE_EXTENSION: &str = "capability-extension";

const THE_ROUTING_PATH: &[&str] = &["fiddle-core", "fiddle-runtime", "fiddle-cli"];

fn walkdir_rs_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(walkdir_rs_files(&path));
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
    files
}

#[test]
fn the_denylist_names_every_agent_crate() {
    assert!(
        FORBIDDEN.contains(&"rig-core"),
        "denylist lost rig-core; FORBIDDEN = {FORBIDDEN:?}"
    );
    assert!(
        FORBIDDEN.contains(&"rig-agent"),
        "denylist lost rig-agent, which carries Agent/AgentBuilder/AgentRun in \
         rig 0.41; FORBIDDEN = {FORBIDDEN:?}"
    );
    assert!(
        FORBIDDEN.contains(&"tokio"),
        "denylist lost tokio; FORBIDDEN = {FORBIDDEN:?}"
    );
    for above in ["fiddle-runtime", "fiddle-cli", THE_EXTENSION] {
        assert!(
            FORBIDDEN.contains(&above),
            "denylist lost {above}, a crate that sits above core; FORBIDDEN = {FORBIDDEN:?}"
        );
    }
}

#[test]
fn fiddle_core_has_no_runtime_or_io_dependencies_anywhere_in_its_closure() {
    let closure = resolved_closure(&cargo_metadata(), "fiddle-core", Edges::Every);
    for reachable in ["fiddle-macros", "blake3", "serde_json"] {
        assert!(
            closure.contains(reachable),
            "{reachable} must be reachable from fiddle-core and is not, so this walk does not \
             see core's edges and the boundary below would pass vacuously; closure = {closure:?}"
        );
    }
    for banned in FORBIDDEN {
        assert!(
            !closure.contains(*banned),
            "fiddle-core's resolved closure must not contain {banned}; closure = {closure:?}"
        );
    }
}

#[test]
fn fiddle_acceptance_depends_on_neither_library_crate_anywhere_in_its_closure() {
    for required in ["fiddle-core", "fiddle-runtime"] {
        assert!(
            THE_LIBRARY_UNDER_TEST.contains(&required),
            "the denylist lost {required}, so the walk below would report a boundary it \
             never checked; THE_LIBRARY_UNDER_TEST = {THE_LIBRARY_UNDER_TEST:?}"
        );
    }

    let closure = resolved_closure(&cargo_metadata(), "fiddle-acceptance", Edges::Every);

    for permitted in ["blake3", "regex", "serde_json"] {
        assert!(
            closure.contains(permitted),
            "{permitted} must be reachable and is not, so this walk is not seeing \
             dev-dependencies and the boundary below would pass vacuously; closure = \
             {closure:?}"
        );
    }

    for banned in THE_LIBRARY_UNDER_TEST {
        assert!(
            !closure.contains(*banned),
            "fiddle-acceptance's resolved closure must not contain {banned}: a \
             black-box lane that can call the library it is testing is a mirror, and a \
             wrong implementation passes. Re-derive from the design instead — see \
             `support::parse_marker` and `support::expected_request_id`, and \
             `Cargo.toml`'s reason for carrying blake3. closure = {closure:?}"
        );
    }
}

#[test]
fn fiddle_core_performs_no_process_or_filesystem_access() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("fiddle-core/src");
    let sources = walkdir_rs_files(&root);
    assert!(
        !sources.is_empty(),
        "found no sources under {}; the purity scan would pass vacuously",
        root.display()
    );

    let mut offenders = Vec::new();
    for entry in sources {
        let src = std::fs::read_to_string(&entry).unwrap();
        for banned in [
            "std::process",
            "std::fs",
            "std::net",
            "std::env",
            "SystemTime::now",
            "Instant::now",
        ] {
            if src.contains(banned) {
                offenders.push(format!("{}: {banned}", entry.display()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "fiddle-core must stay pure; found {offenders:?}"
    );
}

#[test]
fn no_workspace_crate_pulls_openssl_into_its_closure() {
    let meta = cargo_metadata();
    for root in ["fiddle-runtime", "fiddle-cli"] {
        let closure = resolved_closure(&meta, root, Edges::Every);

        for reachable in ["reqwest", "rustls"] {
            assert!(
                closure.contains(reachable),
                "{root}'s closure must reach {reachable} and does not, so this walk is not \
                 seeing the TLS region and the boundary below would pass vacuously; closure \
                 = {closure:?}"
            );
        }

        for banned in ["openssl", "openssl-sys", "native-tls"] {
            assert!(
                !closure.contains(banned),
                "{root}'s closure must not contain {banned}; reqwest carries \
                 `default-features = false` and the `rustls` feature for this reason. \
                 In reqwest 0.13 the rustls feature is named `rustls`, not `rustls-tls`, \
                 and `default-tls` already resolves to `rustls`. What reds this guard is \
                 the `native-tls` feature, not the loss of `default-features = false`. \
                 closure = {closure:?}"
            );
        }
    }
}

#[test]
fn no_crate_on_the_routing_path_links_the_extension() {
    let meta = cargo_metadata();

    let extension = resolved_closure(&meta, THE_EXTENSION, Edges::Linked);
    for linked in ["fiddle-runtime", "fiddle-cli"] {
        assert!(
            extension.contains(linked),
            "the extension must link {linked} and its linked closure does not hold it, so \
             this walk does not follow linked edges and the boundary below would pass \
             vacuously; closure = {extension:?}"
        );
    }
    let runtime_with_tests = resolved_closure(&meta, "fiddle-runtime", Edges::Every);
    assert!(
        runtime_with_tests.contains(THE_EXTENSION),
        "fiddle-runtime's tests reach {THE_EXTENSION} through a dev-dependency, and the walk \
         over every edge does not see it, so the linked walk below cannot be told apart from \
         a walk that sees nothing; closure = {runtime_with_tests:?}"
    );

    for krate in THE_ROUTING_PATH {
        let closure = resolved_closure(&meta, krate, Edges::Linked);
        assert!(
            !closure.contains(THE_EXTENSION),
            "{krate} links {THE_EXTENSION}: an extension reaches the CLI through its own \
             application assembly, never through an edge from core, runtime or the CLI; \
             closure = {closure:?}"
        );
    }
}
