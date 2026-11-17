# 096 — An observed capability keeps its work in a Git record and links without a core edit

Status: accepted
Cites: crates/fiddle-runtime/src/factory/record.rs, crates/fiddle-runtime/src/factory/git_record.rs, crates/fiddle-runtime/src/factory/record_authority.rs, crates/fiddle-runtime/src/factory/claim.rs, crates/fiddle-runtime/src/factory/registry.rs, crates/fiddle-macros/src/capability.rs, crates/fiddle-cli/src/factory.rs, crates/fiddle-cli/src/main.rs, crates/fiddle-acceptance/tests/crate_boundary.rs, crates/fiddle-acceptance/fixtures/capability-extension/src/lib.rs, WorkRecord, RecordStore, CompareResult, AuthorizedRecordUpdate, RECORD_UPDATED, ClaimPhase, UNRESOLVED_EFFECT, CapabilityDefinition, CapabilityRegistry, Registration, Application, BUILT_IN, CORE_FORBIDDEN, NO_CREDENTIAL_PATH, conditionally_publish_one_git_metadata_ref, authorize_record_updates_without_recursive_bookkeeping, an_external_crate_cannot_write_a_record_without_a_grant, an_answer_that_never_arrives_is_unknown_and_is_never_redispatched, no_crate_on_the_routing_path_links_the_extension, the_core_binary_does_not_link_the_extension, generate_capability_descriptors_and_wiring_with_a_derive, compose_toil_through_the_observed_runtime, routes_without_a_factory_table_keep_their_legacy_contract

## Context

fiddle-cezi, task 9.g of epic fiddle-uk8f. The legacy routes keep an attempt journal and a report bundle on the host, and they derive the next step from external objects. After a partial failure, a run repeated the creative work, and each capability added a constant to `fiddle-core` and a scheme row to the CLI (ADR 022).

## Decision

**Keep the accepted outputs, leases, reservations, claims, accounts and slots of one work in one Git record branch, and write it only by a conditional push through the `factory.record_updated` effect. Declare a capability with `#[derive(Capability)]`, register it in the `Application` of a binary, and dispatch it by id. Keep `fiddle-core` to shared values and pure rules.**

The record is `refs/heads/<factory.record_prefix>/<work key>`. A commit holds `record.json`, and an `artifacts` directory of JSON and evidence blobs when the record retains any, and each retained candidate commit is a parent. `compare_store` in `RecordStore` pushes with `--force-with-lease`, and a moved ref is `CompareResult::Conflict`. A claimed effect writes `ClaimPhase::Applying` before it dispatches. A run never dispatches an `Applying` or `Unknown` claim again, and an inspection that proves nothing suspends with `UNRESOLVED_EFFECT`.

## Consequences

- An accepted output survives the process, and the candidate is reachable from the record. `conditionally_publish_one_git_metadata_ref` holds that each candidate is a parent of the record after `git gc --prune=now`. `an_answer_that_never_arrives_is_unknown_and_is_never_redispatched` holds that a second run reads the `Unknown` claim and dispatches nothing. Each record write is a push. The store gives Git no token and no SSH agent (`NO_CREDENTIAL_PATH`), so a remote that needs a credential is unavailable in this build.
- An extension links without a core or a routing edit. `no_crate_on_the_routing_path_links_the_extension` holds that core, runtime and the CLI do not link the extension. `the_core_binary_does_not_link_the_extension` holds that `fiddle` refuses the extension's id. `generate_capability_descriptors_and_wiring_with_a_derive` holds that the derived wiring equals a hand-written one. `compose_toil_through_the_observed_runtime` counts 0 core additions for `toil`. What was given up: dynamic loading. An extension is its own binary, and the `fiddle` binary links only `BUILT_IN`.
- The record replaces the journal and the bundle on an observed route. The record update writes no claim for itself: `authorize_record_updates_without_recursive_bookkeeping` asserts 0 recursive claim writes. This amends ADR 010. An observed route needs `--capability` and `--input`, and the scheme selects nothing. This amends ADR 022. An observed run exports no ledger batch. This amends ADR 095, and no test holds that sentence.
- fiddle does not protect the record namespace on the remote. An identity that can push there can move a record. fiddle then reports a conflict, and it cannot tell a hostile write from a second worker.
- This build has no command that settles an `Unknown` claim. Only an inspection of the destination settles it. A document without `[factory]` keeps the legacy routes. `routes_without_a_factory_table_keep_their_legacy_contract` holds that it answers `fiddle.inspect.v0`.

## Where the code differs from the plan

The plan of task 9.g named a fixed branch `fiddle/meta/<work-digest>`; the prefix is configuration, and `fiddle/meta` is only the value the tests use. The plan named four parts of the record update grant; `AuthorizedRecordUpdate` also binds the repository and the remote. The plan listed seven record fields; `WorkRecord` also holds `accounts` and `slots`. The plan expected a confined worker for every command; a confined run refuses after its preflight. The plan expected the ledger to record observed runs; only the legacy route exports.
