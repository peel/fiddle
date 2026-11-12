# Profile pilot results

Status: not run. 0 of 48 planned trials are launched. No result exists, and no profile is promoted.
The paid path refuses before the first paid call. The refusals are listed below, in the order the script checks them.
Cites: fiddle-b3ec, fiddle-uk8f, scripts/compare-factory-profiles.sh, scripts/tests/factory-profile-pilot.sh, scripts/test-compare-factory-profiles.sh, tests/fixtures/factory/profile-pilot.json, tests/fixtures/factory/profile-pilot-corpus.json, crates/fiddle-runtime/src/factory/comparison.rs, crates/fiddle-runtime/tests/factory_comparison.rs, Pilot::launch, PilotAccount, OperatorBudget, LaunchRefusal, AdmissionRefusal, TRIAL_CEILING_MICROS

## How to run it

The offline check makes no paid call:

```bash
scripts/compare-factory-profiles.sh --check-manifest tests/fixtures/factory/profile-pilot.json
```

The paid pilot needs the totals that the operator approves. Each total must equal the manifest budget:

```bash
FIDDLE_PILOT_MAX_CALLS=2000 \
FIDDLE_PILOT_MAX_TOKENS=450000000 \
FIDDLE_PILOT_MAX_COST_MICROS=90000000 \
scripts/compare-factory-profiles.sh --manifest tests/fixtures/factory/profile-pilot.json
```

## Limits

| limit | value | where it is enforced |
| --- | --- | --- |
| pilot total | 2000 calls, 450000000 processed tokens, 90000000 micros (USD 90) | manifest `budget`; operator variables must equal it |
| one trial | 50000000 micros (USD 50) | manifest `trial_budget`; `TRIAL_CEILING_MICROS` refuses more |
| admission | a request is held only if the pilot total and its trial budget both still hold it | `PilotAccount::reserve` |
| unknown usage | consumes the whole hold | `PilotAccount::settle` |
| charge above its hold | stays visible as an overrun; the pilot admits nothing more once the total is reached | `PilotAccount::settle` |

LiteLLM enforces the monthly cost limit. These limits are safety nets.

## Prices

Model: `claude-sonnet-5-5` for all three capabilities.

| rate | micros per million tokens | micros per token, rounded up |
| --- | --- | --- |
| fresh input | 2000000 | 2 |
| cache read | 200000 | 1 (from 0.2) |
| cache write | unverified | none |
| output | 10000000 | 10 |

A token rate is a whole number of micros. So the cache-read rate rounds up from 0.2 to 1 for estimates and reservations. Estimates stay apart from reported charges. Only a provider-reported USD charge enters the reported cost.

## Prerequisites

| prerequisite | state |
| --- | --- |
| operator totals equal the manifest budget | checked; refused when absent, above or below |
| budget not expired | checked |
| verified cache-write price | missing: `prices.cache_write_micros_per_million` is null |
| fixed corpus | 0 of 6 cases pinned; see the gaps below |
| approved arm profiles | missing: the toil, pull_request and cve_mitigate gates approve no profile but `current`, and link no developer for on-demand or after-failure feedback |
| trial executor | missing: no command runs one trial under a named arm profile and returns its trial report |
| protocol, usage and cancellation support | not checked by the script; it belongs to the trial executor before its first paid request |

## Corpus gaps

| case | gap |
| --- | --- |
| toil | the route reads a live Jira ticket and a live repository; no pinned ticket snapshot, base revision or `fiddle/acceptance` oracle exists |
| pr-repair | the route reads a live pull request; no pinned pull request, base revision or oracle exists |
| cve-repair | `tests/fixtures/cve-vulnerable` has no Git base revision, no oracle and no fixed advisory input |
| no-change | no fixed toil case has an oracle that expects `no_change` |
| missing-input | no fixed pull-request case has an oracle that expects `needs_input` |
| rejection | no fixed CVE case has an oracle that expects `rejected` |
