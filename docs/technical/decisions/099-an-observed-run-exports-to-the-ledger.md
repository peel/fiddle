# 099 — An observed run exports to the ledger

Status: accepted
Cites: crates/fiddle-cli/src/main.rs, crates/fiddle-cli/src/factory.rs, crates/fiddle-cli/src/render.rs, crates/fiddle-runtime/src/ledger/export.rs, crates/fiddle-runtime/src/ledger/usage.rs, crates/fiddle-runtime/src/agent/account.rs, crates/fiddle-runtime/src/factory/runner.rs, crates/fiddle-runtime/tests/factory_paid_paths.rs, crates/fiddle-acceptance/tests/factory_toil.rs, crates/fiddle-acceptance/tests/ledger_optional.rs, exported, observed_activation, ObservedRun, Calls, recording_calls, usage_gap, BudgetView, factory_run_json, an_observed_toil_run_exports_one_run_with_one_usage_line_for_its_model, an_account_logs_one_model_call_for_each_answered_request, an_account_logs_no_model_call_for_a_refused_or_failed_request, a_rerun_over_charged_requests_refuses_its_export_rather_than_report_part_of_them, a_call_log_names_its_agent_and_its_model, CallsLogged

## Context

fiddle-4izo, unit U4. ADR 096 amended ADR 095 so that only the legacy route exports: "An observed run exports no ledger batch." The observed route has no journal and no bundle, and the budget account held only the spend of each request, with no model name and no token split. So the observed route had no usage to export, and retiring the legacy route would remove the export.

## Decision

**An observed run exports one activation to the ledger when the document has a `[ledger]` table. Its usage lines come from the model requests the budget account answered.**

- `factory::run` gives a `Calls` log to `runner::Budget` when the `[agent]` model has a name. `Calls::new` refuses an empty agent or model name. Every `RequestAccount` the runner opens takes the log (`recording_calls`). An account that already holds another log is refused with `AccountError::CallsLogged`. `Accounted::completion` adds one `ModelCall` for each request the provider answers, with the `[agent]` model name and the reported tokens. A request refused before dispatch, or answered with an error, adds nothing.
- `RunReport` carries the logged calls and the start and finish times. `observed_activation` builds an `Activation` from them, with a newly minted attempt id, the run outcome and no artifacts or checks.
- `exported` in `crates/fiddle-cli/src/main.rs` projects and exports an activation for both routes. The observed route computes its `usage_gap` from two counts: the calls the account logged, and `BudgetView.actual.calls` read from the record. When the two differ, the export is refused with `UsageUnrecorded` and sends no partial usage, as ADR 095 requires.
- `factory_run_json` prints the export report under `export` for an observed run.

## Consequences

- This supersedes the sentence of ADR 096 that an observed run exports no ledger batch, and the matching note in ADR 095. Every other rule of ADR 095 applies to the observed export unchanged, because both routes call the same exporter.
- An unmetered observed run opens no account. The observed model steps send a request only through an account: the toil editor and review, the cve repair, the pull-request assessment and the brief each refuse with "runs only under an attempt envelope" when they have none. So such a run logs no call and charges none, and its export carries no usage line. This is read off `toil/factory.rs`, `cve/factory.rs`, `github/factory.rs` and `built_in.rs`; no test holds it.
- The binary that an extension builds with `fiddle_cli::factory::main` prints no `export` and exports nothing. Only the `fiddle` binary calls `exported`.
- `scripts/live-factory-ledger.sh` still refuses an observed document. fiddle-5waa can now measure the observed route.
- The log is held in memory for one process. `BudgetView.actual.calls` counts every call the record charged to the generation, over every run of it. So a rerun or a resume of a generation that already holds charges logs fewer calls than the record charged, and its export is refused with `UsageUnrecorded`, status `unexported`. The ledger gets no usage from that run rather than part of it. This also refuses a rerun whose earlier run already exported its calls.
- An observed run that ends in a `FactoryError` prints no report and exports nothing. This covers a rejection by acceptance (exit 12), a tail that waits for a human decision (exit 10) and a failure. `main.rs` returns from `factory::run(...).await?` before the export, so the calls of such a run never reach the ledger. Only a run that returns a `RunReport` exports.

Measured offline, by the tests in Cites:

- An observed toil run with `[ledger]` posts one batch with one `run.finished` record. Its usage holds one line for `a-model`, with `calls` equal to the 3 requests the stub gateway served and `input_tokens` 450. The run prints `export.status` `delivered`. The ledger token is in no output and no posted record (`an_observed_toil_run_exports_one_run_with_one_usage_line_for_its_model`).
- An account logs one call for an answered request, and none for a request refused before dispatch or answered with an error (`an_account_logs_one_model_call_for_each_answered_request`, `an_account_logs_no_model_call_for_a_refused_or_failed_request`).

- A rerun of an `eligible` toil run after its lease lapsed sends no request and reads 3 charged calls from the record. Its export is `unexported` with `usage_unrecorded`, observed 3 and recorded 0, and the ledger receives only the first run's batch (`a_rerun_over_charged_requests_refuses_its_export_rather_than_report_part_of_them`).
- A `human-gate` toil run with `[ledger]` exited 10 twice, once fresh and once after its lease lapsed, through `tail_awaiting` with no payload, after 3 served requests, and the ledger received no batch. This was measured once on 2026-12-04, with the log `t43-resume-measure.log`, and no test holds it.
