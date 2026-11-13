# Profile pilot results

Status: paid run 1 (at 6d59f84) launched 16 of 16 trials and is not a result. cve-repair was accepted 0 of 8 and no-change 5 of 8. Every failed trial ended on a report answer from LiteLLM's /v1/messages that carried no usage and no readable content. That is an integration defect, and that run recorded it as model_failed. Such an answer is now an `unreadable` fault, which stops the pilot. No profile is promoted.
Cites: fiddle-b3ec, fiddle-uk8f, scripts/compare-factory-profiles.sh, scripts/tests/factory-profile-pilot.sh, scripts/test-compare-factory-profiles.sh, tests/fixtures/factory/cve-pilot.json, tests/fixtures/factory/cve-pilot-corpus.json, tests/fixtures/factory/pilot-cve, tests/fixtures/factory/profile-pilot.json, tests/fixtures/factory/profile-pilot-corpus.json, crates/fiddle-runtime/src/factory/comparison.rs, crates/fiddle-runtime/src/factory/pilot.rs, crates/fiddle-runtime/tests/factory_comparison.rs, crates/fiddle-runtime/tests/factory_pilot_corpus.rs, Pilot::launch, PilotAccount, Omission, TRIAL_CEILING_MICROS

## Scope

The pilot runs one capability, `cve_mitigate`, locally against a fixed corpus. It runs 4 arms x 2 cases x 2 trials = 16 trials.

| case | kind | base | expected disposition |
| --- | --- | --- | --- |
| cve-repair | cve_repair | `pilot-cve/vulnerable` at 3afd8235 | finished, accepted by the oracle |
| no-change | no_change | `pilot-cve/fixed` at b8d738af | no_change; a trial that edits fails |

The manifest declares the 4 other kinds omitted, each with its reason. The full 6-case manifest, `profile-pilot.json`, pins no corpus and still refuses.

## Corpus

Both cases read the same fixed advisory, `pilot-cve/advisory.json` (CVE-2025-22869, golang.org/x/crypto v0.31.0, fixed in v0.35.0).
The base of each case is a Git commit built from tracked files with a fixed author, committer and date, so its SHA is stable. `factory_pilot_corpus.rs` rebuilds both bases and recomputes the source, case and acceptance digests. Each must equal the manifest pin.

The oracle is `pilot-cve/oracle/fiddle/acceptance/cve.sh`. It is written apart from the code under test. It passes only when `go.mod` requires golang.org/x/crypto v0.35.0, neither `go.mod` nor `go.sum` names v0.31.0, and `go test ./...` passes against the module proxy in `fiddle/acceptance/proxy`. It fails on the vulnerable base and passes on the fixed base.

## How to run it

The offline check makes no paid call:

```bash
scripts/compare-factory-profiles.sh --check-manifest tests/fixtures/factory/cve-pilot.json
```

The paid pilot needs the totals that the operator approves, a fiddle document and an empty evidence directory. Each total must equal the manifest budget.

The document is `tests/fixtures/factory/cve-pilot-fiddle.toml`. It holds no secret: `[agent]` reads its base URL from `FIDDLE_PILOT_BASE_URL` and its key from `LITELLM_API_KEY`. It needs every table it names:

| table | what the pilot needs from it |
| --- | --- |
| `[project]`, `[stub]`, `[report]` | the document must load; `[stub]` and `[report]` are relative to the working directory |
| `[agent]` | `model = "claude-sonnet-5-5"` and `protocol = "messages"`; without `protocol` the agent speaks chat-completions, and `fiddle pilot` refuses |
| `[factory]` | `mode = "observed"`, `record_prefix`, `lease`, `isolation_profile`, `agent_profile` |
| `[factory.budget]`, `[factory.resources]`, `[factory.context]` | the factory section must load |
| `[factory.provider]` | `protocol = "messages"`, `reports_usage = true`, `caps_output = true` |

`fiddle pilot` refuses, with exit 2 and before any request, unless `[agent]`, the manifest model and `[factory.provider]` all name the messages protocol. Run the launch from the checkout root, inside `nix develop`, so that `go` and `git` are on the PATH:

```bash
mkdir -p .fiddle/pilot/stub /path/to/empty-evidence-dir
FIDDLE_PILOT_MAX_CALLS=2000 \
FIDDLE_PILOT_MAX_TOKENS=900000000 \
FIDDLE_PILOT_MAX_COST_MICROS=90000000 \
FIDDLE_PILOT_CONFIG=tests/fixtures/factory/cve-pilot-fiddle.toml \
FIDDLE_PILOT_EVIDENCE=/path/to/empty-evidence-dir \
FIDDLE_PILOT_BASE_URL=<the LiteLLM base URL> \
FIDDLE_BIN=target/release/fiddle \
scripts/compare-factory-profiles.sh --manifest tests/fixtures/factory/cve-pilot.json
```

