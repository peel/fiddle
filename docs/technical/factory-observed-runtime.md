# The observed capability runtime

Status: read off the source at 1a36954 and checked with `cargo metadata`. A sentence that names a test is held by an assertion in that test. A sentence that names no test is read off the source and claims nothing about a test. `scripts/tests/factory-doc-contracts.sh` compares this document with the code and prints each rule it applies and what it skips.
Cites: crates/fiddle-core/Cargo.toml, crates/fiddle-macros/src/lib.rs, crates/fiddle-macros/src/capability.rs, crates/fiddle-runtime/src/factory/registry.rs, crates/fiddle-runtime/src/factory/record.rs, crates/fiddle-runtime/src/factory/git_record.rs, crates/fiddle-runtime/src/factory/record_authority.rs, crates/fiddle-runtime/src/factory/lease.rs, crates/fiddle-runtime/src/factory/claim.rs, crates/fiddle-runtime/src/factory/effect_delivery.rs, crates/fiddle-runtime/src/factory/decision.rs, crates/fiddle-runtime/src/factory/legacy.rs, crates/fiddle-runtime/src/factory/reservation.rs, crates/fiddle-runtime/src/factory/budget.rs, crates/fiddle-runtime/src/factory/agent_profile.rs, crates/fiddle-runtime/src/factory/worker.rs, crates/fiddle-runtime/src/factory/docker_worker.rs, crates/fiddle-cli/src/factory.rs, crates/fiddle-cli/src/factory/built_in.rs, crates/fiddle-cli/src/exit.rs, crates/fiddle-acceptance/fixtures/capability-extension/src/lib.rs, crates/fiddle-acceptance/fixtures/capability-extension/src/main.rs, crates/fiddle-acceptance/tests/crate_boundary.rs, CORE_FORBIDDEN, CapabilityDefinition, CapabilityDescriptor, CapabilityRegistry, Registration, Application, Gate, Observing, WorkRecord, RecordHead, CompareResult, AuthorizedRecordUpdate, RECORD_UPDATED, AdmissionLease, ClaimPhase, DeliveryClass, Proposal, Approval, BudgetLimits, Usage, PriceProfile, AgentProfile, DevelopmentFeedback, TerminalKind, IsolationProfile, CONFINED_UNFINISHED, NO_CREDENTIAL_PATH, UNRESOLVED_EFFECT

This document describes how fiddle runs a capability on an observed route. [observed-operations.md](../factory/observed-operations.md) tells an operator how to run and recover it. [ADR 096](decisions/096-observed-capability-records-and-extension-boundaries.md) records why the record and the extension boundary have this shape. [ADR 097](decisions/097-agent-profiles-and-independent-acceptance.md) records why a profile cannot change acceptance.

## Where the observed route starts

A document with a `[factory]` table selects the observed route. `route` in `crates/fiddle-cli/src/factory.rs` looks only for the table. A document without it runs the legacy routes, unchanged, with the `fiddle.run.v0` and `fiddle.inspect.v0` schemas. `routes_without_a_factory_table_keep_their_legacy_contract` holds `fiddle.inspect.v0` for such a document. An observed route answers with `fiddle.inspect.v1`, `fiddle.run.v1` and `fiddle.budget.v1`. `expose_read_only_plan_inspection_and_extension_cli_acceptance` holds `fiddle.inspect.v1`, `run_linked_observed_capabilities_from_fiddle_with_deployment_clients` holds `fiddle.run.v1`, and `a_brief_suspended_on_budget_is_raised_through_fiddle_and_reruns_to_retained` holds `fiddle.budget.v1`.

The `fiddle` binary serves the observed route through `BUILT_IN`. An extension binary serves it through its own `Application` and `fiddle_cli::factory::main`.

## The crates

`cargo metadata` gives these normal dependencies at e436837.

