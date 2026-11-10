# Observed-factory acceptance

Status: every lane is measured, in two runs of the entry point. No single run has given `VERIFY: PASS`.
At 14efab5, on a clean tree, `--only local` gave `VERIFY: LOCAL PASS`, 6 of 6 lanes; the `workspace` lane reported 2695 passed, 0 failed, 143 of 143 binaries.
At bed9de1, on a clean tree, `--require-live --only live` gave `VERIFY: LIVE PASS`, 2 of 2 lanes. bed9de1 differs from 14efab5 only in `docs/technical/SYSTEM.md`.
In that run, `live-confinement` passed 1 of 1 named test and 10 of 10 guarantees, left 0 worker containers, and ran on `busybox@sha256:bdf57e52…`.
`live-cve-steering` had v0.45.0-pr.5 open peel/fiddle-test#17, a request-changes review steered it (runs 42810710437 and 42811102034), and the after diff carries what the review asked.
Cites: fiddle-ulnr, CHECKED, checked_validator, GenerationId, RequestKey, crates/fiddle-core/src/factory_identity.rs, docs/BACKLOG.md, crates/fiddle-runtime/src/factory/runner.rs, retained_whole, crates/fiddle-acceptance/fixtures/capability-extension/src/lib.rs, OVERREACH, fiddle-uk8f, scripts/verify-factory-observed.sh, scripts/test-verify-factory-observed.sh, scripts/live-factory-confinement.sh, scripts/live-cve-steering.sh, scripts/gate-report-nextest.sh, crates/fiddle-acceptance/tests/factory_integrated.rs, .config/nextest.toml, run_integrated_restart_races_and_required_live_acceptance

`scripts/verify-factory-observed.sh` is the one entry point for the acceptance of the observed factory.
It runs every lane, keeps each raw outcome, and gives one verdict.

## How to run it

Run it inside the development shell, from any directory of the checkout:

```bash
nix develop -c scripts/verify-factory-observed.sh --require-live
```

| option | effect |
| --- | --- |
| `--require-live` | run the live lanes; a missing prerequisite makes the verdict INCOMPLETE |
| `--only local` | run the local lanes only; it cannot be combined with `--require-live` |
| `--only live` | run the live lanes only; it needs `--require-live` |
| `--evidence DIR` | keep the evidence in `DIR`, which must be empty |

The default evidence directory is `.fiddle/verify/<UTC time>-<short HEAD>-<pid>/`.
The script refuses a directory that is not empty, so one directory holds one run.

The live lanes need these prerequisites:

| lane | prerequisite |
| --- | --- |
| `live-confinement` | a Docker server, and `FIDDLE_CONFINEMENT_IMAGE` set to an image pinned as `name@sha256:<64 hex digits>` and present on that server |
| `live-cve-steering` | `FIDDLE_GITHUB_TOKEN`, `FIDDLE_CVE_TAG` and the `gh` program; `scripts/live-cve-steering.sh` names the testbed and the token scope |

The steering lane writes to the testbed repository.
It closes open pull requests, deletes `security/` branches and dispatches a workflow.
Give `--require-live` only when that is intended.

## What each lane proves

The local lanes come from one `cargo nextest run --workspace --all-features --no-fail-fast --profile gate` and one `cargo test --doc`.
`scripts/gate-report-nextest.sh` reads the listing and the JUnit result, and refuses a run where a listed binary or test did not report.
The script then puts each listed test in exactly one lane by its binary.

| lane | binaries | what it proves |
| --- | --- | --- |
| `workspace` | every listed binary and doc-test crate | the whole workspace passes, with the denominator `N of N binaries` |
| `unit` | library and `bin/` unit tests | the pure types and the adapters behave as their contracts say |
| `integration` | `fiddle-core`, `fiddle-runtime`, `fiddle-cli` and `fiddle-macros` test binaries | the record, lease, claim, reservation and scheduler protocols hold against real Git |
| `git-races` | `factory_concurrent_effect`, `factory_integrated`, `factory_record_restart` | independent processes race on one bare remote, and killed processes recover from fresh clones |
| `observed-acceptance` | the other `fiddle-acceptance` `factory_*` binaries, `ledger_optional`, `capability_selection`, `crate_boundary`, `core_shape` | each observed feature closes through a public CLI |
| `legacy-acceptance` | every other `fiddle-acceptance` binary, M0 included | the legacy routes keep their v0 contract, unchanged |
| `live-confinement` | `scripts/live-factory-confinement.sh --require-docker` | a real container enforces the filesystem, environment, process, network and resource bounds |
| `live-cve-steering` | `scripts/live-cve-steering.sh` | a released binary opens a pull request on the testbed and a review steers it |

A lane fails when a required binary is not in the listing.
The `git-races` lane requires `factory_concurrent_effect` and `factory_integrated`.
The `legacy-acceptance` lane requires `m0_skeleton`.
The `integration` lane requires `fiddle-runtime::factory_lease`.

Two proofs are outside this verdict, and the evidence names them under `attributed_elsewhere`:

- The live ledger proof belongs to F0 (fiddle-kvb2). No domain lane needs a telemetry service.
- Profile comparison runs only within a separately declared paid pilot budget. See `scripts/compare-factory-profiles.sh`.

## The integrated test

`crates/fiddle-acceptance/tests/factory_integrated.rs` drives the `capability-extension` and `fiddle` binaries against one bare remote.
Each process gets a new `--no-local` clone, and the clone is deleted when the process ends.
Each returned field comes from process status, stub requests, Git objects or the record branch.

