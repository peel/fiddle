# Profile pilot results

Status: paid run 8 is the first valid result, with 15 of 16 trials accepted. It shows no arm better than another, and no profile is promoted. Paid runs 1, 2 and 3 are invalid for cve-repair, runs 4 and 5 stopped after their first trial, run 6 stopped after 6 of 16, and run 7 ran 16 of 16 but rejected every cve-repair candidate over a fixture-forced go line.

## Result: paid run 8

Commit 29196ff, capture on, evidence in `/Users/peel/.local/share/fiddle-loop/uk8f/b3ec/paid-8/`. 16 of 16 trials ran, exit 0. 169 calls, 1121342 processed tokens, 2507052 micros estimated at the pinned rates, and 2507063 micros reported by the provider on 169 of 169 requests. The pilot account charged 2507063 micros, the reported cost, because it settles each trial at the larger of its estimate and its reported cost. The run's own summary printed 2507063 as "estimated at the pinned rates". That label was wrong: it was the settled charge, and the summary now says so and prints the estimate on its own line. No captured response was a guardrail answer, and the key is in none of the 338 captured files.

| arm | accepted | cve-repair | no-change | calls | reported micros | reported micros per accepted | 95% Wilson interval, per mille |
| --- | --- | --- | --- | --- | --- | --- | --- |
| minimal_final_gate | 3 of 4 | 2 of 2 | 1 of 2 | 68 | 1087931 | 362643 | 300 to 955 |
| guided_final_gate | 4 of 4 | 2 of 2 | 2 of 2 | 40 | 583155 | 145788 | 510 to 1000 |
| guided_on_demand | 4 of 4 | 2 of 2 | 2 of 2 | 29 | 391347 | 97836 | 510 to 1000 |
| guided_on_failure | 4 of 4 | 2 of 2 | 2 of 2 | 32 | 444630 | 111157 | 510 to 1000 |

The one rejection is minimal_final_gate no-change trial 1: `model_failed`, the turn budget of 40 was exhausted. Its last captured answer was another `run_check` call, so the model was still working when the budget ended; no fault occurred.

guided_on_failure never used its repair in this run: every arm shows 0 retries, because no candidate failed its gate. So run 8 does not test the after-failure cadence.

The comparison.json held in `paid-8/evidence` predates the fix that charges the comparison as the account does. Its `budget.charged.cost_micros` is 2507052, the sum of the estimates. No tool rebuilds a whole comparison from trial records, because the trial records are output only. The budget charge was recomputed offline from the 16 trial files with the account's rule, into `/Users/peel/.local/share/fiddle-loop/uk8f/b3ec/logs/k-paid8-budget-recomputed.json`: 169 calls, 1121342 processed tokens, 2507063 micros, within the limits. `paid-8` itself is unchanged.

Every interval overlaps every other, so 4 trials per arm prove no arm better. The guided arms used fewer calls and less money per accepted trial than the minimal arm on these 2 cases. That is an observation on this corpus, not a measured difference. The economy is not claimed: harness setup and maintenance effort are unmeasured.

## Invalid runs