| crate | depends on | holds |
| --- | --- | --- |
| `fiddle-core` | `blake3`, `fiddle-macros`, `serde`, `thiserror` | shared values and pure rules: identities, `BudgetLimits`, `Usage`, `TokenRates`, `Spent`, policy combination, outcomes |
| `fiddle-macros` | `proc-macro2`, `quote`, `syn` | the derives `Capability`, `Effect` and `VariantCount` |
| `fiddle-runtime` | `fiddle-core`, `fiddle-macros`, `rig-core`, `rig-agent`, `reqwest`, `tokio` and others | descriptors, plans, the record store, leases, claims, budgets, agent profiles, workers, adapters |
| `fiddle-cli` | `fiddle-core`, `fiddle-runtime`, `clap`, `toml` and others | configuration, application assembly, rendering, the exit codes |
| `capability-extension` | `fiddle-cli`, `fiddle-runtime`, and the external crates `async-trait`, `rig-core`, `serde`, `serde_json`, `schemars` and `tokio` | a statically linked extension, used as a fixture |

`fiddle_core_has_no_runtime_or_io_dependencies_anywhere_in_its_closure` walks the closure of `fiddle-core`. It fails on each name in `CORE_FORBIDDEN`: `tokio`, `rig-core`, `rig-agent`, `reqwest`, `hyper`, `mio`, `fiddle-runtime`, `fiddle-cli` and `capability-extension`. It also asserts that `fiddle-macros` and `blake3` are in that closure. `fiddle_core_performs_no_process_or_filesystem_access` greps the sources of `fiddle-core` for process, file, network, environment and clock calls. `no_crate_on_the_routing_path_links_the_extension` asserts that the extension links `fiddle-runtime` and `fiddle-cli`.

`fiddle-core` still holds the capability constants and the effect names of the legacy routes, such as `CVE_MITIGATE` and `ENSURE_PULL_REQUEST`. `compose_toil_through_the_observed_runtime` counts the shapes that composing `toil` added to `crates/fiddle-core` and asserts 0.

## What the macros generate

`#[derive(Capability)]` reads `#[capability(id, version, input, output)]`. It writes one `CapabilityDefinition` impl. The impl calls the inherent `compose` and `requirements` of the type, and builds the `CapabilityDescriptor` with `CapabilityDescriptor::of`. `generate_capability_descriptors_and_wiring_with_a_derive` asserts that the derived wiring equals a hand-written one, that the schemas match the types, and that the derive adds no I/O. The derive writes no routing and no domain logic. `a_malformed_capability_declaration_does_not_compile` holds 13 compile refusals.

`#[derive(Effect)]` reads `#[effect(name, minimum, target, state, error)]` and `#[payload]` fields. It writes a `const fn descriptor()` that returns an `EffectDescriptor`, and an `IntegrationOperation` impl. `a_malformed_effect_attribute_does_not_compile` holds 4 compile refusals.

## Add a capability without a core or routing edit

The worked example is `Echo` in `crates/fiddle-acceptance/fixtures/capability-extension/src/lib.rs`. Its binary is `crates/fiddle-acceptance/fixtures/capability-extension/src/main.rs`. The recipe uses these imports. `scripts/tests/factory-doc-contracts.sh` checks that each one equals a `use` statement of the fixture:

```rust
use std::sync::Arc;
use fiddle_cli::factory::{Application, Clients, FactSource, Gate};
use fiddle_runtime::effect::EffectDescriptor;
use fiddle_runtime::factory::plan::{step, Plan, PlanError, PureStep, StepFailure};
use fiddle_runtime::factory::registry::{
    Capability, ContractRequirements, EffectAuthority, Registration, ResourceClaim,
};
```