`LITELLM_API_KEY` must already be set in the environment. Add `FIDDLE_PILOT_CAPTURE=1` to keep every model exchange under `<evidence dir>/capture`. Each request writes `<arm>-<case>-<trial>-<index>-request.json` (method, path, headers, body) and `<index>-response.json` (status, headers, body). Authorization, API-key, token, secret and cookie headers are never written, and the key is scrubbed from every captured text. The script checks everything offline, prints `HANDING OFF: 16 planned trials`, and runs `fiddle --config <document> pilot --manifest <manifest> --evidence <dir> --root <checkout>`. `fiddle pilot` checks the same totals again, plus the evidence directory, the provider contract, the model name and the protocol, before its first request. It writes each trial's report under `<dir>/trials` as soon as that trial ends, and `<dir>/comparison.json` when all 16 trials ran. If the record ledger fails after some trials, the pilot stops with exit 10, and the reports of the trials that ended before it stay on disk. A trial whose settlement failed is recorded too, unsettled and not accepted, before the pilot stops.

Every trial ends in one of these outcomes:

| outcome | when | effect |
| --- | --- | --- |
| `developed` | the attempt produced a candidate, and the oracle and the review judged it | counted; accepted or not |
| `terminal` | the attempt concluded no_change or needs_input before it changed any file; the pilot never produces rejected | counted against the case's expected disposition |
| `model_failed` | the model broke the report protocol, gave no answer, ran out of turns, made an undeclared change, edited `fiddle/acceptance`, asked a question after it changed a file, concluded after an evaluated candidate, or submitted a candidate that changed or shadowed the installed oracle while the gate ran | counted as a failure, with its reason |
| `faulted` | a fault outside the profile: `unreached` (no request reached the provider), `provider` (a sent request failed, with its HTTP status: 401, 404, 429, 5xx), `unreadable` (the provider answered 200, and the answer was not a well-formed message, or it carried no usage and no readable content), `budget` (the trial budget refused a request before it was sent), `review` (the semantic review could not run), `cancelled`, or `local` (the workspace, the oracle run or the harvest failed on this host) | the pilot stops after this trial with exit 10 and `STOPPED`, and the comparison refuses any set of reports that holds it |

The line between `unreadable` and `model_failed`: a well-formed message whose text the model wrote but that fails the report schema is `model_failed`. A 200 whose answer has no readable content and no usage, or that does not parse as a message, is `unreadable`. A 200 with readable content and no usage is accepted. It is charged its whole reservation and stays visible as `unreported` in the trial's request statement.

A request that gets no answer within 300 s is a `provider` fault with no status. A 429 is tried up to 3 times, after waits of 2 s and 4 s, and every try is debited to the trial's envelope. A 429 on the third try is a `provider` fault. A sent request that fails keeps its whole reservation as its charge, because the provider may have charged it. Only a request proven unsent (a connection failure) is released. A provider overrun stops the pilot as an overrun, even when the next request is then refused by the budget.

## Limits

| limit | value | where it is enforced |
| --- | --- | --- |
| pilot total | 2000 calls, 900000000 processed tokens, 90000000 micros (USD 90) | manifest `budget`; operator variables must equal it |
| one trial | 50000000 micros (USD 50) | manifest `trial_budget`; `TRIAL_CEILING_MICROS` refuses more |
| admission | a request is held only if the pilot total and its trial budget both still hold it | `PilotAccount::reserve` |
| unknown usage | a request with unreported usage, or a failed request not proven unsent, is charged its whole reservation | `RequestAllowance::settle` and `retain_unless_proven_not_sent` in `agent/account.rs` |
| charge above its hold | stays visible as an overrun; the pilot admits nothing more once the total is reached | `PilotAccount::settle` |

LiteLLM enforces the monthly cost limit. These limits are safety nets.

## Prices

Model: `claude-sonnet-5-5`. Source: https://platform.claude.com/docs/en/about-claude/pricing, read 2026-11-12. Revision `anthropic-pricing-2026-11-12`.

| rate | micros per million tokens |
| --- | --- |
| fresh input | 2000000 |
| cache read | 100000 |
| cache write, 5 minutes | 2500000 |
| output | 10000000 |

A charge multiplies tokens by rates in 128 bits and rounds up once, to a whole micro. Estimates stay apart from reported charges. Only a provider-reported USD charge enters the reported cost, and the gateway reports none: `reported_charge_micros` is empty for every trial. Every cost in the trial reports and the comparison is an estimate from these rates. The money actually spent comes from LiteLLM's records.

