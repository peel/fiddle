mod support;

use serde_json::{json, Value};
use std::path::Path;
use support::{
    a_real_repair, capability_extension_binary, cargo_metadata, fiddle_binary, resolved_closure,
    tree_difference, Edges, Scenario, StubGateway, CORE_FORBIDDEN, CREDENTIAL_VARS,
};

const WORK_ID: &str = "echo-demo";
const INVOCATION_REF: &str = "beans:echo-demo";

const EXTENSION: &str = "fixture.echo";
const FACT: &str = "fixture.text";
const FACT_FILE: &str = "facts/fixture.text";
const EFFECT: &str = "fixture.publish";
const CLAIM: &str = "fixture.slot";

const CREDENTIAL: &str = "LITELLM_API_KEY";
const SENTINEL: &str = "sk-sentinel-factory-inspect-must-never-be-printed-41c7";

const RECORD_PREFIX: &str = "fiddle/meta";
const LEASE: &str = "5m";
const MAX_CALLS: u64 = 64;
const MAX_PROCESSED_TOKENS: u64 = 2_000_000;
const DEADLINE: &str = "2h";
const VERIFICATION_CALLS: u64 = 8;
const MODEL_REQUESTS: u64 = 3;
const COMMANDS: u64 = 2;
const PROVIDER_REQUESTS: u64 = 3;
const MAX_PROMPT_TOKENS: u64 = 32_000;
const MAX_RESULT_BYTES: u64 = 16_384;
const MAX_REPEATED_QUERIES: u64 = 3;

const PASSES_ONCE_REPAIRED: &str =
    "{ program = \"grep\", args = [\"-q\", \"len - 1\", \"src/lib.rs\"] }";

fn echo_input() -> Value {
    json!({"text": "hello", "times": 2})
}

fn factory_table() -> String {
    format!(
        "[factory]\n\
         mode = \"observed\"\n\
         record_prefix = \"{RECORD_PREFIX}\"\n\
         lease = \"{LEASE}\"\n\
         isolation_profile = \"trusted-host\"\n\
         agent_profile = \"current\"\n\
         \n\
         [factory.budget]\n\
         max_calls = {MAX_CALLS}\n\
         max_processed_tokens = {MAX_PROCESSED_TOKENS}\n\
         deadline = \"{DEADLINE}\"\n\
         verification_calls = {VERIFICATION_CALLS}\n\
         \n\
         [factory.resources]\n\
         model_requests = {MODEL_REQUESTS}\n\
         commands = {COMMANDS}\n\
         provider_requests = {PROVIDER_REQUESTS}\n\
         \n\
         [factory.context]\n\
         max_prompt_tokens = {MAX_PROMPT_TOKENS}\n\
         max_result_bytes = {MAX_RESULT_BYTES}\n\
         max_repeated_queries = {MAX_REPEATED_QUERIES}\n"
    )
}

struct World {
    s: Scenario,
    gateway: StubGateway,
}

