# Observed-route operations

Status: read off the source at 1a36954; the ledger paragraph of "Spool retention" is read off df50413. A sentence that names a test is held by an assertion in that test; a sentence that names no test claims nothing about a test. `scripts/tests/factory-doc-contracts.sh` compares this document with the code and prints each rule it applies and what it skips.
Cites: crates/fiddle-cli/src/exit.rs, crates/fiddle-cli/src/factory.rs, crates/fiddle-cli/src/cli.rs, crates/fiddle-cli/src/main.rs, crates/fiddle-runtime/src/factory/claim.rs, crates/fiddle-runtime/src/factory/legacy.rs, crates/fiddle-runtime/src/factory/git_record.rs, crates/fiddle-runtime/src/factory/reservation.rs, crates/fiddle-runtime/src/ledger/spool.rs, scripts/tests/factory-doc-contracts.sh, FactoryError, UNRESOLVED_EFFECT, BUDGET_EXHAUSTED, MAX_SPOOL_BYTES, SPOOL_ENV, ReservationError::NotAnIncrease, route, Route, run_outcome, exported, observed_activation

This guide tells an operator how to select, run, inspect and recover an observed route. [factory-observed-runtime.md](../technical/factory-observed-runtime.md) describes the runtime. [observed-acceptance.md](observed-acceptance.md) describes how the route is verified.

## Select the route

A `[factory]` table in the document selects the observed route for `inspect`, `run` and `budget raise`. Remove the table to go back to the legacy routes. fiddle reads no other switch.

The table needs every key below. A key the schema does not define is refused. A limit of 0 is refused. Each refusal is exit 2 at load.

| key | value |
| --- | --- |
| `mode` | `"observed"`, the only value |
| `record_prefix` | the namespace of the records under `refs/fiddle/records/`, such as `"fiddle/meta"`: segments of lowercase letters, digits, `_` and `-` |
| `lease` | the admission term, such as `"5m"` |
| `isolation_profile` | `"trusted-host"` or `"confined"` |
| `agent_profile` | a profile id the gate approves, such as `"current"` |
| `[factory.budget]` | `max_calls`, `max_processed_tokens`, `deadline`, `verification_calls`; optional `max_cost_micros`, `verification_tokens`, `verification_cost_micros` |
| `[factory.resources]` | `model_requests`, `commands`, `provider_requests` |
| `[factory.context]` | `max_prompt_tokens`, `max_result_bytes`, `max_repeated_queries`; optional `reuse` |

The unit tests of `crates/fiddle-cli/src/factory.rs` load this table:

```toml
[factory]
mode = "observed"
record_prefix = "fiddle/meta"
lease = "5m"
isolation_profile = "trusted-host"
agent_profile = "current"
[factory.budget]
max_calls = 64
max_processed_tokens = 2000000
deadline = "2h"
verification_calls = 8
[factory.resources]
model_requests = 3
commands = 2
provider_requests = 3
[factory.context]
max_prompt_tokens = 32000
max_result_bytes = 16384
max_repeated_queries = 3
```

These tables are optional. `run` refuses without `[factory.record]`. A gated capability refuses without `[factory.acceptance]`.

| table | value |
| --- | --- |
| `[factory.record]` | `repository`, a local Git repository; `remote`; optional `policy`, default `allow` |
| `[factory.acceptance]` | `base`, the full commit name that holds the approved acceptance files |
| `[factory.provider]` | `protocol`, `reports_usage`, `caps_output` |
| `[factory.prices]` | `revision`, `currency`, and the four rates in micros per million tokens |
| `[factory.confined]` | `image`, `cpus`, `memory_bytes`, `pids`, `tmp_bytes`; optional `caches` |

`verification_calls` above `max_calls` is refused. `max_cost_micros` is refused without `[factory.prices]`, `[factory.provider]` and `verification_cost_micros`. `strict_factory_selection_refuses_unknown_zero_and_inconsistent_limits` holds, through `config check`, the refusal of an unknown key, a zero limit, `verification_calls` above `max_calls`, and `max_cost_micros` without `[factory.prices]`.

`config check` loads the same document. When the document has `[factory.record]`, it also lists the record namespace on the remote. It reads no record of a work.

## The supported routes

The `fiddle` binary links four observed capabilities. Each needs `--capability` and `--input`. An observed route never selects a capability from the scheme.