0. Make a crate that depends on `fiddle-runtime` and `fiddle-cli`, and on `serde`, `serde_json`, `schemars`, `tokio` and `async-trait`. The fixture manifest `crates/fiddle-acceptance/fixtures/capability-extension/Cargo.toml` is the example. The derive `Capability` comes from the `registry` import above, which re-exports `fiddle_macros::Capability`.
1. Declare the input and the output types. Each derives `serde::Serialize`, `serde::Deserialize` and `schemars::JsonSchema`. `EchoInput` and `EchoOutput` are the example.
2. Write each step as a `PureStep` with `requirements` and `run`. The `plan` import above gives `PureStep`, `step`, `Plan`, `PlanError` and `StepFailure`. `Repeat` is the example. A step names its facts, its effect authority, its resources and its acceptance in `ContractRequirements`.
3. Derive the capability. `Echo` carries `#[derive(Capability)]` and `#[capability(id = "fixture.echo", version = 1, input = EchoInput, output = EchoOutput)]`. Its inherent `requirements` and `compose` return the contract and the `Plan`.
4. Declare each effect that the capability names as an `EffectDescriptor`, from the `effect` import above. `PUBLISH_EFFECT` is the example. A capability that names an effect no linked descriptor holds does not assemble (`AssemblyError::UnknownEffect`).
5. Register the capability with `Registration::new`. `registrations` in the fixture returns `Registration::new(|| Ok(Echo))` with the others. The `Application` field needs the signature `fn(&Arc<Clients>) -> Vec<Registration>`; the fixture `main.rs` wraps the library list in `fn registrations(_clients: &Arc<Clients>) -> Vec<Registration>`.
5a. Bind each required fact. `Echo` names `fixture.text` in `facts` in `ContractRequirements`. The fixture links `static FACTS: &[FactSource] = &[FactSource { fact: TEXT_FACT, path: "facts/fixture.text" }]`, and fiddle reads that file under `[stub] root`. When the file exists, the node runs: `a_node_that_requires_a_stub_fact_runs_from_the_cli` holds this for `fixture.recite`, a capability in the fixture `main.rs` that requires the same fact. When the file is absent, `run` stops with `fiddle::factory::facts_unavailable` and exit 11, before any model request or record write: `a_run_whose_stub_fact_is_absent_waits_for_it_before_any_request_or_record` holds this. `inspect` then reports the fact as `unavailable` and the plan as invalid (`a_missing_fact_is_unavailable_and_invalidates_while_a_bound_fact_clears_it`). A fact that no linked source observes is `unlinked`, and `run` refuses it with `fiddle::factory::unready` and exit 2.
6. Assemble the binary. `APPLICATION` in the fixture `main.rs` is an `Application` with `effects`, `registrations`, `facts`, `gates` and `observing`. Its `main` calls `fiddle_cli::factory::main`.
7. Link a `Gate` for a capability whose plan has an agent step. Without one, `run` refuses the plan with `fiddle::factory::unsupported_form`. Link an `Observing` entry for a capability that reads live facts.

The extension edits no file in `fiddle-core`, `fiddle-runtime` or `fiddle-cli`. `CapabilityRegistry::assemble` checks the registrations at startup: a duplicate id, an unknown effect or a contract that does not derive refuses with exit 2. `compose` in `CapabilityRegistry` dispatches by id through the descriptor. No `match` lists the capabilities.

`no_crate_on_the_routing_path_links_the_extension` holds that core, runtime and the CLI do not link the extension. `the_core_binary_does_not_link_the_extension` holds that `fiddle` refuses `fixture.echo` with `fiddle::factory::dispatch` and exit 2. `expose_read_only_plan_inspection_and_extension_cli_acceptance` holds that `inspect` on the extension binary shows the plan, sends no model request and writes nothing.

The built-in routes use the same mechanism. `registrations` in `crates/fiddle-cli/src/factory/built_in.rs` registers `fiddle.brief`, `github.pull_request`, `fiddle.cve` and `toil`, and `BUILT_IN` links their gates and sources. Adding a capability to the `fiddle` binary edits that assembly. It edits no route match.

## The record

Each work has one record. `record_ref` in `RecordStore` names it `refs/fiddle/records/<factory.record_prefix>/<work key>` on the remote that `[factory.record]` names. The work key is `WorkKey::derive` of the project name and the invocation reference. The prefix is configuration: the tests use `fiddle/meta`, and fiddle sets no default.

