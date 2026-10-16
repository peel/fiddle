# 095 — The ledger export is an effect that cannot change the run

Status: accepted; amended 2026-10-16 so an endpoint with a user name or a password is refused, the spool has no default location, and no batch is posted before whoami answers; amended 2026-10-16 so every configuration error renders from a redacted copy of the source
Cites: crates/fiddle-runtime/src/ledger/client.rs, crates/fiddle-runtime/src/ledger/spool.rs, crates/fiddle-runtime/src/ledger/export.rs, crates/fiddle-runtime/src/ledger/project.rs, crates/fiddle-runtime/src/journal.rs, crates/fiddle-runtime/src/orchestration.rs, crates/fiddle-runtime/src/effect/registry.rs, crates/fiddle-cli/src/config.rs, crates/fiddle-cli/src/main.rs, crates/fiddle-cli/src/render.rs, crates/fiddle-acceptance/tests/ledger_optional.rs, LedgerClient, Spool, AppendRecords, RECORDS_APPENDED, Exporter, ExportReport, ExportStatus, ModelMeter, MeteredModel, ModelCall, model_calls, usage_gap, project_unexported, ActivationReport, spool_outside_workspace, ledger_rule, names_userinfo, ENDPOINT_NAMES_USERINFO, UrlCredentials, hold, an_endpoint_that_carries_a_user_or_a_password_is_refused_and_never_echoed, a_ledger_with_no_spool_location_is_refused_before_any_run, an_identity_check_the_ledger_cannot_answer_spools_the_batch_and_posts_nothing, an_endpoint_from_the_variable_that_carries_a_user_or_a_password_is_refused_and_never_echoed, invalid, redacted_source, moved_span, CREDENTIAL_KEYS, a_userinfo_endpoint_beside_an_unknown_key_is_never_echoed, a_userinfo_endpoint_beside_a_bad_type_is_never_echoed, a_written_ledger_token_after_an_unknown_key_is_never_echoed, a_written_agent_api_key_beside_an_unknown_key_is_never_echoed, every_credential_value_and_every_url_with_userinfo_is_redacted_and_nothing_else, the_refusal_of_a_credential_does_not_repeat_it, LEDGER_URL_ENV, LEDGER_TOKEN_ENV, SPOOL_ENV, add_optional_ledger_configuration_and_preserve_domain_results, a_public_run_that_asks_a_model_exports_one_usage_line_per_model_it_called, a_model_that_reports_only_a_total_is_unreported_and_the_export_refuses, an_export_flushes_the_spool_before_it_writes_its_own_batch, a_spool_inside_the_agent_workspace_is_refused_explicit_or_resolved, config_check_reports_the_factory_identity_and_refuses_what_it_cannot_trust, a_usage_that_reports_only_a_total_is_unreported, a_bearer_is_never_sent_over_plain_http_to_a_remote_host, a_request_timeout_the_ledger_reports_is_retryable, a_server_failure_is_retryable_and_separate_from_contract_refusals, a_credential_refusal_stops_the_flush_and_keeps_every_line, a_usage_overflow_refuses_the_export_and_keeps_the_report, docs/technical/RUNBOOKS.md

## Context

`fiddle-9sy4`, task 1.e of epic `fiddle-uk8f`. Tasks 1.a to 1.d built the typed records, the HTTP client, the spool and the projection of one activation. No run used them. No run recorded a model call, so an export would have said that no model ran. The lead amendment to the bean lists seven items that the exporter wiring must hold, and this record is item 7.

## Decision

**A run exports one batch through a `ledger.records_appended` effect after its report bundle is published. The export reports its own status in a separate `export` section, and it changes nothing that the run decided.**

### Direct HTTP

`LedgerClient` sends `GET /v1/whoami` and `POST /v1/records` with reqwest. No SDK, no Go bridge and no CLI subprocess is on the runtime path. The pinned contract is `tests/fixtures/ledger/ledger.md` at upstream revision `695f0ecaa6f893f27cb906a521d1f9ad39de6633`.

### HTTPS, with one exception

The contract says bearer tokens travel over HTTPS only. `LedgerClient` also accepts plain `http` to a loopback host: `localhost`, `127.0.0.0/8` or `::1`. A local ledger and the test ledgers use that. Plain `http` to any other host is `LedgerClientError::InsecureUrl`, and no request is sent. `a_bearer_is_never_sent_over_plain_http_to_a_remote_host` holds this.

### No credential in the URL, amended