| capability | reference | `--input` |
| --- | --- | --- |
| `toil` | a `jira:` reference | `{}` |
| `github.pull_request` | any reference; the input names the pull request, and the tests use a `pr:` reference | `{"pull_request": <number>}` |
| `fiddle.cve` | `cve`, and no other | `{"scan": <scanner document>, "advisory": "<id>"}` or `{"scan": <scanner document>, "advisories": ["<id>", ...]}` |
| `fiddle.cve_sweep` | `cve`, and no other | `{}` to run `[scanner]`, or `{"scan": "<path>"}` |
| `fiddle.brief` | a reference for the work; the input names the issue and the pull request | `{"issue": "<key>", "pull_request": <number>}` |

`fiddle.cve_sweep` is served by `run` alone, and like `fiddle.cve` it refuses every reference except `cve` with `fiddle::factory::ineligible` and exit 2, before it reads a scan. It runs one `fiddle.cve` run over the advisories the scan selects, up to `max_findings`, and that run repairs them in one attempt with the budget of `[factory.budget]`. It writes `verdicts.json`, `findings.json` and `filings.json` in `[report] dir`, and it exits with the outcome of that run, except where legacy exits otherwise (SYSTEM.md names each case).

```bash
fiddle --config fiddle.toml inspect jira:ISP-1 --capability toil --input '{}' --json
fiddle --config fiddle.toml run jira:ISP-1 --capability toil --input '{}' --json
```

`inspect` reads only. It reads the record in a throwaway repository, takes no lease, reserves no budget and asks no model. Its schema is `fiddle.inspect.v1`. `run` prints `fiddle.run.v1`, with `outcome` set to `retained`, `suspended` or `rejected`.

A second `run` of a finished generation, whose every node is retained and valid, reuses the outputs and asks no model. The generation does not change when a pull request is closed or opened, so a new pull request does not reset the budget.

## Exit codes

`exit::code` maps every run outcome and every refusal to its number, and the legacy route uses the same numbers. A second interrupt exits 130 directly, through `EXIT_INTERRUPTED` in `crates/fiddle-cli/src/main.rs`. A usage error that clap finds while it parses the arguments exits with clap's own code, and this table does not list it.

| code | meaning | what to do |
| --- | --- | --- |
| 0 | the run completed, or it retained its outputs | nothing |
| 2 | the input, the document, the assembly or a profile is refused | correct the document or the arguments |
| 10 | the run waits: for a person, for a budget, for a join, for an unresolved effect, or for checks or integration of its pull request; or the pilot stopped before its last trial | act on the reason, then run again; for `record_awaiting` and `tail_awaiting` see Approvals, because no observed route records a human decision |
| 11 | a read or a write can succeed later | run again when the store or the source answers |
| 12 | independent acceptance or the agent rejected the candidate, or the checks of the published pull request failed | read `rejection`, and `completion` when it is set |
| 20 | the run failed, and a repeat as invoked fails the same way | read the reason |
| 130 | a second interrupt stopped `fiddle pilot`, or a legacy `inspect` or `run`, at once; the first one cancelled the attempt | run again |

## Diagnostic codes

Each refusal prints its code. The table gives the exit that `exit` in `FactoryError` assigns.

A record store refusal shows each path that the store knows as `<local path>`: the record
repository, its git directory, its common git directory, the checkout that holds that directory,
and a worktree that the store removes. Where git prints user information in a remote, the refusal
shows [redacted] in its place. Where git prints a remote that has no user information as it is
configured, or prints the path of a local or `file://` remote as it is written, the refusal shows
`factory.record.remote`. git decodes a percent-encoded `file://` path before it prints it, and the
refusal does not replace the decoded path.

- When the store cannot open the record repository, the refusal says so and gives the reason. When
  `git rev-parse` fails there, the reason is its exit status and a fixed sentence, not the text
  that git wrote to stderr.
- When the repository takes its git directory, common directory or objects from another
  repository, the refusal names which one.
- When another git command exits with an error, the refusal names the git operation, its exit
  status and the text that git wrote to stderr.
- When a git command times out, is cancelled or cannot start, the refusal names the git operation
  and the reason.
- When git answers and the store cannot parse the answer, the refusal names the git operation and
  what the store expected.
