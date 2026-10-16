use fiddle_runtime::ledger::{
    EventPayload, Harness, LedgerRecordError, Name, Notes, RecordId, Ref, RefList, Refs,
    ReportedCost, RunEvent, RunFinished, RunStarted, StateChange, StateChanged, Timestamp, Trigger,
    Usage, UsageCounts, UsageLine, WriteBatch, WriteRecord,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const SCHEMA_ID: &str =
    "https://github.com/snowplow-devops/factory/ledger/schema/ledger.schema.json";
const PINNED_COMMIT: &str = "695f0ecaa6f893f27cb906a521d1f9ad39de6633";

#[test]
fn pin_typed_ledger_records_and_conformance_fixtures() {
    let measured = exercise(
        json!({"valid":["run-started","run-finished-usage-lines","state-check-passed"],"invalid":["non-uuid-id","negative-token-count","unknown-type"],"envelope":"$defs.batch"}),
    );
    assert_eq!(measured["valid_accepted"], json!(true));
    assert_eq!(measured["invalid_rejected"], json!(true));
    assert_eq!(measured["roundtrip_equal"], json!(true));
    assert_eq!(measured["legacy_root_used"], json!(false));
}

fn exercise(input: Value) -> Value {
    let envelope = input["envelope"]
        .as_str()
        .expect("the input names the envelope definition");
    let validator = Validator::compile(&definition_pointer(envelope));
    let valid = fixtures_named("valid", &input["valid"]);
    let invalid = fixtures_named("invalid", &input["invalid"]);

    let valid_accepted = valid
        .iter()
        .all(|doc| validator.accepts(doc) && writer_accepts(doc));
    let invalid_rejected = invalid
        .iter()
        .all(|doc| !validator.accepts(doc) && !writer_accepts(doc));

    let generated = written_body(&generated_batch());
    let roundtrip_equal = validator.accepts(&generated)
        && valid
            .iter()
            .chain(std::iter::once(&generated))
            .all(|doc| writer_roundtrip(doc).as_ref() == Some(doc));

    let legacy_root_used = validator.accepts(&legacy_entry());

    json!({
        "valid_accepted": valid_accepted,
        "invalid_rejected": invalid_rejected,
        "roundtrip_equal": roundtrip_equal,
        "legacy_root_used": legacy_root_used,
    })
}

#[test]
fn the_legacy_root_accepts_a_flat_entry_that_the_batch_definition_refuses() {
    let root = Validator::compile("#");
    let batch = Validator::compile("#/$defs/batch");
    assert!(
        root.accepts(&legacy_entry()),
        "{:?}",
        root.errors(&legacy_entry())
    );
    assert!(!batch.accepts(&legacy_entry()));
    let typed = fixture("valid", "run-started");
    assert!(batch.accepts(&typed));
    assert!(!root.accepts(&typed));
}

#[test]
fn every_valid_and_replay_fixture_validates_against_the_batch_definition() {
    let batch = Validator::compile("#/$defs/batch");
    let mut checked = 0;
    for dir in ["valid", "replay"] {
        for (name, doc) in fixture_dir(dir) {
            assert!(
                batch.accepts(&doc),
                "{dir}/{name} must validate: {}",
                batch.errors(&doc)
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 26, "23 valid and 3 replay fixtures are pinned");
}

#[test]
fn every_invalid_fixture_fails_for_the_reason_its_name_gives() {
    let batch = Validator::compile("#/$defs/batch");
    let expected: BTreeMap<String, Value> = serde_json::from_value(read_json(
        &ledger_dir().join("fixtures/expected_failures.json"),
    ))
    .expect("expected_failures.json maps a file to its def and message");
    let invalid = fixture_dir("invalid");
    let names: BTreeSet<String> = invalid.keys().map(|name| format!("{name}.json")).collect();
    assert_eq!(names, expected.keys().cloned().collect::<BTreeSet<_>>());
    assert_eq!(invalid.len(), 23);

    for (name, doc) in &invalid {
        assert!(!batch.accepts(doc), "invalid/{name} validated");
        let want = &expected[&format!("{name}.json")];
        let def = want["def"].as_str().expect("def is a string");
        let contains = want["contains"].as_str().expect("contains is a string");
        let own = Validator::compile(&format!("#/$defs/{def}"));
        let target = if def == "batch" {
            doc.clone()
        } else {
            doc["records"][0].clone()
        };
        assert!(
            !own.accepts(&target),
            "invalid/{name} validates against $defs/{def}; its named defect is gone"
        );
        let message = own.errors(&target);
        let phrase = boon_phrase(contains);
        assert!(
            message.contains(&phrase),
            "invalid/{name} against $defs/{def} does not say {phrase:?}:\n{message}"
        );
    }
}

#[test]
fn the_writer_refuses_every_invalid_fixture() {
    let invalid = fixture_dir("invalid");
    assert_eq!(invalid.len(), 23);
    let accepted: Vec<&String> = invalid
        .iter()
        .filter(|(_, doc)| writer_accepts(doc))
        .map(|(name, _)| name)
        .collect();
    assert!(accepted.is_empty(), "the writer accepted {accepted:?}");
}

#[test]
fn the_writer_accepts_exactly_the_fixtures_a_factory_token_may_write() {
    let batch = Validator::compile("#/$defs/batch");
    let person_or_relay: BTreeSet<&str> = [
        "edge-asserted",
        "edge-retracted",
        "record-with-factory",
        "state-gate-approved",
        "state-gate-sent-back",
        "state-via-webhook",
    ]
    .into_iter()
    .collect();
    let mut writable = 0;
    for dir in ["valid", "replay"] {
        for (name, doc) in fixture_dir(dir) {
            assert!(batch.accepts(&doc), "{dir}/{name} is schema-valid");
            if person_or_relay.contains(name.as_str()) {
                assert!(!writer_accepts(&doc), "{dir}/{name} is not a factory write");
            } else {
                assert_eq!(
                    writer_roundtrip(&doc).as_ref(),
                    Some(&doc),
                    "{dir}/{name} must round-trip through the typed writer"
                );
                writable += 1;
            }
        }
    }
    assert_eq!(writable, 20);
}

#[test]
fn a_factory_field_is_schema_valid_and_refused_by_the_writer() {
    let batch = Validator::compile("#/$defs/batch");
    let plain = fixture("valid", "run-started");
    let mut with_factory = plain.clone();
    with_factory["records"][0]["factory"] = json!("reference");

    assert!(batch.accepts(&plain));
    assert!(batch.accepts(&with_factory));
    assert!(writer_accepts(&plain));
    let refused = writer_decode(&with_factory).expect_err("a body factory field is refused");
    assert!(refused.contains("factory"), "{refused}");
}

#[test]
fn a_human_via_state_change_is_schema_valid_and_refused_by_the_writer() {
    let batch = Validator::compile("#/$defs/batch");
    let by_run = fixture("valid", "state-left-queue");
    let mut by_human = by_run.clone();
    let record = by_human["records"][0]
        .as_object_mut()
        .expect("a record is an object");
    record.remove("run_id");
    record.insert("via".into(), json!("human"));
    record.insert("actor".into(), json!("editor"));

    assert!(batch.accepts(&by_run));
    assert!(batch.accepts(&by_human), "{}", batch.errors(&by_human));
    assert!(writer_accepts(&by_run));
    let refused = writer_decode(&by_human).expect_err("a via: human write is refused");
    assert!(refused.contains("unknown field"), "{refused}");
}

#[test]
fn a_generated_batch_validates_and_round_trips() {
    let batch = Validator::compile("#/$defs/batch");
    let body = written_body(&generated_batch());
    assert!(batch.accepts(&body), "{}", batch.errors(&body));
    assert_eq!(body["records"].as_array().map(Vec::len), Some(11));
    assert_eq!(writer_roundtrip(&body), Some(body));
}

#[test]
fn a_batch_holds_at_most_a_thousand_records() {
    let at_cap = fixture("valid", "batch-of-1000");
    let over_cap = fixture("invalid", "batch-of-1001");
    assert_eq!(at_cap["records"].as_array().map(Vec::len), Some(1000));
    assert_eq!(over_cap["records"].as_array().map(Vec::len), Some(1001));
    assert!(writer_accepts(&at_cap));
    let refused = writer_decode(&over_cap).expect_err("1001 records are refused");
    assert!(refused.contains("1001"), "{refused}");

    let events = |count: usize| -> Vec<WriteRecord> {
        (0..count).map(|n| event(n, json!({"n": n}))).collect()
    };
    assert!(WriteBatch::new(events(1000)).is_ok());
    assert!(matches!(
        WriteBatch::new(events(1001)),
        Err(LedgerRecordError::TooManyRecords { count: 1001 })
    ));
}

#[test]
fn a_body_over_four_mebibytes_is_refused_before_it_is_sent() {
    let schema = Validator::compile("#/$defs/batch");
    let padded = |count: usize| -> WriteBatch {
        let records = (0..count)
            .map(|n| event(n, json!({"pad": "x".repeat(16_000)})))
            .collect();
        WriteBatch::new(records).expect("every record is within its own caps")
    };

    let under = padded(250);
    let body = under.encode().expect("250 padded events fit in 4 MiB");
    assert!(body.len() < 4 << 20, "{}", body.len());

    let over = padded(270);
    match over.encode() {
        Err(LedgerRecordError::BodyTooLarge { bytes }) => assert!(bytes > 4 << 20),
        other => panic!("270 padded events must exceed the body cap: {other:?}"),
    }
    let over_value = serde_json::to_value(&over).expect("the batch serializes");
    assert!(
        schema.accepts(&over_value),
        "the schema cannot count bytes, so the cap is the writer's own check"
    );
}

#[test]
fn a_run_reports_at_most_thirty_two_usage_lines_with_one_line_per_model() {
    let lines = |count: usize| -> Vec<UsageLine> {
        (0..count)
            .map(|n| usage_line(&format!("model-{n}"), 10))
            .collect()
    };
    assert!(Usage::new(lines(32)).is_ok());
    assert!(matches!(
        Usage::new(lines(33)),
        Err(LedgerRecordError::TooManyUsageLines { count: 33 })
    ));

    let distinct = vec![
        usage_line("claude-sonnet-5", 10),
        usage_line("claude-haiku-4-5", 5),
    ];
    let shared = vec![
        usage_line("claude-sonnet-5", 10),
        usage_line("claude-sonnet-5", 5),
    ];
    assert!(Usage::new(distinct).is_ok());
    assert!(matches!(
        Usage::new(shared),
        Err(LedgerRecordError::DuplicateModel { ref model }) if model == "claude-sonnet-5"
    ));

    let schema = Validator::compile("#/$defs/batch");
    let mut duplicated = fixture("valid", "run-finished-usage-lines");
    duplicated["records"][0]["usage"][1]["model"] = json!("claude-sonnet-5");
    assert!(
        schema.accepts(&duplicated),
        "the schema cannot see duplicate models, so the check is the writer's own"
    );
    let refused = writer_decode(&duplicated).expect_err("a shared model is refused");
    assert!(refused.contains("claude-sonnet-5"), "{refused}");
}

#[test]
fn a_usage_line_counts_at_least_one_token_kind() {
    assert!(matches!(
        UsageLine::new(
            "claude-sonnet-5",
            UsageCounts {
                calls: Some(3),
                ..UsageCounts::default()
            }
        ),
        Err(LedgerRecordError::UsageWithoutTokens { .. })
    ));
    assert!(UsageLine::new(
        "claude-sonnet-5",
        UsageCounts {
            cache_write_tokens: Some(0),
            ..UsageCounts::default()
        }
    )
    .is_ok());
    assert!(ReportedCost::new(-0.01).is_err());
    assert!(ReportedCost::new(f64::NAN).is_err());
    assert!(ReportedCost::new(0.0).is_ok());
}

#[test]
fn a_role_holds_at_most_sixty_four_refs() {
    let refs = |count: usize| -> Vec<Ref> {
        (0..count)
            .map(|n| Ref::parse(&format!("linear:DOC-{n}")).expect("a ref"))
            .collect()
    };
    assert!(RefList::new(refs(64)).is_ok());
    assert!(matches!(
        RefList::new(refs(65)),
        Err(LedgerRecordError::TooManyRefs { count: 65 })
    ));
    assert!(matches!(
        RefList::new(Vec::new()),
        Err(LedgerRecordError::EmptyRefList)
    ));
    assert!(matches!(
        Refs::new(None, None, None),
        Err(LedgerRecordError::NoRefs)
    ));
}

#[test]
fn a_ref_holds_at_most_two_hundred_fifty_six_bytes() {
    let ascii = |bytes: usize| format!("url:{}", "a".repeat(bytes - 4));
    assert!(Ref::parse(&ascii(256)).is_ok());
    assert!(matches!(
        Ref::parse(&ascii(257)),
        Err(LedgerRecordError::RefTooLong { bytes: 257 })
    ));

    let wide = format!("url:{}", "é".repeat(127));
    assert_eq!(wide.chars().count(), 131);
    assert_eq!(wide.len(), 258);
    assert!(matches!(
        Ref::parse(&wide),
        Err(LedgerRecordError::RefTooLong { bytes: 258 })
    ));

    let schema = Validator::compile("#/$defs/batch");
    let mut long = fixture("valid", "state-left-queue");
    long["records"][0]["refs"]["derived_from"][0] = json!(wide);
    assert!(
        schema.accepts(&long),
        "the schema counts characters, so the byte cap is the writer's own check"
    );
    assert!(!writer_accepts(&long));

    assert!(Ref::parse("PLAT-101").is_err());
    assert!(Ref::parse("Linear:DOC-1").is_err());
    assert!(Ref::parse("linear:").is_err());
    assert!(Ref::parse("linear:DOC\n1").is_err());
    assert!(Ref::parse("linear:DOC-1").is_ok());
}

#[test]
fn a_record_id_is_a_hyphenated_uuid() {
    assert!(RecordId::parse("2362daa6-83e6-56b5-a596-f5b412bcb789").is_ok());
    assert!(RecordId::parse("2362DAA6-83E6-56B5-A596-F5B412BCB789").is_ok());
    for bad in [
        "not-a-uuid",
        "2362daa683e656b5a596f5b412bcb789",
        "{2362daa6-83e6-56b5-a596-f5b412bcb789}",
        "2362daa6-83e6-56b5-a596-f5b412bcb78g",
        "2362daa6-83e6-56b5a-596-f5b412bcb789",
    ] {
        assert!(
            matches!(
                RecordId::parse(bad),
                Err(LedgerRecordError::InvalidUuid { .. })
            ),
            "{bad}"
        );
    }

    let mut renamed = fixture("valid", "state-left-queue");
    renamed["records"][0]["id"] = json!("not-a-uuid");
    assert!(!writer_accepts(&renamed));
}

#[test]
fn notes_and_event_payloads_respect_their_byte_caps() {
    assert!(Notes::new("é".repeat(2048)).is_ok());
    assert!(matches!(
        Notes::new(format!("{}a", "é".repeat(2048))),
        Err(LedgerRecordError::NotesTooLong { bytes: 4097 })
    ));

    let at_cap = json!("x".repeat((16 << 10) - 2));
    assert!(EventPayload::new(at_cap).is_ok());
    let over_cap = json!("x".repeat((16 << 10) - 1));
    assert!(matches!(
        EventPayload::new(over_cap),
        Err(LedgerRecordError::PayloadTooLarge { bytes: 16385 })
    ));
    let escaped = json!("<".repeat(3000));
    assert!(
        matches!(
            EventPayload::new(escaped),
            Err(LedgerRecordError::PayloadTooLarge { .. })
        ),
        "the server measures the payload as Go encodes it, with < escaped to six bytes"
    );
}

#[test]
fn names_and_timestamps_follow_the_spine_formats() {
    assert!(Name::parse("drafter").is_ok());
    assert!(Name::parse(&format!("a{}", "b".repeat(63))).is_ok());
    for bad in ["Drafter", "1drafter", "", "draf_ter", "drafter\n"] {
        assert!(Name::parse(bad).is_err(), "{bad:?}");
    }
    assert!(Name::parse(&format!("a{}", "b".repeat(64))).is_err());

    assert!(Timestamp::parse("2026-08-24T09:00:00Z").is_ok());
    assert!(Timestamp::parse("2026-08-24T09:00:00.123456Z").is_ok());
    for bad in [
        "2026-08-24T05:00:00-04:00",
        "2026-08-24T09:00:00z",
        "2026-08-24 09:00:00Z",
        "2026-13-24T09:00:00Z",
    ] {
        assert!(Timestamp::parse(bad).is_err(), "{bad}");
    }

    assert!(Harness::new("h".repeat(64)).is_ok());
    assert!(Harness::new("h".repeat(65)).is_err());
}

#[test]
fn a_state_change_carries_the_fields_its_kind_requires() {
    let schema = Validator::compile("#/$defs/batch");
    let mut passed_without_rule = fixture("valid", "state-check-passed");
    passed_without_rule["records"][0]
        .as_object_mut()
        .expect("a record is an object")
        .remove("rule");
    assert!(!schema.accepts(&passed_without_rule));
    assert!(!writer_accepts(&passed_without_rule));

    let mut shipped_with_queue = fixture("valid", "state-shipped");
    shipped_with_queue["records"][0]["queue"] = json!("publishing");
    assert!(schema.accepts(&shipped_with_queue));
    assert_eq!(
        writer_roundtrip(&shipped_with_queue).as_ref(),
        Some(&shipped_with_queue)
    );

    let mut halted_with_rule = fixture("valid", "state-halted");
    halted_with_rule["records"][0]["rule"] = json!("github:example-org/guides:docs/style.md");
    assert!(!schema.accepts(&halted_with_rule));
    assert!(!writer_accepts(&halted_with_rule));
}

#[test]
fn the_manifest_pins_every_vendored_file_to_its_upstream_blob() {
    let dir = ledger_dir();
    let manifest = read_json(&dir.join("MANIFEST.json"));
    assert_eq!(manifest["repository"], json!("snowplow-devops/factory"));
    assert_eq!(manifest["commit"], json!(PINNED_COMMIT));
    let files = manifest["files"].as_array().expect("files is an array");

    let mut listed = BTreeSet::new();
    for file in files {
        let path = file["path"].as_str().expect("path is a string");
        let upstream = file["upstream"].as_str().expect("upstream is a string");
        let blob = file["blob"].as_str().expect("blob is a string");
        assert_eq!(
            git_blob_hash(&dir.join(path)),
            blob,
            "{path} differs from {upstream} at {PINNED_COMMIT}"
        );
        assert!(listed.insert(path.to_string()), "{path} is listed twice");
    }

    let on_disk: BTreeSet<String> = files_under(&dir)
        .into_iter()
        .filter(|path| path != "MANIFEST.json")
        .collect();
    assert_eq!(listed, on_disk);
    assert_eq!(listed.len(), 52);
    for pinned in [
        "ledger.md",
        "ledger.schema.json",
        "fixtures/expected_failures.json",
    ] {
        assert!(listed.contains(pinned), "{pinned} is not pinned");
    }
}

struct Validator {
    schemas: boon::Schemas,
    index: boon::SchemaIndex,
}

impl Validator {
    fn compile(pointer: &str) -> Self {
        let schema = read_json(&ledger_dir().join("ledger.schema.json"));
        let mut schemas = boon::Schemas::new();
        let mut compiler = boon::Compiler::new();
        compiler.enable_format_assertions();
        compiler
            .add_resource(SCHEMA_ID, schema)
            .expect("the pinned schema loads");
        let index = compiler
            .compile(&format!("{SCHEMA_ID}{pointer}"), &mut schemas)
            .unwrap_or_else(|error| panic!("{pointer} compiles: {error:#}"));
        Validator { schemas, index }
    }

    fn accepts(&self, doc: &Value) -> bool {
        self.schemas.validate(doc, self.index).is_ok()
    }

    fn errors(&self, doc: &Value) -> String {
        match self.schemas.validate(doc, self.index) {
            Ok(()) => String::new(),
            Err(error) => format!("{error:#}"),
        }
    }
}

fn boon_phrase(go_phrase: &str) -> String {
    go_phrase
        .replace("'oneOf' failed", "oneOf failed")
        .replace("'not' failed", "not failed")
        .replace("missing property '", "missing properties '")
}

fn definition_pointer(envelope: &str) -> String {
    let name = envelope
        .strip_prefix("$defs.")
        .unwrap_or_else(|| panic!("{envelope} is not a $defs entry"));
    format!("#/$defs/{name}")
}

fn writer_decode(doc: &Value) -> Result<WriteBatch, String> {
    let batch: WriteBatch = serde_json::from_value(doc.clone()).map_err(|e| e.to_string())?;
    batch.encode().map_err(|e| e.to_string())?;
    Ok(batch)
}

fn writer_accepts(doc: &Value) -> bool {
    writer_decode(doc).is_ok()
}

fn writer_roundtrip(doc: &Value) -> Option<Value> {
    writer_decode(doc).ok().map(|batch| written_body(&batch))
}

fn written_body(batch: &WriteBatch) -> Value {
    let bytes = batch.encode().expect("the batch is within its caps");
    serde_json::from_slice(&bytes).expect("the body is JSON")
}

fn legacy_entry() -> Value {
    json!({
        "factory": "reference",
        "agent": "drafter",
        "run": "run-1",
        "session": "ses_01hzy3v9",
        "ts": "2026-08-24T09:00:00Z",
        "queue": "drafting",
        "action": "finish",
        "outcome": "drafted"
    })
}

fn id(n: usize) -> RecordId {
    RecordId::parse(&format!("00000000-0000-4000-8000-{n:012}")).expect("a uuid")
}

fn at(time: &str) -> Timestamp {
    Timestamp::parse(time).expect("a timestamp")
}

fn name(value: &str) -> Name {
    Name::parse(value).expect("a name")
}

fn reference(value: &str) -> Ref {
    Ref::parse(value).expect("a ref")
}

fn derived_from(value: &str) -> Refs {
    Refs::new(
        Some(RefList::new(vec![reference(value)]).expect("one ref")),
        None,
        None,
    )
    .expect("a role")
}

fn usage_line(model: &str, input: u64) -> UsageLine {
    UsageLine::new(
        model,
        UsageCounts {
            input_tokens: Some(input),
            ..UsageCounts::default()
        },
    )
    .expect("a usage line")
}

fn event(n: usize, payload: Value) -> WriteRecord {
    WriteRecord::RunEvent(RunEvent {
        id: id(n),
        actor: name("drafter"),
        run_id: id(999_999),
        occurred_at: at("2026-08-24T09:00:00Z"),
        kind: "tick".into(),
        payload: EventPayload::new(payload).expect("a small payload"),
    })
}

fn generated_batch() -> WriteBatch {
    let run = id(1);
    let state = |n: usize, change: StateChange, notes: Option<&str>| {
        WriteRecord::StateChanged(StateChanged {
            id: id(n),
            run_id: run.clone(),
            occurred_at: at("2026-08-24T09:05:00.250Z"),
            change,
            refs: derived_from("jira:ISP-263"),
            notes: notes.map(|text| Notes::new(text).expect("short notes")),
        })
    };
    let usage = Usage::new(vec![
        UsageLine::new(
            "claude-sonnet-5",
            UsageCounts {
                input_tokens: Some(60_110),
                output_tokens: Some(9_004),
                cache_read_tokens: Some(387_732),
                cache_write_tokens: Some(30_667),
                calls: Some(22),
                web_search_requests: Some(3),
                reported_cost: Some(ReportedCost::new(0.58).expect("a cost")),
            },
        )
        .expect("a usage line"),
        usage_line("claude-haiku-4-5", 1_200),
    ])
    .expect("two models");

    let records = vec![
        WriteRecord::RunStarted(RunStarted {
            id: id(2),
            actor: name("toil"),
            run_id: run.clone(),
            occurred_at: at("2026-08-24T09:00:00Z"),
            harness: Harness::new("fiddle").expect("a harness"),
            model: Some("claude-sonnet-5".into()),
            session: None,
            queue: Some(name("toil-intake")),
            trigger: Some(Trigger::Schedule),
            environment: Some("trusted-host".into()),
        }),
        state(
            3,
            StateChange::LeftQueue {
                queue: name("toil-intake"),
            },
            None,
        ),
        state(
            4,
            StateChange::EnteredQueue {
                queue: name("review"),
            },
            None,
        ),
        state(
            5,
            StateChange::CheckPassed {
                queue: name("review"),
                rule: reference("github:snowplow/fiddle:.github/workflows/ci.yml"),
            },
            None,
        ),
        state(
            6,
            StateChange::CheckFailed {
                queue: name("review"),
                rule: None,
            },
            Some("The reviewer flagged an unrelated edit."),
        ),
        state(
            7,
            StateChange::CheckpointReached {
                queue: name("publishing"),
                checkpoint: "canary-25".into(),
            },
            None,
        ),
        state(
            8,
            StateChange::Halted {
                queue: name("publishing"),
            },
            Some("Budget spent."),
        ),
        state(
            9,
            StateChange::Filed {
                queue: name("toil-intake"),
            },
            None,
        ),
        state(10, StateChange::Shipped { queue: None }, None),
        event(11, json!({"step": 3, "note": "diagnostic only"})),
        WriteRecord::RunFinished(RunFinished {
            id: id(12),
            actor: name("toil"),
            run_id: run,
            occurred_at: at("2026-08-24T09:30:00Z"),
            outcome: name("done"),
            notes: None,
            usage,
        }),
    ];
    WriteBatch::new(records).expect("eleven records")
}

fn ledger_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/ledger")
}

fn read_json(path: &Path) -> Value {
    let raw = std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_slice(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn fixture(dir: &str, name: &str) -> Value {
    read_json(&ledger_dir().join(format!("fixtures/{dir}/{name}.json")))
}

fn fixtures_named(dir: &str, names: &Value) -> Vec<Value> {
    let names = names
        .as_array()
        .unwrap_or_else(|| panic!("the input lists {dir} fixtures"));
    assert!(!names.is_empty(), "the input names no {dir} fixtures");
    names
        .iter()
        .map(|name| fixture(dir, name.as_str().expect("a fixture name is a string")))
        .collect()
}

fn fixture_dir(dir: &str) -> BTreeMap<String, Value> {
    let path = ledger_dir().join("fixtures").join(dir);
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())) {
        let file = entry.expect("a directory entry").path();
        let stem = file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("a fixture name")
            .to_string();
        found.insert(stem, read_json(&file));
    }
    assert!(!found.is_empty(), "no fixtures in {dir}");
    found
}

fn files_under(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("a readable directory") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let relative = path.strip_prefix(root).expect("under the root");
                found.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    found
}

fn git_blob_hash(path: &Path) -> String {
    let output = std::process::Command::new("git")
        .args(["hash-object", "--no-filters"])
        .arg(path)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git hash-object {}",
        path.display()
    );
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_string()
}
