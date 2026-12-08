# 096 — An observed capability keeps its work in a Git record and links without a core edit

Status: accepted; the record ref and the credential superseded by [098](098-records-live-in-the-target-repository.md); the settling of an `Unknown` Jira-create claim superseded by [100](100-an-unindexed-jira-create-settles-by-bounded-absence.md); the claim identity amended 2026-12-08 (below)
Cites: crates/fiddle-runtime/src/factory/record.rs, crates/fiddle-runtime/src/factory/git_record.rs, crates/fiddle-runtime/src/factory/record_authority.rs, crates/fiddle-runtime/src/factory/claim.rs, crates/fiddle-runtime/src/factory/registry.rs, crates/fiddle-macros/src/capability.rs, crates/fiddle-cli/src/factory.rs, crates/fiddle-cli/src/main.rs, crates/fiddle-acceptance/tests/crate_boundary.rs, crates/fiddle-acceptance/fixtures/capability-extension/src/lib.rs, WorkRecord, RecordStore, CompareResult, AuthorizedRecordUpdate, RECORD_UPDATED, ClaimPhase, UNRESOLVED_EFFECT, CapabilityDefinition, CapabilityRegistry, Registration, Application, BUILT_IN, CORE_FORBIDDEN, NO_CREDENTIAL_PATH, conditionally_publish_one_git_metadata_ref, authorize_record_updates_without_recursive_bookkeeping, an_external_crate_cannot_write_a_record_without_a_grant, an_answer_that_never_arrives_is_unknown_and_is_never_redispatched, no_crate_on_the_routing_path_links_the_extension, the_core_binary_does_not_link_the_extension, generate_capability_descriptors_and_wiring_with_a_derive, compose_toil_through_the_observed_runtime, routes_without_a_factory_table_keep_their_legacy_contract, crates/fiddle-runtime/src/factory/effect_delivery.rs, DeliveryExecutor, AdmissionLease, a_generation_keeps_one_claim_across_its_retries_and_a_new_generation_takes_its_own, a_second_generation_extends_the_pull_request_the_first_opened, a_second_generation_finds_the_ticket_the_first_filed_and_files_nothing, adopt_verified_legacy_outputs_without_duplicating_effects

## Context

fiddle-cezi, task 9.g of epic fiddle-uk8f. The legacy routes keep an attempt journal and a report bundle on the host, and they derive the next step from external objects. After a partial failure, a run repeated the creative work, and each capability added a constant to `fiddle-core` and a scheme row to the CLI (ADR 022).

## Decision

**Keep the accepted outputs, leases, reservations, claims, accounts and slots of one work in one Git record ref, and write it only by a conditional push through the `factory.record_updated` effect. Declare a capability with `#[derive(Capability)]`, register it in the `Application` of a binary, and dispatch it by id. Keep `fiddle-core` to shared values and pure rules.**

The record is `refs/fiddle/records/<factory.record_prefix>/<work key>` (ADR 098). A commit holds `record.json`, and an `artifacts` directory of JSON and evidence blobs when the record retains any, and each retained candidate commit is a parent. `compare_store` in `RecordStore` pushes with `--force-with-lease`, and a moved ref is `CompareResult::Conflict`. A claimed effect writes `ClaimPhase::Applying` before it dispatches. An observed run never dispatches an `Applying` or `Unknown` claim again, and an inspection that proves nothing suspends with `UNRESOLVED_EFFECT`.

## Consequences