A record commit holds `record.json`. It also holds an `artifacts` directory when the record retains a JSON or evidence artifact, and each such artifact is a blob in that directory. Its first parent is the previous record commit. Each retained candidate commit is another parent, so a fetch of the record also fetches every candidate it retains. A genesis commit, which holds an empty record for the work, is made only when the first record ever stored for the work retains a candidate. Then it is that record's first parent. The first record a run stores holds no outputs. On a metered run, opening the budget account stores it before the lease is acquired; otherwise the lease acquisition stores it. So a later record that retains a candidate has the previous record as its first parent and gets no genesis commit. `conditionally_publish_one_git_metadata_ref` holds the layout after `git gc --prune=now`: the first-parent chain decodes, it ends at a root commit, each candidate is a parent, and each JSON artifact is in `artifacts`. fiddle writes each commit with a fixed author and date.

`WorkRecord` holds `schema`, `work`, `generations`, `outputs`, `leases`, `reservations`, `claims`, `accounts` and `slots`. The schema is `fiddle.record.v1`. `WorkRecord::decode` refuses malformed JSON, an unknown field, a duplicate entry and a document over `MAX_RECORD_BYTES`, 1 MiB. `encode` in `WorkRecord` refuses another schema. `refuse_malformed_unbounded_duplicated_and_unreadable_records_and_artifacts` holds each of these refusals.

`compare_store` in `RecordStore` pushes with `--force-with-lease` against the expected revision. A moved ref is `CompareResult::Conflict`, and the caller reads `RecordHead` again. `conditionally_publish_one_git_metadata_ref` holds, against real Git, that of two writers with one expected revision, one stores and one conflicts.

The store refuses a repository that takes its Git directory or its objects from another repository, except a linked worktree. `a_redirected_repository_is_refused_and_its_corrected_twin_is_retained` and `a_linked_worktree_is_stored_and_a_borrowed_one_is_refused` hold this. It refuses a remote that a `url.*.insteadOf` rule or a configured remote of the same name can rewrite (`a_config_rewrite_or_alias_of_the_remote_is_refused`). `allowed_remote` accepts an absolute local path, a file URL, an https URL with no user information, an ssh URL and an scp-like address. `only_an_allowed_remote_form_opens_and_nothing_else_runs_git` holds each of these forms and the refusal of the others. Each Git call of the store runs with a cleared environment. `record_git` gives the Git client the `[github]` token only for an https remote on github.com that names the `[github]` repository (`credential_for`), and refuses another github.com repository, or a github.com remote with no `[github]` table, with exit 2 before Git runs. `only_a_github_remote_of_the_github_repository_gets_the_token` holds the rule, and `config_check_reaches_a_github_record_remote_with_the_github_token_and_prints_none_of_it` holds that the token reaches `ls-remote` in the header and prints nowhere. Every other remote gets no token, and ssh gets no SSH agent. ssh can still use a key file that it finds under ~/.ssh without the agent, and libcurl can still read ~/.netrc for an https host other than github.com. docs/BACKLOG.md argues this from the code; it is not measured. `only_a_networked_remote_without_a_token_is_told_it_has_no_credential` holds that `NO_CREDENTIAL_PATH` is added only for a networked remote that got no token. ADR 098 records the rule.

fiddle does not protect the record namespace on the remote. Any identity that can push to the remote can move a record ref. A moved ref is a conflict, and a record of another work is `StoreError::ForeignRecord`. `each_refusal_names_its_reason_and_its_corrected_twin_is_stored` holds the foreign-record refusal on a read and on a store.

## Every record write is an authorized effect

