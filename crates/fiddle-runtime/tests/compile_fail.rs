#[test]
fn an_external_crate_cannot_construct_an_authorization() {
    trybuild::TestCases::new()
        .compile_fail("tests/compile_fail/authorized_effect_is_unforgeable.rs");
}

#[test]
fn a_malformed_effect_attribute_does_not_compile() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/compile_fail/effect_without_a_name.rs");
    cases.compile_fail("tests/compile_fail/effect_with_an_unknown_key.rs");
    cases.compile_fail("tests/compile_fail/effect_target_names_no_field.rs");
    cases.compile_fail("tests/compile_fail/effect_marks_no_payload_field.rs");
}

#[test]
fn a_count_of_variants_asked_of_something_that_has_none_does_not_compile() {
    trybuild::TestCases::new().compile_fail("tests/compile_fail/variant_count_on_a_struct.rs");
}

#[test]
fn a_target_that_names_an_issue_without_a_revision_does_not_compile() {
    trybuild::TestCases::new().compile_fail("tests/compile_fail/jira_target_without_revision.rs");
}

#[test]
fn the_jira_client_can_be_neither_printed_nor_serialized() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/compile_fail/jira_http_is_not_printable.rs");
    cases.compile_fail("tests/compile_fail/jira_http_is_not_serializable.rs");
}

#[test]
fn a_step_whose_input_is_not_the_previous_output_does_not_compile() {
    trybuild::TestCases::new().compile_fail("tests/compile_fail/capability_edge_type.rs");
}

#[test]
fn a_malformed_capability_declaration_does_not_compile() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/compile_fail/capability_missing_input.rs");
    cases.compile_fail("tests/compile_fail/capability_unknown_key.rs");
    cases.compile_fail("tests/compile_fail/capability_duplicate_metadata.rs");
    cases.compile_fail("tests/compile_fail/capability_bad_compose.rs");
    cases.compile_fail("tests/compile_fail/capability_without_compose.rs");
    cases.compile_fail("tests/compile_fail/capability_without_attribute.rs");
    cases.compile_fail("tests/compile_fail/capability_attribute_twice.rs");
    cases.compile_fail("tests/compile_fail/capability_empty_id.rs");
    cases.compile_fail("tests/compile_fail/capability_version_out_of_range.rs");
    cases.compile_fail("tests/compile_fail/capability_bare_unknown_key.rs");
    cases.compile_fail("tests/compile_fail/capability_unknown_key_with_a_generic_value.rs");
    cases.compile_fail("tests/compile_fail/capability_bare_known_key.rs");
    cases.compile_fail("tests/compile_fail/capability_input_with_two_types.rs");
}

#[test]
fn an_external_crate_cannot_write_a_record_without_a_grant() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/compile_fail/record_store_is_private.rs");
    cases.compile_fail("tests/compile_fail/record_grant_is_unforgeable.rs");
}

#[test]
fn an_external_crate_can_neither_forge_nor_rewrite_a_record_head() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/compile_fail/record_head_is_unforgeable.rs");
    cases.compile_fail("tests/compile_fail/record_head_is_not_rewritable.rs");
}

#[test]
fn an_external_crate_can_neither_forge_nor_replay_a_delivery_grant() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/compile_fail/delivery_grant_is_unforgeable.rs");
    cases.compile_fail("tests/compile_fail/delivery_grant_is_not_clonable.rs");
    cases.compile_fail("tests/compile_fail/delivery_grant_is_not_deserializable.rs");
}