| run | commit | evidence | cve-repair | no-change | why it is invalid |
| --- | --- | --- | --- | --- | --- |
| paid 1 | 6d59f84 | `/Users/peel/.local/share/fiddle-loop/uk8f/b3ec/paid-1/` | 0 of 8 | 6 of 8 | every failed trial ended on a 200 answer with zero usage and no readable report, recorded as model_failed |
| paid 2 | 9e1d8fb, capture on | `/Users/peel/.local/share/fiddle-loop/uk8f/b3ec/paid-2/` | 0 of 8 | 7 of 8 | 27 of 95 responses were LiteLLM's secret-detection guardrail answer, not a model answer |
| paid 3 | ef0a584, capture on | `/Users/peel/.local/share/fiddle-loop/uk8f/b3ec/paid-3/` | 0 of 8 | 7 of 8 | it ran with the checksum-masking workaround, which was later removed. Its reviewer could not see the candidate diff: all 10 review answers said so, and every non-answer counted as a rejection. Its prices were the superseded revision, so its 657000-micro estimate was about 4.7x below the 3061257 micros reported |
| paid 4 | 7d22d06, capture on | `/Users/peel/.local/share/fiddle-loop/uk8f/b3ec/paid-4/` | stopped after 1 trial | none run | it spent 153707 micros on trial 1. The reviewer's request carried `max_tokens` 512. Sonnet 5.5 spent all 512 output tokens thinking and returned one empty thinking block, with stop reason `max_tokens` and no text. The pilot stopped with a review fault, because the reviewer gave no verdict. |
| paid 5 | d1057a7, capture on | `/Users/peel/.local/share/fiddle-loop/uk8f/b3ec/paid-5/` | stopped after 1 trial | none run | it spent 190486 micros on trial 1. The reviewer answered "satisfied" on its first line, followed by two paragraphs of rationale, and fiddle refused it, because the whole text had to equal the word. The reviewer also said the selected advisory was not named in its prompt, so it judged the clause from memory. The verdict is now the first non-empty line, and the prompt names the selected advisory. |
| paid 6 | 9558648, capture on | `/Users/peel/.local/share/fiddle-loop/uk8f/b3ec/paid-6/` | 3 of 4 run | 2 of 2 run | 6 of 16 trials ran, at 873945 micros. In guided_final_gate cve-repair trial 1, the reviewer answered `**unsatisfied**` on its first line, and fiddle refused that as no verdict. The reviewer rejected the candidate because the `go.sum` `/go.mod` hash of golang.org/x/crypto v0.35.0 equalled v0.31.0's: the fixture's two `.mod` files were byte-identical. The verdict now lifts one wrapping of Markdown emphasis, and the fixture's v0.35.0 then declared `go 1.24` (replaced in run 7's fix by `go 1.23.0`). |
| paid 7 | f73f087, capture on | `/Users/peel/.local/share/fiddle-loop/uk8f/b3ec/paid-7/` | 0 of 8 | 8 of 8 | 16 of 16 trials ran, exit 0: 163 calls, 2346136 micros estimated, 2017631 reported, and 2346137 charged by the account. All 10 cve-repair reviews answered unsatisfied, because candidate 2c5df7c1 raised the host's `go` directive from 1.23 to 1.24. The advisory does not need that, and the real x/crypto v0.35.0 declares `go 1.23.0`. Fix I's `go 1.24` in the fixture made `go get` raise the host. The fixture's v0.35.0 now declares `go 1.23.0`, and so does the fixture's host, so the repair changes only the require line and `go.sum`. |

In paid run 2, each of those 27 responses was a 200 with the content `Potential OpenAI API key detected - do not share secrets with LLMs`, `stop_reason` end_turn and usage `{input_tokens: 0, output_tokens: 0}`. The model never ran. The trigger was first put down to the `go.sum` module hashes. It was later found to be the guardrail's swapped `regex_match` arguments, which the proxy owner has fixed.

Such an answer is now an `intercepted` fault, which stops the pilot at the first one.
Cites: fiddle-b3ec, fiddle-uk8f, scripts/compare-factory-profiles.sh, scripts/tests/factory-profile-pilot.sh, scripts/test-compare-factory-profiles.sh, tests/fixtures/factory/cve-pilot.json, tests/fixtures/factory/cve-pilot-corpus.json, tests/fixtures/factory/pilot-cve, tests/fixtures/factory/profile-pilot.json, tests/fixtures/factory/profile-pilot-corpus.json, crates/fiddle-runtime/src/factory/comparison.rs, crates/fiddle-runtime/src/factory/pilot.rs, crates/fiddle-runtime/tests/factory_comparison.rs, crates/fiddle-runtime/tests/factory_pilot_corpus.rs, crates/fiddle-runtime/src/cve/factory.rs, Pilot::launch, PilotAccount, Omission, TRIAL_CEILING_MICROS

## Scope