An endpoint that names a user name or a password (`names_userinfo`) is refused in two places. A written `endpoint` is refused when the configuration is read (`ENDPOINT_NAMES_USERINFO`), with exit 2. `LedgerClient::new` refuses any URL with userinfo as `LedgerClientError::UrlCredentials`, which covers an endpoint read from a variable. Neither refusal repeats the URL. `an_endpoint_that_carries_a_user_or_a_password_is_refused_and_never_echoed` measures that neither config check nor a run prints the user name or the password in stdout or stderr, that config check names the reason, and that a run exits 2 with no model call. `an_endpoint_from_the_variable_that_carries_a_user_or_a_password_is_refused_and_never_echoed` holds the client refusal for a URL in `FACTORY_LEDGER_URL`: config check exits 2 and names the endpoint as the URL in that variable, and a run completes with exit 0 and reports the export `refused` with refusal `unusable`, with no request to the ledger. With the client refusal removed, config check exited 11 after a timed-out whoami.

### Redacted excerpts

Every configuration error renders from a redacted copy of the source, made once in `invalid` in `crates/fiddle-cli/src/config.rs`. That covers a TOML or schema error from `parsed`, and the two refusals that `load` adds after parsing. `redacted_source` replaces every string value of a key in `CREDENTIAL_KEYS` (`token`, `api_key` and `user`, in any table), and every string that holds `://` and names userinfo, with `"<redacted>"` in the same quotes. `moved_span` moves the error's span by the length that each replacement adds or removes, so the caret still points at the line it named. Before this, only a refusal whose own message was the credential refusal or the userinfo refusal was redacted, and only the span it pointed at. An unknown key or a bad type in the same table printed the line next to it unredacted. `a_userinfo_endpoint_beside_an_unknown_key_is_never_echoed`, `a_userinfo_endpoint_beside_a_bad_type_is_never_echoed`, `a_written_ledger_token_after_an_unknown_key_is_never_echoed` and `a_written_agent_api_key_beside_an_unknown_key_is_never_echoed` hold this for config check and for a run, and `every_credential_value_and_every_url_with_userinfo_is_redacted_and_nothing_else` holds the rule.

### What spools

A batch spools only when the ledger cannot answer: no connection, a 5xx status, 408 or 429. `LedgerClientError::retryable` is true for exactly those. 408 and 429 are in the list because both say "try later" and not "this batch is wrong". `a_request_timeout_the_ledger_reports_is_retryable` and `a_server_failure_is_retryable_and_separate_from_contract_refusals` hold this. A 400, 401, 403 or 409, a person token and a failed spool write are never spooled. They are reported. The exporter asks whoami before anything else. When whoami cannot be answered, it posts nothing, does not flush, and spools the batch with `Spool::hold`. The cause names the identity check, so an unverified token never writes. `an_identity_check_the_ledger_cannot_answer_spools_the_batch_and_posts_nothing` holds this.

### The flush

Before the exporter posts a new batch, it flushes the spool, as `ledger.md` says the SDK does. Older batches then arrive before newer ones. The flush continues past a line that the ledger refuses for its content, keeps that line, and lists it in `export.flushed.refused`. It stops at the first credential refusal (401, 403, a person token or a whoami subject outside the contract) and keeps every remaining line, because every later line would fail the same way. After a credential refusal the exporter posts nothing. `an_export_flushes_the_spool_before_it_writes_its_own_batch` and `a_credential_refusal_stops_the_flush_and_keeps_every_line` hold the order and the stop. The continuation past a content refusal is read off `Spool::flush` and no row isolates it.

### Usage is refused, never truncated

Every model call goes through `MeteredModel`. The CLI wraps each of the five gateway models it builds: the toil ambiguity review, and the model it gives to `fixture_repair`, `propose_change`, `cve_mitigate` and the workflow capabilities. A capability passes clones of that model to each agent step, evaluate step and language interpretation it runs, so each of their calls is counted. This build starts no child agent. `ModelMeter` writes each answered call to the attempt journal through `FileJournal::record_model_call`. A call made before the journal exists waits in the meter until `attempt` attaches the journal. `attempt` reads `model_calls` before it publishes the bundle and supersedes the journal.

A call whose usage holds only `total_tokens` is unreported, because zero input and zero output tokens are not complete usage. `a_usage_that_reports_only_a_total_is_unreported` holds this. An unreported call, a total over the counter range, too many usage lines, a journal that cannot be read, or a meter that counted more calls than the journal holds (`usage_gap`) refuses the whole export with status `unexported`. The exporter never sends part of the usage as if it were all of it. `a_usage_overflow_refuses_the_export_and_keeps_the_report` holds the overflow case.

### The spool is outside the workspace, amended

The spool location is the written `spool`, else `FACTORY_LEDGER_SPOOL` (`SPOOL_ENV`). There is no default. The first text of this record named `~/.factory/spool`. The file in that directory is named after the factory that whoami answers (`Spool::locate`), so it could not be reached when the ledger could not. `spool_outside_workspace` now refuses a `[ledger]` table with neither setting, and the remedy names both. `a_ledger_with_no_spool_location_is_refused_before_any_run` holds this.