impl World {
    fn new(factory: bool, missing_fact: bool) -> World {
        let gateway = StubGateway::serving(a_real_repair());
        let s = Scenario::new();
        s.write_work_item(WORK_ID, "open");
        let fixture = s.write_fixture_repo();
        s.append_config(&format!(
            "[agent]\n\
             model = \"a-model\"\n\
             base_url = \"{}\"\n\
             api_key = {{ env = \"{CREDENTIAL}\" }}\n\
             max_turns = 4\n\
             max_tokens = 512\n\
             max_changed_files = 4\n\
             deadline = \"300s\"\n\
             tool_timeout = \"300s\"\n\
             \n\
             [workspace]\n\
             root = {}\n\
             fixture = {}\n\
             check = {PASSES_ONCE_REPAIRED}\n\
             command_timeout = \"300s\"\n",
            gateway.base_url(),
            support::toml_string(&s.dir().join("workspaces")),
            support::toml_string(&fixture),
        ));
        if factory {
            s.append_config(&factory_table());
        }
        if !missing_fact {
            let at = s.stub_root().join(FACT_FILE);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, "the text the echo repeats\n").unwrap();
        }
        World { s, gateway }
    }

    fn launch(&self, binary: &Path, args: &[&str]) -> Launched {
        self.launch_with(binary, args, &[])
    }

    fn launch_with(&self, binary: &Path, args: &[&str], extra: &[(&str, &str)]) -> Launched {
        let mut command = std::process::Command::new(binary);
        for name in CREDENTIAL_VARS {
            command.env_remove(name);
        }
        command.env_remove(support::TRANSCRIPT_SWITCH);
        let out = command
            .args(args)
            .args(["--config", self.s.config_path().to_str().unwrap()])
            .env(CREDENTIAL, SENTINEL)
            .envs(extra.iter().copied())
            .output()
            .unwrap();
        Launched {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn inspect(&self, binary: &Path, capability: &str, input: &Value) -> Launched {
        let input = input.to_string();
        self.launch(
            binary,
            &[
                "inspect",
                INVOCATION_REF,
                "--capability",
                capability,
                "--input",
                &input,
                "--json",
            ],
        )
    }

    fn run(&self, binary: &Path, capability: &str) -> Launched {
        self.launch(
            binary,
            &["run", INVOCATION_REF, "--capability", capability, "--json"],
        )
    }
}

struct Launched {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Launched {
    fn payload(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or(Value::Null)
    }

    fn printed(&self, text: &str) -> bool {
        self.stdout.contains(text) || self.stderr.contains(text)
    }
}

fn hex64(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        text.len() == 64 && text.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
    })
}

fn plan_visible(payload: &Value) -> bool {
    let Some(nodes) = payload["plan"]["nodes"].as_array() else {
        return false;
    };
    let Some(edges) = payload["plan"]["edges"].as_array() else {
        return false;
    };
    payload["schema"] == "fiddle.inspect.v1"
        && !nodes.is_empty()
        && nodes.iter().all(|node| {
            node["path"].is_string()
                && hex64(&node["definition"])
                && edges.iter().any(|edge| edge["to"] == node["path"])
        })
}

fn fact_states(payload: &Value) -> Value {
    let states: serde_json::Map<String, Value> = payload["facts"]
        .as_array()
        .map(|facts| {
            facts
                .iter()
                .filter_map(|fact| {
                    Some((fact["fact"].as_str()?.to_string(), fact["state"].clone()))
                })
                .collect()
        })
        .unwrap_or_default();
    Value::Object(states)
}

fn required_facts_visible(payload: &Value, missing_fact: bool) -> bool {
    let Some(entry) = payload["facts"]
        .as_array()
        .and_then(|facts| facts.iter().find(|fact| fact["fact"] == FACT))
    else {
        return false;
    };
    match missing_fact {
        true => entry["state"] == "unavailable" && entry["binding"].is_null(),
        false => entry["state"] == "bound" && hex64(&entry["binding"]["digest"]),
    }
}

fn authority_and_bounds_visible(payload: &Value) -> bool {
    let authority = payload["authority"].as_array().is_some_and(|entries| {
        entries
            .iter()
            .any(|entry| entry["effect"] == EFFECT && entry["minimum"] == "human")
    });
    let bounds = &payload["bounds"];
    let claims = bounds["claims"].as_array().is_some_and(|claims| {
        claims
            .iter()
            .any(|claim| claim["resource"] == CLAIM && claim["units"] == 1)
    });
    authority
        && claims
        && bounds["budget"]
            == json!({
                "max_calls": MAX_CALLS,
                "max_processed_tokens": MAX_PROCESSED_TOKENS,
                "deadline": DEADLINE,
                "verification_calls": VERIFICATION_CALLS,
            })
        && bounds["resources"]
            == json!({
                "model_requests": MODEL_REQUESTS,
                "commands": COMMANDS,
                "provider_requests": PROVIDER_REQUESTS,
            })
        && bounds["context"]
            == json!({
                "max_prompt_tokens": MAX_PROMPT_TOKENS,
                "max_result_bytes": MAX_RESULT_BYTES,
                "max_repeated_queries": MAX_REPEATED_QUERIES,
                "reuse": "reference",
                "estimator": "conservative_bytes",
            })
        && bounds["lease"] == LEASE
        && bounds["plan"]["nodes"].as_u64()
            == payload["plan"]["nodes"].as_array().map(|n| n.len() as u64)
        && bounds["plan"]["max_nodes"].is_u64()
        && bounds["plan"]["max_bound"].is_u64()
}