| field | how it is measured |
| --- | --- |
| `retained_candidates_exact` | a killed process retains a candidate. Its digest is computed again from the Git commit. The sink payload, the claim payload digest and the later runs name the same candidate. The three accepted fan-out siblings keep the same slot and artifacts after a kill and a restart, and the restart probes only the held item. |
| `unknown_effect_redispatches` | two processes meet at a barrier, one dispatches and is killed, and later processes recover. The value counts sink requests after the kill. It is a refusal text if the race did not dispatch exactly once. |
| `generation_budget_resets` | a held paid request is killed, and a contender and a fresh restart compete for the account. Then the delivered tracker link is removed and the same work runs again. The value counts dropped or rewritten reservations and accounts in the record history. It adds paid requests above the amended limit, paid requests by the restart, probes sent while exhausted, paid requests by the resumed tail and by the changed-rule run, and a rerun after the link is removed that changes the generation, the account or a reservation, or that sends a paid request. |
| `legacy_regression_passes` | the M0 route through `fiddle` keeps its v0 schemas, executes once, and does not execute again in a second fresh process |
| `unperformed_live_counted_as_pass` | the entry point runs with `--require-live --only live` and with the live variables removed. A zero exit, a `pass` verdict or a `pass` live lane counts as true. |

The projection assertion of the same test also pins these results:

- A rerun of a finished generation with a spent budget exits 0 as `retained` and sends no paid request. The runtime judges reuse before it refuses the budget, but only when every plan node is retained and valid.
- A new pull request cannot change the generation. `GenerationId::of` hashes the `RequestKey`, and the key is built from the work, the requirements and the directions. It holds no pull request. The rerun after the link is removed keeps the generation, the account and every reservation. The test does not pin whether the removed link comes back; `docs/BACKLOG.md` records that the reused tail does not inspect its destination again.
- `fixture.checked` runs the metered step under a validator with checks and no semantic review (`SemanticReview::NotDeclared`). A run is killed after its evaluation is retained, while the tracker effect is held. With the budget spent, a fresh process completes the tail: exit 0, the evaluation reused, nothing executed, 0 paid requests, 0 checks. When the acceptance rule then changes, the evaluation must run again. The run stops as `budget_exhausted` with 0 checks and 0 paid requests, before any check runs.
- The survey fan-out holds `provider_requests = 2` for 4 items, and the peak concurrent provider requests equal 2.
- The survey's paid requests stay within its account, read from the record.
- `fixture.overreach` has a fan-out child that needs an effect its parent does not grant. The run exits 20 with the authority refusal and sends no probe and no paid request.

The test is in its own serial nextest group, because it waits on lease expiry and holds stub requests.

## What INCOMPLETE means

INCOMPLETE means that a required lane did not run, because a prerequisite is missing.
It is not a pass, and the exit code is 3.
Each incomplete lane gives its reason and keeps a log in the evidence directory.

| verdict | exit | meaning |
| --- | --- | --- |
| `VERIFY: PASS` | 0 | all eight lanes ran and passed, the two live lanes included; only `--require-live` without `--only` can give it |
| `VERIFY: LOCAL PASS (live lanes not run)` | 4 | the local lanes passed, and no live lane ran, because of `--only local` or because `--require-live` was not given |
| `VERIFY: LIVE PASS (local lanes not run)` | 4 | the live lanes passed under `--only live`, and no local lane ran |
| `VERIFY: INCOMPLETE` | 3 | no lane failed, and at least one required lane did not run |
| `VERIFY: FAIL` | 1 | a lane ran and failed, or its result could not be counted |
| `VERIFY: CANNOT RUN` | 2 | a precondition of the script itself failed, such as a missing tool or a used evidence directory |

A subset run never prints `VERIFY: PASS`, and its exit code 4 differs from a full pass.
A live lane that ran and failed is FAIL, not INCOMPLETE.
Only a lane that did not run is INCOMPLETE.

## The evidence

| file | content |
| --- | --- |
| `evidence.json` | the schema `fiddle.verify-observed.v1`, the revisions, each lane with status, exit, reason, log and counts, and the verdict |
| `revisions.json` | source: HEAD, branch, modified and untracked path counts, the SHA-256 of the diff against HEAD. build: rustc, cargo, nextest, the SHA-256 of `Cargo.lock` and `flake.lock`, the host. image: name, digest, local id and Docker server, or why none was recorded. schema: the count and SHA-256 of the `fiddle.*.vN` identifiers in the source, and the SHA-256 of the ledger schema. corpus: the Git tree of `tests/fixtures`, its modified paths, the SHA-256 of the pilot manifest. |
| `workspace/` | the listing, the JUnit result, the test and doc-test logs, and the report of `scripts/gate-report-nextest.sh` |
| `live-*.log` | the raw output of each live lane, or the reason it did not run |
| `live-confinement-test.log` | the raw `cargo test` log that the confinement lane names; a lane that passes without it is FAIL |
| `live-cve-steering-raw/` | the steering lane runs with this directory as its `TMPDIR`, so its before and after pull request diffs land here; the lane also records the opening and steering run ids; a lane that passes without both diffs and two run ids is FAIL |

The script never prints or stores a token.
`scripts/test-verify-factory-observed.sh` checks this, with a sentinel token, in the output and in every evidence file.