The pilot runs one capability, `cve_mitigate`, locally against a fixed corpus. It runs 4 arms x 2 cases x 2 trials = 16 trials.

| case | kind | base | expected disposition |
| --- | --- | --- | --- |
| cve-repair | cve_repair | `pilot-cve/vulnerable` at cadaf306 | finished, accepted by the oracle |
| no-change | no_change | `pilot-cve/fixed` at e2a48f66 | no_change; a trial that edits fails |

The manifest declares the 4 other kinds omitted, each with its reason. The full 6-case manifest, `profile-pilot.json`, pins no corpus and still refuses.

## Corpus

Both cases read the same fixed advisory, `pilot-cve/advisory.json` (CVE-2025-22869, golang.org/x/crypto v0.31.0, fixed in v0.35.0).
The base of each case is a Git commit built from tracked files with a fixed author, committer and date, so its SHA is stable. `factory_pilot_corpus.rs` rebuilds both bases and recomputes the source, case and acceptance digests. Each must equal the manifest pin.

The module proxy in `pilot-cve/oracle/fiddle/acceptance/proxy` is derived from `tests/fixtures/cve-registry`. Its v0.35.0 declares `go 1.23.0`, as the real module does, where v0.31.0 declares `go 1.23`, so the two `/go.mod` checksums differ. The registry itself keeps `go 1.23`, because other suites pin its checksums. The host modules in `pilot-cve/vulnerable` and `pilot-cve/fixed` declare `go 1.23.0`. With a host at plain `go 1.23`, go would raise the host line to `1.23.0` during the repair. `pilot-cve/fixed/go.mod` and `go.sum` are the output of `go get golang.org/x/crypto@v0.35.0` and `go mod tidy` against that proxy. Against the `go 1.23.0` host, those commands change only the require line and `go.sum`.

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
| `faulted` | a fault outside the profile: `unreached` (no request reached the provider), `provider` (a sent request failed, with its HTTP status: 401, 404, 429, 5xx), `intercepted` (the provider answered 200 with zero input tokens, so no model ran; the reason keeps the first 200 characters of its text), `unreadable` (the provider answered 200 with something that is not a well-formed message), `budget` (the trial budget refused a request before it was sent), `review` (the semantic review could not run), `cancelled`, or `local` (the workspace, the oracle run or the harvest failed on this host) | the pilot stops after this trial with exit 10 and `STOPPED`, and the comparison refuses any set of reports that holds it |

The line between a fault and `model_failed`: a well-formed message with input tokens, whose text fails the report schema, is `model_failed`. A 200 whose usage reports zero input tokens is `intercepted`, whatever its text says, because a real completion always reads input. A 200 that does not parse as a message is `unreadable`. The rig client reads a missing usage object as zero, so a provider that sends no usage at all is also treated as intercepted, and the pilot stops. That is the conservative side.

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

Model: `claude-sonnet-5-5`. The pinned revision is `litellm-billed-2026-11-13`: the rates LiteLLM billed in paid run 3, read from its `x-litellm-response-cost-*` headers.

| rate | `litellm-billed-2026-11-13` (pinned) | `anthropic-pricing-2026-11-12` (superseded) |
| --- | --- | --- |
| fresh input | 2000000 | 2000000 |
| cache read | 2000000 | 100000 |
| cache write | 2000000 | 2500000 (5 minutes) |
| output | 10000000 | 10000000 |

The superseded revision came from https://platform.claude.com/docs/en/about-claude/pricing, read 2026-11-12. In paid run 3, LiteLLM reported USD 3.061228 over 217 requests (fiddle's REPORTED total is 3061257 micros, because it rounds each request's cost up to a whole micro), and the estimate at that revision was USD 0.657, about 4.7x low. Run 3's tokens were 1920 input, 1284527 cache read, 72547 cache creation and 34324 output, and LiteLLM billed cache reads at the full input rate. So the pilot now pins the billed rates as a new revision. The old revision's values are kept here and are not edited in place.