- When an artifact cannot be read, the refusal names the artifact and the failed `git cat-file`,
  with its exit status and stderr, or with the reason that git could not start. When `git cat-file`
  exits 0 but gives a size that is not a number, or content of another size, the refusal says
  `git cat-file failed` and gives that answer, with no exit status.

| code | exit | cause |
| --- | --- | --- |
| `fiddle::factory::unselected` | 2 | an extension binary got a document without `[factory]` |
| `fiddle::factory::input_without_factory` | 2 | `--input` on a document without `[factory]` |
| `fiddle::factory::unnamed` | 2 | `--capability` or `--input` is absent |
| `fiddle::factory::input_unreadable` | 2 | `--input` is not one JSON value |
| `fiddle::factory::effects` | 2 | the linked effect descriptors do not install |
| `fiddle::factory::assembly` | 2 | a duplicate capability id, an unknown effect or a contract that does not derive |
| `fiddle::factory::gate` | 2 | a gate has no capability, a second gate or a bad acceptance root |
| `fiddle::factory::acceptance_unconfigured` | 2 | a gated capability and no `[factory.acceptance]` |
| `fiddle::factory::dispatch` | 2 | an unknown capability id, an input the type refuses, or a capability that cannot be constructed |
| `fiddle::factory::identity` | 2 | an identity of the work does not derive |
| `fiddle::factory::client_unresolved` | 2 | a table names a variable that is unset or empty, or a client that the run needs cannot be built |
| `fiddle::factory::unserved` | 2 | `config check` on an extension binary |
| `fiddle::factory::worker_unavailable` | 2 | the confined preflight failed: Docker, the pinned image or a cache |
| `fiddle::factory::confined_unfinished` | 2 | `confined` passed its preflight, and this build cannot run it |
| `fiddle::factory::record_unconfigured` | 2 | `run` without `[factory.record]` |
| `fiddle::factory::unsupported_form` | 2 | an agent step and no linked gate |
| `fiddle::factory::unready` | 2 | a required fact has no linked source, or the plan fails its structural validation |
| `fiddle::factory::metering_refused` | 2 | a metered gate and no `[factory.provider]` or verification reserve |
| `fiddle::factory::profile_refused` | 2 | the gate does not approve the selected profile, or cannot run it |
| `fiddle::factory::pilot_refused` | 2 | `fiddle pilot` cannot start |
| `fiddle::factory::amendment_refused` | 2 | `budget raise` lowers a limit, raises none, names no operator or reason, or gives a deadline that does not parse |
| `fiddle::factory::budget_unserved` | 2 | `budget raise` on a document without `[factory]` |
| `fiddle::factory::ineligible` | 2 | the route does not take this work |
| `fiddle::factory::sweep_unusable` | 2 | the CVE sweep cannot read or parse its scan file, the input names no scan file and the document no `[scanner]` table, or the document names no `[orchestration.cve]` table |
| `fiddle::factory::unobservable` | 2 | the capability cannot observe this reference |
| `fiddle::factory::record_refused` | 2 | the store refuses the record namespace, the remote or the repository: an invalid `record_prefix`; a remote form, URL rewrite or configured remote of the same name that the store does not accept; a repository that takes its git directory or objects from another repository; a shallow repository; a github.com remote of another repository than `[github]`, or with no `[github]` table |
| `fiddle::factory::transcript_switch` | 2 | `FIDDLE_TRANSCRIPT` holds a value other than `1`, `0` or nothing, after surrounding spaces are trimmed; nothing was sent to the model |
| `fiddle::factory::record_unavailable` | 11 | the record repository or the remote does not answer, the remote could not lock the record ref, or a record write cannot be settled now |
| `fiddle::factory::record_moved` | 11 | another writer moved the record during this run |
| `fiddle::factory::facts_unavailable` | 11 | a fact source cannot be read now |
| `fiddle::factory::tail_incomplete` | 11 | a destination did not answer, or proved that nothing was sent |
| `fiddle::factory::admission_held` | 11 | another worker holds the lease of the generation |
| `fiddle::factory::candidate_displaced` | 11 | the candidate moved before delivery; nothing was claimed |
| `fiddle::factory::scratch_unavailable` | 11 | the scratch directory under `[report] dir` cannot be made |
| `fiddle::factory::rejected` | 12 | independent acceptance rejected the candidate, or a fan-out can no longer reach the count it requires |
| `fiddle::factory::record_awaiting` | 10 | the record update waits for a human decision |
| `fiddle::factory::tail_awaiting` | 10 | an effect waits for a human decision |
| `fiddle::factory::join_waiting` | 10 | a fan-out join waits for open lanes |
| `fiddle::factory::pilot_stopped` | 10 | the pilot stopped before its last trial |
| `fiddle::factory::budget_exhausted` | 10 | the generation budget is spent |
| `fiddle::factory::record_denied` | 20 | policy denies the record update, or the remote refuses the push |
| `fiddle::factory::record_corrupt` | 20 | the stored record does not decode as this work, no longer holds an artifact it names, or holds entries that conflict |
| `fiddle::factory::failed` | 20 | any other failure; the reason names it |