The agent's tools can read and write under `[workspace] root`. `spool_outside_workspace` also refuses a spool path inside that root. It compares the paths as written and through symbolic links. Each refusal is a configuration error, exit 2, before any model is asked.

### The effect

`AppendRecords` is a registered effect with an Automatic minimum. Its payload is the batch's record ids and the digest of its encoding. Delivery is NativeKey: the ledger enforces the record ids, so a replay of the same batch counts as duplicates and not as new records. The executor combines the deployment rule before it applies the effect. A `deny` rule sends nothing and reports `denied`. The effect trace is held in memory and printed as `export.steps`. It is not the attempt journal, and no receipt of the export goes into a later batch.

### One projection

`project` builds the `Projection` once. The run report prints `Projection::activation` as `activation`, and the exporter posts the batch from the same value. A run with no `[ledger]` table uses `project_unexported`, so the report has the same `activation` section and the export status is `unconfigured`.

### Precedence

`[ledger]` values win. With no `endpoint`, fiddle reads `FACTORY_LEDGER_URL` (`LEDGER_URL_ENV`). With no `token`, it reads `FACTORY_LEDGER_TOKEN` (`LEDGER_TOKEN_ENV`). This is the one place the rule is applied, in `TryFrom<LedgerDocument>` in `crates/fiddle-cli/src/config.rs`.

## Consequences

- `fiddle run --json` has two more keys, `activation` and `export`. The keys it had before keep their values. The report bundle on disk does not change.
- The exit code, the outcome, the effects and the bundle are the same under each of the six export conditions that `add_optional_ledger_configuration_and_preserve_domain_results` runs: no ledger, a ledger that accepts, an unreachable ledger, a refused token, a refused batch and a denying policy.
- `fiddle config check` asks whoami when `[ledger]` is present. A person token, a refused token or a URL with userinfo exits 2. An unreachable ledger exits 11.
- A `[ledger]` table must name a spool, or the host must set `FACTORY_LEDGER_SPOOL`.
- `[github.policy]` lists `ledger.records_appended` because every registered effect has a row there. The export applies the stricter of that row and `[ledger] policy` (`Config::ledger_rule`), and `config check` prints the combined rule as `ledger.policy`.
- The activation does not yet carry produced artifacts or check facts from the run. A run exports `run.started`, `run.finished` and the queue moves that `[ledger.outcomes]` declares, and no check record. Mapping the run's checks and produced artifacts is later work.
- `RunOutcome::Rejected` maps to `handed_off`, and `Retryable` and `Failed` map to `broken`. A deployment maps those classes to ledger outcomes in `[ledger.outcomes]`.

Measured on 2026-10-16, with logs: the first six rows of `crates/fiddle-acceptance/tests/ledger_optional.rs` pass. Six removal probes ran in three batches, each against the whole file. Without the flush, the flush row saw one POST and not two. Without the workspace check, the spool row exited 0 and not 2. With a refused export mapped to exit 20, the six-mode row saw exit codes `[0,0,0,20,20,0]`. Without metering, the usage row saw `usage: []` and the total-only row saw `delivered`. With `total_tokens` counted, the total-only row saw `delivered`. Without `env_clear` on workspace commands, the six-mode row found the token in the check's environment. In each batch the rows the probe did not touch passed. No probe isolates the config check row.

Amendment, measured on 2026-10-16, with logs: the userinfo row, the spool-location row and the identity-check row each failed on `b3ac9e9`. The userinfo row exited 11 and printed the URL. The spool-location row exited 0. The identity-check row posted nothing and spooled one batch, and failed because the cause did not name the identity check. With both userinfo refusals, the spool-location refusal and the identity branch removed in one batch, those three rows failed and the other six passed. With only the configuration-time userinfo refusal removed, the userinfo row failed because the config check refusal echoed the written URL, so that refusal now names only "the configured URL". With the same removal on the corrected tree, the refusal printed neither the URL nor its userinfo, and the row failed only on its configuration-time reason text. Second amendment, measured on 2026-10-16, with logs: the four excerpt rows failed on `758cd33`, each because config check printed the value: `secret` beside an unknown key and beside a bad type, the written ledger token, and the written model key. With `invalid` given the raw source, those four rows, the written-URL row, `config_check_reports_the_factory_identity_and_refuses_what_it_cannot_trust` and the unit test `the_refusal_of_a_credential_does_not_repeat_it` failed, and the other eight `ledger_optional` rows passed. Not measured: a live ledger.