Each record update passes the effect executor as `factory.record_updated` (`RECORD_UPDATED`), with an Automatic minimum. `the_record_update_is_a_registered_automatic_effect` holds the name and the minimum. The rule is the stricter of `[factory.record]` `policy` and the `[github.policy]` row. `AuthorizedRecordUpdate` binds the work, the expected revision, the digest of the new record, the namespace, the repository and the remote. `authorize_record_updates_without_recursive_bookkeeping` holds the refusal of a grant with a changed work, revision, digest or namespace. `a_grant_minted_on_one_store_cannot_be_presented_to_another` holds it for a changed repository or remote. The record update traces to no journal, so bookkeeping does not record itself: `authorize_record_updates_without_recursive_bookkeeping` asserts 0 recursive claim writes. `DeliveryEffects::link` refuses `factory.record_updated` and `ledger.records_appended` as claimed effects (`the_link_refuses_native_bookkeeping_a_repeated_name_and_an_unspellable_one`).

A denied update, a store that cannot be read and a record that does not decode stop the run before a paid request or an effect. `authorize_record_updates_without_recursive_bookkeeping` holds the denied case: 0 paid calls and 0 domain effects. `an_unavailable_store_stops_observed_work_and_never_spells_the_remote_user` holds the unavailable case, for a deleted remote and an ssh remote. The record store is `pub(crate)`, and a grant cannot be built outside the runtime. `an_external_crate_cannot_write_a_record_without_a_grant` holds both as compile refusals. An agent step gets workspace tools. It gets no store and no client.

An observed route writes no attempt journal and no report bundle. The record takes their place. `[report] dir` holds only the acceptance and edit scratch directories.

## Admission and epochs

`AdmissionLease` holds the generation, the owner, a monotonic epoch and the expiry. The term is `[factory] lease`. A lease is acquired and renewed by a conditional record update. A reservation, a retained output, a fan-out slot and a new claim each check `current` in `AdmissionLease` against the record in the same update. `acquire_admission_epochs_through_record_compare_and_swap` holds that one owner is admitted, that the epoch increases, and that an output and a new claim from the expired owner are refused. `retention_outside_the_lease_and_unleased_retention_of_a_leased_generation_are_refused` holds the refusal of a retained output outside the lease.

## Effects after acceptance

Each tail step names a `DeliveryClass`.

| class | grant | recovery |
| --- | --- | --- |
| `Convergent` | the value | fiddle reads the destination first and writes nothing when it holds the payload; after a write it reads again, and a destination that still lacks the payload is `Unconverged` |
| `NativeKey` | a key derived from the effect identity and the payload digest | fiddle sends the write with that key and relies on the destination to keep one result per key |
| `Conditional` | an expected revision, which the proposal must name | a destination whose revision is no longer the expected one refuses the write, and fiddle reports `Stale`; an earlier write of the same effect and another writer read the same way |
| `Claimed` | a claim in the record | see below |

A claim is a `ClaimEntry` with the operation, the resource, the payload digest, the approval digest, the epoch, the phase and an optional dispatch bar. `ClaimPhase` is `Prepared`, `Applying`, `Committed`, `ProvenNotSent` or `Unknown`. The runner writes `Applying` to the record before it dispatches. An observed run that finds `Applying` or `Unknown` never dispatches again. It inspects the destination. A receipt settles the claim as `Committed`. A proof that nothing arrived settles it as `ProvenNotSent` only when the dispatch carried a bar that the proof matches: a deadline, a precondition or a fence. Then one dispatch follows. Any other inspection leaves `Unknown`, and the run suspends with `unresolved_effect` (`UNRESOLVED_EFFECT`).

Expiry of a lease does not release `Applying`. A stale worker may record the result of its own dispatch after a successor admits. That is not a fence at the destination. `persist_effect_claims_before_dispatch_and_preserve_unknown_delivery` holds that the claim is `applying` at dispatch, that expiry does not release it, and that the successor dispatches 0 times. `an_answer_that_never_arrives_is_unknown_and_is_never_redispatched` holds one dispatch and the reason `unresolved_effect`. `a_claimed_dispatch_is_proven_unsent_only_behind_a_bar_it_carried` holds one dispatch after a proof behind each bar, and none without a bar. `a_stale_worker_records_the_result_of_its_own_dispatch_after_supersession` holds the stale receipt. `ClaimPhase` is separate from `EffectPhase`, which still classifies adapter errors as inspect or apply.