## Suspensions

A run suspends in two ways, and each exits 10.

A step suspends the run. Then `suspension.reason` in `fiddle.run.v1` is one of these.

| reason | meaning |
| --- | --- |
| `unresolved_effect` | the destination does not prove whether an effect arrived, or a legacy result is ambiguous or does not match |
| `needs_input` | the agent stopped on a question |
| `budget_exhausted` | the account cannot pay the next request |

Completion suspends the run. Only `github.pull_request` links a completion. After its tail, it reads the checks of the pull request. Then `suspension` is null, and the `code` of the `reason` in `completion` names the cause. `outcome` in `Completion` maps each code to an outcome:

| `code` | `outcome` | exit |
| --- | --- | --- |
| `awaiting_checks`, `checks_interrupted`, `checks_stale`, `checks_missing`, `awaiting_integration` | `suspended` | 10 |
| `checks_unreadable` | `retained` | 11 |
| `candidate_rejected`, `review_unsatisfied`, `checks_failed` | `rejected` | 12 |
| `not_produced`, `not_evaluated`, `evaluation_unbound`, `not_published`, `publication_unbound`, `checks_unobserved`, `checks_config_changed`, `checks_unrecognized`, `integration_unbound` | `retained` | 20 |

`outcome` is `retained` for the exit 11 and exit 20 rows, because `run_outcome` names only `suspended` and `rejected` apart. Read the exit code and `completion`, not `outcome` alone. A rerun after a person acts on the checks asks no model. `human_blocked_checks_suspend_without_repeating_paid_work` holds `awaiting_checks` with exit 10 and `checks_failed` with exit 12, and that the rerun asks no model. `compose_pull_request_and_checks_work_with_exact_head_evidence` holds `checks_stale` and `checks_missing` with exit 10, and `checks_unreadable` with exit 11.

## Resolve an unresolved effect

The run suspends with `unresolved_effect` in two cases.

1. A claimed dispatch did not answer, or a later inspection of the destination proved neither arrival nor absence. A first run whose dispatch gets no answer suspends without an inspection. The claim stays `unknown` in the record.
2. A legacy result is ambiguous: the destination holds two or more results under the legacy identity, or one result whose resource, payload or state differs.

A legacy identity that names another effect than the observed proposal does not suspend. The run fails with `fiddle::factory::failed` and exit 20, and nothing is written.

`suspension.inspection` names what to read. For a claim it gives `<record ref>@<revision>` and `claim:<id>`. For a legacy refusal it gives `<record ref>@<revision>`, or `absent` in place of the revision when no record exists yet, then `legacy:<effect id>` and each `held:<reference>@<payload hash>`.

To resolve it, read the destination at those references, then run again. The next observed run never dispatches an `applying` or `unknown` claim again. It inspects the destination once more:

- the destination holds the result: the claim becomes `committed`, and the tail goes on;
- the destination proves that nothing arrived, behind the bar the dispatch carried: the claim becomes `proven_not_sent`, and one dispatch follows;
- anything else: the run suspends again with `unresolved_effect`.

A legacy refusal resolves when the destination holds exactly one matching result, or none. Nothing is adopted or written while it stays ambiguous. With no result, the tail writes the effect once. When the legacy facts carry an approval whose effect, payload or head has changed, the tail writes nothing and the run waits with `tail_awaiting`, exit 10. No observed route answers that wait: the tail takes an approval only from the legacy facts of the destination, so a rerun waits again. No built-in observed destination supplies a legacy approval: the CVE filing and publication, the pull request answer and the forge publication each pass none.