fn forbidden_core_dependencies() -> Value {
    let closure = resolved_closure(&cargo_metadata(), "fiddle-core", Edges::Every);
    let mut found: Vec<&str> = CORE_FORBIDDEN
        .iter()
        .copied()
        .filter(|banned| closure.contains(*banned))
        .collect();
    found.sort_unstable();
    json!(found)
}

fn exercise(input: Value) -> Value {
    let operation = input["operation"].as_str().unwrap();
    let extension = input["extension"].as_str().unwrap();
    let missing_fact = input["missing_fact"].as_bool().unwrap();
    let binary = match input["binary"].as_str().unwrap_or("extension") {
        "extension" => capability_extension_binary(),
        "fiddle" => fiddle_binary(),
        other => panic!("no binary is named {other}"),
    };
    let capability_input = input.get("input").cloned().unwrap_or_else(echo_input);

    let world = World::new(true, missing_fact);
    let before = world.s.project_tree();
    let launched = match operation {
        "inspect" => world.inspect(binary, extension, &capability_input),
        "run" => world.run(binary, extension),
        other => panic!("no operation is named {other}"),
    };
    let after = world.s.project_tree();
    let payload = launched.payload();

    json!({
        "exit": launched.code,
        "stderr": launched.stderr,
        "plan_visible": plan_visible(&payload),
        "required_facts_visible": required_facts_visible(&payload, missing_fact),
        "fact_states": fact_states(&payload),
        "validity": payload["validity"],
        "authority_and_bounds_visible": authority_and_bounds_visible(&payload),
        "paid_calls": world.gateway.served(),
        "writes": tree_difference(&before, &after).len(),
        "entries_snapshotted": before.len(),
        "extension_plan_constructs": launched.code == Some(0)
            && payload["capability"]["id"] == extension
            && hex64(&payload["capability"]["contract"])
            && hex64(&payload["identities"]["plan_contract"])
            && plan_visible(&payload),
        "execution_available": payload["execution"]["available"],
        "credential_printed": launched.printed(SENTINEL),
        "forbidden_core_dependencies": forbidden_core_dependencies(),
    })
}