## Approval binds one exact proposal

A `Proposal` binds the request, the channel and the conversation, the question, the deciders, the candidate artifact, the effect identity, the payload hash and the fact bindings. Its identity is a digest of all of them. An `Approval` carries the decision and that digest. A redirect is recorded in the record, and every later reply to the proposal is refused. An approval whose proposal was redirected before delivery is refused. `validate_exact_approval_bindings_and_authoritative_redirection` holds that a changed candidate, payload or fact invalidates the approval, and that a reply after a redirect is refused. `an_approval_whose_proposal_was_redirected_before_delivery_is_refused` holds that delivery waits and writes nothing. No route of this build calls `decide` in `crates/fiddle-runtime/src/factory/decision.rs`, so no observed route records a human approval; only the tests drive it. The legacy `propose_change` route still asks a person: it publishes a decision request on the Jira issue for a `jira:` invocation, and otherwise on the pull request the run opened or found for its branch, and a later run acts on the reply through its own decision path, for `ensure_pull_request_ready`, whose minimum is human.

## Legacy effects

An observed tail adopts a legacy result only when the destination holds exactly one result under the legacy identity, with the same resource, payload and state (`assess` in `crates/fiddle-runtime/src/factory/legacy.rs`). With no result under that identity, the tail writes the effect once. When the legacy facts carry an approval, the tail carries it only when the effect, the payload and the head are unchanged (`carried` in `crates/fiddle-runtime/src/factory/legacy.rs`). If one of them changed, the tail writes nothing, and the run waits with `fiddle::factory::tail_awaiting` and exit 10. No observed route answers that wait: the tail takes an approval only from the legacy facts of the destination, so a rerun waits again. No built-in observed destination supplies a legacy approval: the CVE filing and publication, the pull request answer and the forge publication each pass none. Two or more results, or one result whose resource, payload or state differs, write nothing, and the run suspends with `unresolved_effect` and exit 10. A legacy identity that names another effect than the observed proposal writes nothing, and the run fails with `fiddle::factory::failed` and exit 20. `adopt_verified_legacy_outputs_without_duplicating_effects` holds the exact adoption, the refusal of an ambiguous or mismatched result, and 0 duplicate effects. `write_once_where_no_legacy_result_exists_and_carry_only_an_unchanged_legacy_approval` holds one write when no result exists, the refusal of another identity, and that an approval with a changed payload is not carried.

## Budgets

`BudgetLimits` and `Usage` are pure values in `fiddle-core`. The runtime keeps one account per generation in the record. An attempt reserves an envelope before it sends a request. It settles the envelope once, as measured or unknown. An unknown settlement charges the whole envelope. An admitted attempt holds one open envelope at a time. The verification allowance is withheld from the limits before implementation starts. `reserve_and_settle_durable_attempt_envelopes_exactly_once` holds that unknown usage is not refunded, that no envelope settles twice, that a restart does not reset the account, and that the verification allowance stays. `one_admitted_attempt_holds_one_open_envelope_at_a_time` holds the one open envelope.

`GenerationId::of` hashes the request key, which holds no pull request. A restart and a new pull request keep the same account. `run_integrated_restart_races_and_required_live_acceptance` asserts 0 generation budget resets through the CLI.

A money limit needs `[factory.prices]` and a conservative `[factory.provider]` contract. `strict_factory_selection_refuses_unknown_zero_and_inconsistent_limits` holds the refusal of `max_cost_micros` without `[factory.prices]`. `PriceProfile` holds a revision, a currency, and fresh-input, cache-read, cache-write and output rates in micros per million tokens (`rates_are_micros_per_million_tokens_and_a_charge_rounds_up_once`, `a_reservation_prices_every_input_token_at_the_dearest_input_rate_and_keeps_the_revision`). `Pricing::conservative` refuses a provider that does not report usage for each request, cannot cap the output, or reports reasoning beside the output (`a_money_limit_needs_a_conservative_provider_contract`). An operator raises the limits with `fiddle budget raise`, and an amendment that lowers a limit or raises none is refused (`only_an_explicit_increase_by_a_named_operator_amends_the_account`). The run never raises them: `reserve_and_settle_durable_attempt_envelopes_exactly_once` asserts that only the amendment raised a limit.