A charge multiplies tokens by rates in 128 bits and rounds up once, to a whole micro. Estimates stay apart from reported charges. Only a provider-reported USD charge enters the reported cost. LiteLLM reports one on every normal answer, in the `x-litellm-response-cost` header (USD). A blocked answer carries no `x-litellm` header. For each model request, development and review alike, the pilot reads that header, converts it to micros (rounding up), and sums it per trial:

| field | meaning |
| --- | --- |
| `reported_charges` | `micros` (the sum of the reported costs), `reported` (how many requests carried the header), `requests` (how many requests the trial sent over HTTP) |
| `reported_charge_micros` | the trial's reported total, present only when every one of its requests reported a cost; otherwise empty, so a partial sum never looks like a total |

The comparison shows reported and estimated cost side by side, per arm and per cell. The summary prints `SPENT` (the charge the pilot account settled: each trial at the larger of its estimate and its reported cost), `ESTIMATED` (the sum of the estimates at the pinned rates) and `REPORTED` (the sum of the reported costs, on N of M requests). The comparison's `budget.charged` uses the same per-trial charge as the account. Admission and every budget limit use the larger of the estimate and the reported cost. Each trial settles at the larger of the two, so the pilot total and the next trial's allowance count whichever is higher. Before each request, the pilot compares the reported cost of the trial so far with the trial's money allowance, and stops the trial as a `budget` fault once the reported cost reaches it. A trial or request with no reported cost falls back to the estimate.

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

## Diagnosis

Paid run 1's report answers came back as 200s with zero usage. Before run 2, four causes were ranked: LiteLLM's handling of structured output, the top-level `cache_control`, a dropped content block, and `max_tokens`. Run 2's capture showed none of them. LiteLLM's secret-detection guardrail replaced the answer. At first that was put down to the `go.sum` module hashes. The real trigger was the guardrail's swapped `regex_match` arguments, matched against a `||` in the oracle script (see the removed workaround below).

The production CVE route through the same gateway would get the same answer. Today it does not count that answer as a disposition. The agent reads the guardrail text as the repair report, and it fails the report schema. That error becomes `RepairError::Unreported`, then `Stop::Failed`, `RunError::Development`, and finally `FactoryError::Failed` ("the observed run failed: ... the model did not hold up its end"). So the run fails loudly, and it opens no pull request, files no ticket and counts no attempt. But its message blames the model, and the holds of those requests are charged in full as unreported. That route shares the agent core, which the pilot does not change. It needs its own follow-up: classify a zero-input-token answer as a provider interception in the agent. The guardrail defect itself is fixed in the proxy.

## Removed workaround: masked module checksums

Paid run 3 (at ef0a584) ran with a pilot-only workaround. Every `h1:` module checksum was masked before a request left fiddle, and `write_file` and `edit_file` refused `go.sum`. The workaround was based on a wrong diagnosis. The real cause of the interceptions in runs 1 and 2 was LiteLLM's `block-api-keys` guardrail, whose `regex_match` arguments were swapped, so the request text was used as the pattern. A `||` in `fiddle/acceptance/cve.sh` triggered it, not the `go.sum` checksums. The proxy owner fixed the guardrail, and the fix was verified.

The workaround is removed. From now on the pilot sends checksums as they are, and `go.sum` can be written like any other file, as on the production route. The scripted repairs still change `go.sum` through `go get` and `go mod tidy`. Any later interception still stops the pilot as an `intercepted` fault.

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

## Note, 2026-12-05: the acceptance clause changed

48277e0 changed the `ACCEPTANCE` clause in `crates/fiddle-runtime/src/cve/factory.rs` for group runs. The old clause was "the change clears the selected advisory and changes nothing the advisory does not need". The new clause is "the change clears each selected advisory it claims to fix and changes nothing those advisories do not need".

The acceptance digest covers this clause. 170646c moved the pins in `cve-pilot.json` and `cve-pilot-corpus.json` from 460331b8 to e6114669. The source and case digests did not change.

Paid run 8 was measured under the old clause. A later paid pilot is graded by a different oracle, so its results are not directly comparable with paid run 8.