This build has no command that writes a claim phase. Lease expiry does not release an `applying` claim (`persist_effect_claims_before_dispatch_and_preserve_unknown_delivery`). `an_answer_that_never_arrives_is_unknown_and_is_never_redispatched` holds that a second run of an `unknown` claim suspends again and sends nothing. `adopt_verified_legacy_outputs_without_duplicating_effects` holds that an ambiguous or mismatched legacy result is not adopted.

## Approvals

An approval binds one proposal: the request, the channel, the question, the deciders, the candidate, the effect, the payload and the facts. A changed candidate or payload is a new proposal, and the old approval does not apply. A redirect is recorded, and every later reply to that proposal is refused. A legacy approval is carried only when the effect, the payload and the head are unchanged. When one changed, the run waits with `tail_awaiting`, and no observed route answers that wait.

A capability that has a gatekeeper asks before a gated effect. The policy selects the gated effects: the minimum of the effect, or a `require_human` rule in `[github.policy]`. Toil is the only capability that has a gatekeeper, and it asks on its ticket. The run asks once and stops with `awaiting_decision`, exit 10. A later run reads the replies after the question. A reply counts only when its author is in `[jira.decision] authorized` and is not the account that fiddle writes as. An approval from an entitled person runs the effect once. The record keeps the approval, and a later run reads it without the model. A kept approval binds the candidate, the effect and the payload, so a later change of the request or of the facts does not cancel it. A rejection ends the run with exit 12, and later runs end the same way. After a rejection, fiddle writes a closing note on the ticket, and a later comment directs the work again. When the request or the facts change before an answer, or the question is no longer open, the run asks again. The gate asks and closes with `jira.comment_added`, so a deployment that does not allow that effect is refused with exit 2.

The legacy `propose_change` route still asks a person: it publishes a decision request on the Jira issue for a `jira:` invocation, and otherwise on the pull request the run opened or found for its branch, and a later run acts on the reply through its own decision path, for `ensure_pull_request_ready`, whose minimum is human. On a capability that has no gatekeeper, a tail effect that needs a human decision, by its minimum or by a `require_human` rule, waits with `tail_awaiting`. A record update under a `require_human` rule waits with `record_awaiting`. A rerun waits again. A deployment rule only strengthens an effect's minimum. A tail effect takes its rule from its `[github.policy]` row, and `allow` when that row or the `[github]` table is absent. The record update takes the stricter of `policy` in `[factory.record]` and the `[github.policy]` row for `factory.record_updated`, so both must allow it. An effect with an automatic minimum goes on when its rule is `allow`. An effect whose minimum is human goes on only with a matching legacy approval from its destination, which no built-in observed destination supplies.

## Raise a budget

A spent account suspends the run with `budget_exhausted`, exit 10. An observed run never raises its own limits. An operator raises them:

```bash
fiddle --config fiddle.toml budget raise jira:ISP-1 --capability toil --input '{}' --operator "<name>" --reason "<why>" --max-calls 60 --json
```

The amendment must raise at least one limit and lower none (`ReservationError::NotAnIncrease`). `--deadline` counts from now, such as `2h`. Other limits are `--max-processed-tokens` and `--max-cost-micros`. The record keeps each amendment with its operator and reason. The output schema is `fiddle.budget.v1`. Then run again. An envelope settled as unknown stays charged in full.

## Select isolation and a profile

`isolation_profile` is explicit. `trusted-host` runs commands on this host. `confined` checks Docker, the image, the bounds and each cache, and then refuses with `fiddle::factory::confined_unfinished`. Use `trusted-host` until a build runs the tools and the gate in the worker.

`agent_profile` names one profile that the linked gate approves. `current` is always approved. The `fiddle.cve` gate also runs `minimal`. A profile never changes the acceptance gate.

## The record namespace

Each record is the ref `refs/fiddle/records/<record_prefix>/<work key>` on the `[factory.record]` remote. It is not a branch, so a plain clone of the remote does not fetch it. Retained candidates are parents of the record commits, so they stay reachable while the ref exists. fiddle never deletes a record ref. fiddle also does not protect it: an identity that can push to the remote can move or delete it. A moved ref makes the next update `record_moved`, exit 11.