- An accepted output survives the process, and the candidate is reachable from the record. `conditionally_publish_one_git_metadata_ref` holds that each candidate is a parent of the record after `git gc --prune=now`. `an_answer_that_never_arrives_is_unknown_and_is_never_redispatched` holds that a second run reads the `Unknown` claim and dispatches nothing. Each record write is a push. ADR 098 states which remote gets a credential (`NO_CREDENTIAL_PATH`).
- An extension links without a core or a routing edit. `no_crate_on_the_routing_path_links_the_extension` holds that core, runtime and the CLI do not link the extension. `the_core_binary_does_not_link_the_extension` holds that `fiddle` refuses the extension's id. `generate_capability_descriptors_and_wiring_with_a_derive` holds that the derived wiring equals a hand-written one. `compose_toil_through_the_observed_runtime` counts 0 core additions for `toil`. What was given up: dynamic loading. An extension is its own binary, and the `fiddle` binary links only `BUILT_IN`.
- The record replaces the journal and the bundle on an observed route. The record update writes no claim for itself: `authorize_record_updates_without_recursive_bookkeeping` asserts 0 recursive claim writes. This amends ADR 010. An observed route needs `--capability` and `--input`, and the scheme selects nothing. This amends ADR 022. An observed run exports no ledger batch. This amends ADR 095, and no test holds that sentence.
- fiddle does not protect the record namespace on the remote. An identity that can push there can move a record. fiddle then reports a conflict, and it cannot tell a hostile write from a second worker.
- This build has no command that settles an `Unknown` claim. Only an inspection of the destination settles it. A document without `[factory]` keeps the legacy routes. `routes_without_a_factory_table_keep_their_legacy_contract` holds that it answers `fiddle.inspect.v0`.

## Where the code differs from the plan

The plan of task 9.g named a fixed branch `fiddle/meta/<work-digest>`; the prefix is configuration, and `fiddle/meta` is only the value the tests use. The plan named four parts of the record update grant; `AuthorizedRecordUpdate` also binds the repository and the remote. The plan listed seven record fields; `WorkRecord` also holds `accounts` and `slots`. The plan expected a confined worker for every command; a confined run refuses after its preflight. The plan expected the ledger to record observed runs; only the legacy route exports.

## Amendment — a claim names its generation, 2026-12-08

fiddle-bo7w, before U8 of fiddle-4izo. The user chose option A (fiddle-4izo fix RULINGS item 12).

Measured before this change (fiddle-loop log `fix/logs/b4-measure.log`, at 397eeceb): an observed `fiddle.cve` run opened pull request #7 and committed the claims for its branch and its pull request. A second generation of the same work, with a new candidate and a change request on #7, exited 20: "the claim … binds a different payload". A claim's id was the digest of its effect id alone, and the effect id names the project, the reference, the effect and the resource, but no generation. Claims stay in the record, and `run_renewing` compares the identity before the phase, so every later generation met the earlier generation's committed claim.

**A claim's id is now the digest of the effect id and the `GenerationId` of the lease that delivers it.** `DeliveryExecutor::claim_renewing` takes the generation from the `AdmissionLease` of the request.

- A retry inside one generation finds its own claim and never sends twice. A new generation takes new claims, and the earlier generation's claims stay in the record as its history.
- Effect ids, markers and resources do not change. An adapter reads the destination as before: the push is lease-checked, the pull request for a branch is found and reused, and the Jira filing finds an issue by its marker.
- Legacy adoption matches on the effect id, as before.
- A claim written by an earlier build names no generation, so a run of this build does not find it. No deployment ran the observed route before this change, so no record holds one.

Measured after this change (fiddle-loop log `fix/logs/b5-generation-claims.log`):

- A retried generation sends once and keeps one claim; a second generation sends its own effect and the record holds two committed claims with two ids (`a_generation_keeps_one_claim_across_its_retries_and_a_new_generation_takes_its_own`).
- The second cve generation exits 0, the branch moves to its candidate, pull request #7 is reused with one POST in all, and the record holds both generations' branch claims (`a_second_generation_extends_the_pull_request_the_first_opened`).
- A second cve generation over an advisory the first already filed exits 0 and files nothing (`a_second_generation_finds_the_ticket_the_first_filed_and_files_nothing`).
- Legacy adoption keeps its measurements (`adopt_verified_legacy_outputs_without_duplicating_effects`).
