# 099 — An observed run exports to the ledger

Status: accepted
Cites: crates/fiddle-cli/src/main.rs, crates/fiddle-cli/src/factory.rs, crates/fiddle-cli/src/render.rs, crates/fiddle-runtime/src/ledger/export.rs, crates/fiddle-runtime/src/ledger/usage.rs, crates/fiddle-runtime/src/agent/account.rs, crates/fiddle-runtime/src/factory/runner.rs, crates/fiddle-runtime/tests/factory_paid_paths.rs, crates/fiddle-acceptance/tests/factory_toil.rs, crates/fiddle-acceptance/tests/ledger_optional.rs, exported, observed_activation, ObservedRun, Calls, recording_calls, usage_gap, BudgetView, factory_run_json, an_observed_toil_run_exports_one_run_with_one_usage_line_for_its_model, an_account_logs_one_model_call_for_each_answered_request, an_account_logs_no_model_call_for_a_refused_or_failed_request, a_suspended_run_and_its_resume_export_every_charged_call_once, a_rejected_observed_run_exports_the_calls_it_charged, a_rerun_with_no_new_request_exports_no_usage_and_counts_nothing_twice, RunLog, run_logged, spent_before, a_call_log_names_its_agent_and_its_model, CallsLogged

## Context

fiddle-4izo, unit U4. ADR 096 amended ADR 095 so that only the legacy route exports: "An observed run exports no ledger batch." The observed route has no journal and no bundle, and the budget account held only the spend of each request, with no model name and no token split. So the observed route had no usage to export, and retiring the legacy route would remove the export.

## Decision

**An observed run exports one activation to the ledger when the document has a `[ledger]` table. Its usage lines come from the model requests the budget account answered.**

- `factory::run` gives a `Calls` log to `runner::Budget` when the `[agent]` model has a name. `Calls::new` refuses an empty agent or model name. Every `RequestAccount` the runner opens takes the log (`recording_calls`). An account that already holds another log is refused with `AccountError::CallsLogged`. `Accounted::completion` adds one `ModelCall` for each request the provider answers, with the `[agent]` model name and the reported tokens. A request refused before dispatch, or answered with an error, adds nothing.
- `main.rs` owns a `RunLog` and passes it to `factory::run_logged`. The log holds the start time, the capability, the `Calls` log, and `BudgetView.actual.calls` read from the record before the runner starts and again after it ends. The second read is made on success and when the runner returns an error. So `main.rs` still holds the calls and the charges when `factory::run_logged` returns a `FactoryError`.
- `observed_activation` builds an `Activation` from the log, with a newly minted attempt id, the run outcome and no artifacts or checks. A run that returns a `RunReport` takes its outcome from the report. A run that returns a `FactoryError` after it logged or was charged a call exports with an outcome named by its exit (`spent_before`): exit 10 is `Suspended`, which projects as class `waiting`. Exit 12 is `Rejected`, which projects as `handed_off`, as on the legacy route. Exit 11 is `Retryable`, and exits 2 and 20 are `Failed`; both project as `broken`. A `FactoryError` with no logged and no charged call exports nothing, as before. Its export is printed to stderr as `export = <status>`.
- `exported` in `crates/fiddle-cli/src/main.rs` projects and exports an activation for both routes. The observed `usage_gap` compares two counts from two sources: the calls this process logged, and the calls the record charged during this process (the second `actual.calls` minus the first). When the two differ, the export is refused with `UsageUnrecorded` and sends no partial usage, as ADR 095 requires. When the record was not read after a run that logged a call, the export is refused with `UsageUnread`.
- `factory_run_json` prints the export report under `export` for an observed run.

## Consequences

- This supersedes the sentence of ADR 096 that an observed run exports no ledger batch, and the matching note in ADR 095. Every other rule of ADR 095 applies to the observed export unchanged, because both routes call the same exporter.
- An unmetered observed run opens no account. The observed model steps send a request only through an account: the toil editor and review, the cve repair, the pull-request assessment and the brief each refuse with "runs only under an attempt envelope" when they have none. So such a run logs no call and charges none, and its export carries no usage line. This is read off `toil/factory.rs`, `cve/factory.rs`, `github/factory.rs` and `built_in.rs`; no test holds it.
- The binary that an extension builds with `fiddle_cli::factory::main` prints no `export` and exports nothing. Only the `fiddle` binary calls `exported`.
- `scripts/live-factory-ledger.sh` still refuses an observed document. fiddle-5waa can now measure the observed route.
- Each process exports the calls it charged and no others. A suspended run exports what it charged before it suspended, and its resume exports what the resume charged. No call is counted twice, and a rerun that sends no request exports no usage.
- A `FactoryError` returned before the runner, or by a completion step after it, leaves the second read unmade. When such a run logged a call, its export is refused with `UsageUnread`; it does not report a count that no record confirmed.
- The suspended export of an awaiting tail (exit 10 through `tail_awaiting`) takes the same `run_refusal` path as the rejected one. No test drives it.

Measured offline, by the tests in Cites:

- An observed toil run with `[ledger]` posts one batch with one `run.finished` record. Its usage holds one line for `a-model`, with `calls` equal to the 3 requests the stub gateway served and `input_tokens` 450. The run prints `export.status` `delivered`. The ledger token is in no output and no posted record (`an_observed_toil_run_exports_one_run_with_one_usage_line_for_its_model`).
- An account logs one call for an answered request, and none for a request refused before dispatch or answered with an error (`an_account_logs_one_model_call_for_each_answered_request`, `an_account_logs_no_model_call_for_a_refused_or_failed_request`).

- A toil run limited to 3 calls exhausts its budget after 1 served request and exits 10. A `fiddle budget raise` to 12 calls exits 0, and the resume exits 0 after 3 more requests. The ledger holds two batches with 1 and 3 calls (`a_suspended_run_and_its_resume_export_every_charged_call_once`).
- A toil run that acceptance rejects exits 12 after 3 served requests, posts one batch whose `run.finished` record has outcome `rejected` and 3 calls, and prints `export = delivered` to stderr (`a_rejected_observed_run_exports_the_calls_it_charged`).
- A rerun of an `eligible` toil run after its lease lapsed sends no request. Its export is `delivered` with an empty usage, so the ledger holds 3 calls over two batches (`a_rerun_with_no_new_request_exports_no_usage_and_counts_nothing_twice`).