## Agent profiles and acceptance

`AgentProfile` describes the producer: model, reasoning, guides, context policy, feedback, tools, sensors and repairs. `IsolationProfile` describes where commands run. The two are separate keys in `[factory]`. `DevelopmentFeedback` is `FinalGate`, `OnDemand` or `OnFailure`. Each profile is approved against the acceptance digest of the gate (`admit` in `Selected`). A profile cannot add a tool, a sensor or a repair that the capability does not approve. `TerminalKind` is `Finished`, `NoChange`, `NeedsInput` or `Rejected`. ADR 097 gives the reasons.

The default profile is `current`: `FinalGate`, with no guides, sensors or repairs. Of the built-in gates, only the `fiddle.cve` gate approves other profiles, the four pilot arms. It links no developer, so `run` refuses a profile with guides or with feedback other than `FinalGate`. `current` and `minimal` remain. `the_cve_gate_selects_only_the_pilot_profiles_it_can_run` holds this for the five profile ids. `fiddle pilot` runs all four arms on a local corpus.

The only measured comparison is paid run 8 in [profile-pilot-results.md](../factory/profile-pilot-results.md). It ran 2 of 6 case kinds, 16 trials, and 15 were accepted. Every interval overlaps, so no arm is shown better, and no profile is promoted. No retry ran, so the run does not test `on_failure`.

## Isolation

`factory.isolation_profile` is required, and it is `trusted-host` or `confined`. `trusted-host` runs commands on this host. `confined` needs `[factory.confined]` with a pinned image, CPU, memory, process and scratch bounds, and absolute cache paths. The worker container gets `--network none`, `--cap-drop ALL`, `no-new-privileges`, a read-only root and bounded scratch. Its user comes from the operator's uid and gid: a root uid gives `65534:65534` with any gid, a non-root uid with gid 0 gives `<uid>:65534`, and any other pair is used as it is. `validate_confined_prerequisites_without_silent_fallback` holds that an invalid confined declaration is refused and that the run does not fall back to the host.

A confined run is not available in this build. After a preflight passes, `run` stops with `fiddle::factory::confined_unfinished` and exit 2 (`CONFINED_UNFINISHED`). The agent file tools and the acceptance gate do not run in the worker yet. A missing Docker, image or cache stops the run with `fiddle::factory::worker_unavailable` and exit 2. fiddle never falls back to the host.

## The ledger

The ledger adapter is direct HTTP through `LedgerClient` (ADR 095). Only the legacy route exports a batch. An observed run sends no batch, even when the document has a `[ledger]` table. This is read off `dispatch` in `crates/fiddle-cli/src/main.rs`. No `factory_*` acceptance test names `records_appended` or whoami.

## Exit codes

`exit::code` in `crates/fiddle-cli/src/exit.rs` maps every run outcome and every refusal to its number. A second interrupt exits 130 directly (`EXIT_INTERRUPTED` in `crates/fiddle-cli/src/main.rs`), and a usage error that clap finds exits with clap's own code. `each_fan_out_refusal_maps_to_its_own_error_and_exit` and `each_admission_and_claim_failure_maps_to_its_own_error_and_exit` hold the exit of the refusals they list. `exit_code_for` in `crates/fiddle-cli/src/main.rs` classifies a legacy refusal, and `exit` in `FactoryError` classifies an observed refusal. [observed-operations.md](../factory/observed-operations.md) lists each code.

## What is not verified

- No observed run has written a record to a remote that needs a credential.
- No observed run has exported to a live ledger.
- No confined run has passed the acceptance gate inside a worker.
- No profile comparison covers the four omitted case kinds of the pilot manifest.