## Arms

| arm | guide | feedback | sensor |
| --- | --- | --- | --- |
| minimal_final_gate | none | final gate | none |
| guided_final_gate | go-module-repair | final gate | none |
| guided_on_demand | go-module-repair | on demand | `run_check` runs `sh fiddle/acceptance/cve.sh` |
| guided_on_failure | go-module-repair | one repair after a gate failure, which gets the failure text | none |

The guide is `pilot-cve/guides/go-module-repair.md`. The user approved it as written on 2026-11-12. It is outside the fixture repository, so the oracle never reads it.

### Deviation: the on-demand sensor

The design gives the on-demand arm its sensor through `Turn.sensors`. The pilot does not. For the on-demand arm only, the executor sets the `run_check` command to the approved sensor's check, `sh fiddle/acceptance/cve.sh`. The other arms keep `go test ./...` as `run_check`. Every arm may also run exactly two declared commands: `go mod tidy`, and `go get` with arguments. `run_command` refuses anything else, including `sh fiddle/acceptance/cve.sh`. Only the on-demand arm is offered the oracle as a tool. Every arm can read it, though: `fiddle/acceptance` is part of the workspace, and `read_file` reads it. And any arm can still run it indirectly, by writing test code that runs `sh fiddle/acceptance/cve.sh` and then calling `run_check`, which runs `go test ./...`.

Reason: a `sense` tool through `Turn.sensors` needs a new ability and tool in the agent core that every route shares. The pilot does not change the shared agent core.

Evidence gap: a reading is not recorded as a sensor reading in the evaluation evidence. Each trial report counts the reads and their time from the `run_check` tool receipts, under the source `command receipt`.

## Diagnosis of paid run 1

In paid run 1, every failing trial ends the same way. The tool turns are charged `reported`. Then the report request and its two retries come back charged `unreported`, with an answer the agent reads as empty JSON. The report request differs from a tool turn in what the model answers, not in what fiddle sends. Every request carries `output_config.format = json_schema` (the RepairReport schema), `tool_choice: auto`, the tools, `max_tokens = 8192` and a top-level `cache_control` (`agent/mod.rs` `attempt_briefed`, which sets `output_schema::<RepairReport>()` and `OutputMode::Native` for the repair offer; rig-core 0.41 `providers/anthropic/completion.rs`, which builds `output_config`; `gateway.rs`, which sets `with_prompt_caching()`). The likely causes, most likely first:

1. LiteLLM's handling of Anthropic structured output (`output_config.format`) on `/v1/messages`. If LiteLLM emulates it, for example with its own JSON tool, or routes it through its OpenAI-compatible translation, the final structured answer can come back reshaped. rig's Anthropic parser then reads an empty text block and zero usage. The pattern fits: turns whose answer is a tool call parse with usage, and the failures are the answers that should be the structured report.
2. The top-level `cache_control` field (automatic prompt caching). LiteLLM may drop it or reshape usage around it. It is less likely, because the tool turns carry the same field and parse.
3. A content block type that rig drops, with LiteLLM omitting usage. Unlikely, because Anthropic always returns usage, so a missing usage points at the proxy.
4. The answer hit `max_tokens` with no text. Unlikely: the failing turns took 1 to 8 s.

Nothing in our request is clearly wrong, so no request change is made yet. The next paid run, with `FIDDLE_PILOT_CAPTURE=1`, must show for the first failing report turn: the request body (whether `output_config`, `tool_choice`, `tools` and `cache_control` are present), the response status, the `x-litellm-*` headers (version and the resolved model), and the response body (the content block types, any JSON-tool block, and the usage object). It must also show the same for the final turn of an accepted no-change trial, so the two can be compared. If cause 1 is confirmed, the fix is to send the report schema in the prompt (`OutputMode::Prompted`) for this provider, or to correct the proxy route.

## Not compared

The design compares a pilot with the ledger baseline only where corpus and contract provenance permit it. This corpus is new and local, and no ledger baseline was recorded on it, so the pilot makes no such comparison.

## Prerequisites

| prerequisite | state |
| --- | --- |
| operator totals equal the manifest budget | checked; refused when absent, above or below |
| budget not expired | checked |
| verified prices | pinned, with source and date |
| fixed corpus | 2 of 2 cases pinned and recomputed by a test |
| approved arm profiles | the cve_mitigate gate approves the four arms; `current` stays the production default |
| trial executor | `fiddle pilot`, on `factory::trial::run` |
| protocol and usage support | `trial::preflight`, before the first request |
| cancellation | an interrupt cancels the pilot between trials and stops running tools |