The store offers a token only to an https remote on github.com that names the `[github]` repository, such as `https://github.com/<owner>/<name>.git`. It offers the `[github]` token through the same header as the forge, and the token never enters an argument. The store refuses two other github.com cases with `record_refused`, exit 2, before git runs:

- the remote names another repository than `[github]` repo;
- the document has no `[github]` table.

A local path, a file URL and a remote on another host get no token, and ssh gets no SSH agent. An ssh key file under ~/.ssh, or a ~/.netrc entry for an https host other than github.com, can still answer, so the store does not keep every credential away from such a remote. A failed network call of a remote that got no token adds the note that the remote cannot authenticate.

The store refuses a shallow record repository with `record_refused`, exit 2, and the message names `fetch-depth: 0`. A push that the remote refuses because it could not lock the record ref, while the ref did not move, is `record_unavailable`, exit 11: run again. When another writer holds the lock and has not moved the ref yet, the push reads as exit 11 once, and the next run reads the conflict. A lock that stays on the remote gives exit 11 on every run; see "A record write exits 11 on every run" in docs/technical/RUNBOOKS.md.

Two prerequisites apply to a runner that checks out the record repository with `actions/checkout`:

- `persist-credentials: false`, so that the checkout's own header does not reach the store's git (ADR 046);
- `fetch-depth: 0`, so that the repository is not shallow.

ADR 098 records these rules.

## Transcripts

An observed `run` of a built-in capability records its model requests under `[report] dir/transcript` unless `FIDDLE_TRANSCRIPT=0`. An unset or empty variable records, and so does `1`; surrounding spaces are trimmed. Any other value exits 2 with `fiddle::factory::transcript_switch` before a model request. `fiddle.cve` records its agent loop. `toil`, `github.pull_request` and `brief` record each single request: what was sent, the tokens it spent and each block it received, numbered by turn over the one file. `fiddle pilot` records nothing, and an extension capability records only the requests it sends through the gateway's `recorded` wrapper; a request it sends through the gateway's model directly is not recorded. The file carries the project's content and the model's replies. fiddle writes a redaction marker in place of the model credential and of each `[github]`, `[jira]` and `[ledger]` token the run resolved. The run names the file on stderr, on `fiddle run` and on an extension binary's `run`, also when it ends in an error.

## Spool retention

An observed run exports one activation to the ledger when the document has a `[ledger]` table. The usage lines come from the model requests the budget account answered. Both routes export through `exported` in `crates/fiddle-cli/src/main.rs`, so an observed run flushes the spool and keeps a batch in it as the legacy route does. Each run exports the calls the record settled on the envelopes it opened, and the export is refused with `ExportDiagnostic::UsageUnrecorded`, whose JSON tag reads usage_unrecorded, when that count and the calls the run logged differ. A suspended run and its resume each export their own calls. A run that ends in an error after it spent (exit 2, 10, 11, 12 or 20) exports too, and prints `export = <status>` to stderr; ADR 099 names the outcome each exit exports.

The spool is the `[ledger] spool` file, else the file `FACTORY_LEDGER_SPOOL` names (`SPOOL_ENV`). There is no default: configuration load refuses a `[ledger]` table when neither names a spool, and the exporter opens only the spool the configuration resolved. `Spool::locate` in `crates/fiddle-runtime/src/ledger/spool.rs` has a fallback to `$HOME/.factory/spool/<factory>.ndjson`, and no route calls it. A batch is kept in the configured spool when the ledger cannot answer. Each later export flushes the spool before it posts its own batch. A line leaves the spool only when the ledger takes it. A line the ledger refuses for its content stays. A credential refusal, or an answer the ledger cannot give, stops the flush: that line and every later line stay, and the lines delivered earlier in the same flush leave the spool. The spool holds at most `MAX_SPOOL_BYTES`, 64 MiB. A batch that would pass the limit is not kept, and the export reports it.

## Roll back to the legacy route

1. Remove the `[factory]` table from the document.
2. Run `fiddle run <reference>` as before. The scheme selects the capability again.

The legacy route reads no record. It observes the tracker and the forge as before. The record refs stay on the remote, and a later observed run reads them again. `routes_without_a_factory_table_keep_their_legacy_contract` holds that `fiddle inspect` without `[factory]` answers `fiddle.inspect.v0` and refuses `--input` with exit 2.