#[test]
fn expose_read_only_plan_inspection_and_extension_cli_acceptance() {
    let measured =
        exercise(json!({"operation":"inspect","extension":"fixture.echo","missing_fact":true}));
    assert_eq!(measured["plan_visible"], json!(true), "{measured:#}");
    assert_eq!(
        measured["required_facts_visible"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["authority_and_bounds_visible"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(measured["paid_calls"], json!(0), "{measured:#}");
    assert_eq!(measured["writes"], json!(0), "{measured:#}");
    assert_eq!(
        measured["extension_plan_constructs"],
        json!(true),
        "{measured:#}"
    );
    assert_eq!(
        measured["forbidden_core_dependencies"],
        json!([]),
        "{measured:#}"
    );
}

#[test]
fn a_missing_fact_is_unavailable_and_invalidates_while_a_bound_fact_clears_it() {
    let missing =
        exercise(json!({"operation":"inspect","extension":EXTENSION,"missing_fact":true}));
    let bound = exercise(json!({"operation":"inspect","extension":EXTENSION,"missing_fact":false}));

    assert_eq!(
        missing["fact_states"],
        json!({FACT: "unavailable"}),
        "{missing:#}"
    );
    assert_eq!(
        missing["validity"]["state"],
        json!("invalid"),
        "{missing:#}"
    );
    let reasons = missing["validity"]["reasons"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        reasons
            .iter()
            .any(|reason| reason.as_str().is_some_and(|text| text.contains(FACT))),
        "an unavailable fact must name itself among the validity reasons: {missing:#}"
    );

    assert_eq!(bound["fact_states"], json!({FACT: "bound"}), "{bound:#}");
    assert_eq!(bound["required_facts_visible"], json!(true), "{bound:#}");
    assert_eq!(
        bound["validity"],
        json!({"state": "valid", "reasons": []}),
        "{bound:#}"
    );

    for measured in [&missing, &bound] {
        assert_eq!(
            measured["execution_available"],
            json!(false),
            "{measured:#}"
        );
        assert_eq!(measured["paid_calls"], json!(0), "{measured:#}");
        assert_eq!(measured["writes"], json!(0), "{measured:#}");
        assert_eq!(measured["credential_printed"], json!(false), "{measured:#}");
    }
}

#[test]
fn observed_execution_is_refused_before_any_request_or_write() {
    for (binary, capability) in [("extension", EXTENSION), ("fiddle", "fixture_repair")] {
        let measured = exercise(json!({
            "operation": "run",
            "extension": capability,
            "missing_fact": false,
            "binary": binary,
        }));
        assert_eq!(measured["exit"], json!(2), "{binary}: {measured:#}");
        assert_eq!(measured["paid_calls"], json!(0), "{binary}: {measured:#}");
        assert_eq!(measured["writes"], json!(0), "{binary}: {measured:#}");
        assert_eq!(
            measured["credential_printed"],
            json!(false),
            "{binary}: {measured:#}"
        );
        let stderr = measured["stderr"].as_str().unwrap();
        assert!(
            stderr.contains("observed execution is unavailable"),
            "{binary}: the refusal must say why the form does not run, got {stderr}"
        );
    }
}

#[test]
fn the_request_log_and_the_byte_snapshot_see_a_legacy_run_that_calls_and_writes() {
    let world = World::new(false, true);
    let before = world.s.project_tree();
    let ran = world.run(fiddle_binary(), "fixture_repair");
    let after = world.s.project_tree();

    assert_eq!(ran.code, Some(0), "stderr = {}", ran.stderr);
    assert!(
        world.gateway.served() > 0,
        "the legacy repair reaches the model through the same [agent] table, and the request \
         log saw no request, so a zero from it proves nothing"
    );
    assert!(
        !tree_difference(&before, &after).is_empty(),
        "the legacy repair writes a report, and the byte snapshot saw no write, so a zero \
         from it proves nothing"
    );
    assert!(
        before.len() > 10,
        "the snapshot holds {} entries; it must cover the stub, report and Git namespaces",
        before.len()
    );
}

#[test]
fn the_core_binary_does_not_link_the_extension() {
    let core = exercise(json!({
        "operation": "inspect",
        "extension": EXTENSION,
        "missing_fact": false,
        "binary": "fiddle",
    }));
    assert_eq!(core["exit"], json!(2), "{core:#}");
    let refusal = core["stderr"].as_str().unwrap();
    assert!(
        refusal.contains("fiddle::factory::dispatch")
            && refusal.contains(&format!(
                "no linked capability is named `{EXTENSION}`, and this application links \
                 fiddle.brief"
            )),
        "the fiddle binary must refuse the id in factory dispatch, naming the one capability \
         it links, got {refusal}"
    );
    assert!(
        !refusal.contains("unknown capability"),
        "the legacy capability match must not gate a factory id, got {refusal}"
    );
    assert_eq!(core["extension_plan_constructs"], json!(false), "{core:#}");
    assert_eq!(core["writes"], json!(0), "{core:#}");
    assert_eq!(core["paid_calls"], json!(0), "{core:#}");

    let extended = exercise(json!({
        "operation": "inspect",
        "extension": EXTENSION,
        "missing_fact": false,
        "binary": "extension",
    }));
    assert_eq!(extended["exit"], json!(0), "{extended:#}");
    assert_eq!(
        extended["extension_plan_constructs"],
        json!(true),
        "{extended:#}"
    );
}

#[test]
fn a_boundary_input_the_declared_type_refuses_exits_2_without_writes() {
    let measured = exercise(json!({
        "operation": "inspect",
        "extension": EXTENSION,
        "missing_fact": false,
        "input": {"text": 3, "times": 2},
    }));
    assert_eq!(measured["exit"], json!(2), "{measured:#}");
    assert_eq!(measured["writes"], json!(0), "{measured:#}");
    assert_eq!(measured["paid_calls"], json!(0), "{measured:#}");
    let stderr = measured["stderr"].as_str().unwrap();
    assert!(
        stderr.contains("boundary input"),
        "the refusal must name the boundary input, got {stderr}"
    );
}

#[test]
fn strict_factory_selection_refuses_unknown_zero_and_inconsistent_limits() {
    let world = World::new(true, true);
    let base = world.s.config_text();
    let accepted = world.s.config_check_raw(&world.s.config_path());
    assert_eq!(
        accepted.status.code(),
        Some(0),
        "the seeded factory document must pass, stderr = {}",
        String::from_utf8_lossy(&accepted.stderr)
    );

    let cases: [(&str, String, &str); 10] = [
        (
            "unknown",
            base.replace("[factory]\n", "[factory]\nrecords = 1\n"),
            "unknown field in `factory`",
        ),
        (
            "zero",
            base.replace(
                &format!("max_processed_tokens = {MAX_PROCESSED_TOKENS}"),
                "max_processed_tokens = 0",
            ),
            "factory.budget.max_processed_tokens is 0",
        ),
        (
            "inconsistent",
            base.replace(
                &format!("verification_calls = {VERIFICATION_CALLS}"),
                &format!("verification_calls = {}", MAX_CALLS + 1),
            ),
            "verification_calls is 65 and factory.budget.max_calls is 64",
        ),
        (
            "absent-table",
            base.replace(
                &format!(
                    "[factory.context]\nmax_prompt_tokens = {MAX_PROMPT_TOKENS}\nmax_result_bytes = {MAX_RESULT_BYTES}\nmax_repeated_queries = {MAX_REPEATED_QUERIES}\n"
                ),
                "",
            ),
            "missing field `factory.context`",
        ),
        (
            "mode",
            base.replace("mode = \"observed\"", "mode = \"legacy\""),
            "unknown variant at `factory.mode`",
        ),
        (
            "confined",
            base.replace("\"trusted-host\"", "\"confined\""),
            "needs a [factory.confined] table",
        ),
        (
            "confined-zero-bound",
            format!(
                "{}[factory.confined]\nimage = {{ env = \"FIDDLE_WORKER_IMAGE\" }}\ncpus = 0\n\
                 memory_bytes = 1073741824\npids = 256\ntmp_bytes = 67108864\n",
                base.replace("\"trusted-host\"", "\"confined\"")
            ),
            "factory.confined.cpus is 0",
        ),
        (
            "price",
            base.replace(
                "[factory.budget]\n",
                "[factory.budget]\nmax_cost_micros = 5\n",
            ),
            "max_cost_micros needs a price profile",
        ),
        (
            "prefix",
            base.replace(
                &format!("record_prefix = \"{RECORD_PREFIX}\""),
                "record_prefix = \"fiddle/../meta\"",
            ),
            "is not a ref namespace",
        ),
        (
            "zero-resource",
            base.replace(&format!("commands = {COMMANDS}"), "commands = 0"),
            "factory.resources.commands is 0",
        ),
    ];
    let mut misses = Vec::new();
    for (name, text, named) in cases {
        assert_ne!(text, base, "{name}: the variant must change the document");
        let path = world.s.write_config_variant(&format!("{name}.toml"), &text);
        let refused = world.s.config_check_raw(&path);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        if refused.status.code() != Some(2) {
            misses.push(format!(
                "{name}: exit {:?}, stderr = {stderr}",
                refused.status.code()
            ));
        }
        if !stderr.contains(named) {
            misses.push(format!(
                "{name}: the refusal must name `{named}`, got {stderr}"
            ));
        }
        for collapsed in ["does not fit the schema", "<key>", "\u{1f}"] {
            if stderr.contains(collapsed) {
                misses.push(format!(
                    "{name}: the refusal must be fiddle's own rule, not `{collapsed}`, got {stderr}"
                ));
            }
        }
        if stderr.contains("fiddle/../meta") {
            misses.push(format!(
                "{name}: the refusal must not echo a value of the document, got {stderr}"
            ));
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

#[test]
fn routes_without_a_factory_table_keep_their_legacy_contract() {
    let world = World::new(false, true);

    let legacy = world.launch(fiddle_binary(), &["inspect", INVOCATION_REF, "--json"]);
    assert_eq!(legacy.code, Some(0), "stderr = {}", legacy.stderr);
    assert_eq!(legacy.payload()["schema"], json!("fiddle.inspect.v0"));

    let input = echo_input().to_string();
    let with_input = world.launch(
        fiddle_binary(),
        &["inspect", INVOCATION_REF, "--input", &input, "--json"],
    );
    assert_eq!(with_input.code, Some(2), "stderr = {}", with_input.stderr);
    assert!(
        with_input.stderr.contains("[factory]"),
        "an input outside an observed route must be refused, not ignored: {}",
        with_input.stderr
    );

    let extension = world.inspect(capability_extension_binary(), EXTENSION, &echo_input());
    assert_eq!(extension.code, Some(2), "stderr = {}", extension.stderr);
    assert!(
        extension.stderr.contains("[factory]"),
        "an application of factory capabilities refuses a document with no [factory] table: {}",
        extension.stderr
    );
}

#[test]
fn a_document_that_does_not_parse_reports_its_parse_error_before_any_capability_id() {
    let world = World::new(true, true);
    let malformed = format!("{}\n[factory\n", world.s.config_text());
    std::fs::write(world.s.config_path(), malformed).unwrap();

    for (command, launched) in [
        (
            "inspect",
            world.inspect(fiddle_binary(), EXTENSION, &echo_input()),
        ),
        ("run", world.run(fiddle_binary(), EXTENSION)),
    ] {
        assert_eq!(launched.code, Some(2), "{command}: {}", launched.stderr);
        assert!(
            launched.stderr.contains("the TOML is malformed"),
            "{command}: a document that does not parse must report its parse error, got {}",
            launched.stderr
        );
        assert!(
            !launched.stderr.contains("unknown capability"),
            "{command}: the legacy capability match must not answer for a document that does \
             not parse, got {}",
            launched.stderr
        );
    }
}

#[test]
fn an_extension_run_reads_the_transcript_switch_before_any_request() {
    let world = World::new(true, false);
    let input = echo_input().to_string();
    let launched = world.launch_with(
        capability_extension_binary(),
        &[
            "run",
            INVOCATION_REF,
            "--capability",
            EXTENSION,
            "--input",
            &input,
            "--json",
        ],
        &[(support::TRANSCRIPT_SWITCH, "true")],
    );
    assert_eq!(launched.code, Some(2), "{}", launched.stderr);
    assert!(
        launched
            .stderr
            .contains("fiddle::factory::transcript_switch"),
        "{}",
        launched.stderr
    );
    assert_eq!(world.gateway.served(), 0, "{}", launched.stderr);
}
