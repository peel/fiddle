# The live ledger baseline

Status: skeleton. No live run has happened. Every result field says "not measured".
Cites: fiddle-5waa, fiddle-kvb2, scripts/live-factory-ledger.sh, scripts/tests/live-factory-ledger-contract.sh, docs/factory/identities-declaration-proposal.md, docs/factory/observed-operations.md, docs/technical/RUNBOOKS.md, crates/fiddle-cli/src/main.rs, crates/fiddle-cli/src/config.rs, crates/fiddle-cli/src/factory.rs, crates/fiddle-runtime/src/ledger/client.rs, crates/fiddle-runtime/src/ledger/project.rs, crates/fiddle-core/src/report.rs, tests/fixtures/ledger/ledger.md, LEDGER_URL_ENV, LEDGER_TOKEN_ENV, SPOOL_ENV, RUN_SCHEMA, FACTORY_RUN_SCHEMA, ledger_exporter, routed, ModelUsage, CostEstimate

This document holds the baseline of one live run that fiddle exports to the
factory ledger as the factory `identities`. Task 1.g (fiddle-5waa) fills it.
`scripts/live-factory-ledger.sh` measures the values. This document records
them.

The baseline is a measurement of one run. It does not claim that a runtime
optimization works.

## The route the lane uses

The lane runs the legacy route: a deployment document with no `[factory]`
table.

`fiddle run` reads the document first (`routed` in
`crates/fiddle-cli/src/main.rs`). A document with a `[factory]` table runs
`factory::run`. Both branches then call `exported`, which calls
`ledger_exporter(...).export`. An observed run exports one activation, as
"Spool retention" in `docs/factory/observed-operations.md` says. The lane
still runs the legacy route, because the script refuses any other report.

The two routes print different schemas. The legacy route prints `RUN_SCHEMA`,
`fiddle.run.v0`, with an `export` object. The observed route prints
`FACTORY_RUN_SCHEMA`, `fiddle.run.v1`, also with an `export` object. The
lane refuses a run report that is not `fiddle.run.v0` with an `export` object.

## Prerequisites

`scripts/live-factory-ledger.sh --check-prerequisites` checks each item. It
prints one line for each item, then a `route:` line and a `scope:` line, then
"N of 13 prerequisites present". It exits
0 only when all 13 are present. Otherwise it exits 2 and names the missing
items. It does not use the network.

| name | what the script checks |
| --- | --- |
| `jq` | on the PATH |
| `curl` | on the PATH |
| `git` | on the PATH |
| `grep` | on the PATH. The token scan uses it |
| `find` | on the PATH. The token scan uses it |
| `python3` | on the PATH, and `python3 -I -c 'import tomllib'` succeeds, so Python is 3.11 or later. The script reads the deployment document with `tomllib` |
| `fiddle` | on the PATH, and the answer of `fiddle --version`, without its trailing newlines, is exactly one line of the form `fiddle <version> (<revision>)`, where the version holds no blank and the revision is 40 lower-case hexadecimal digits. An answer with a second line, such as a banner, fails. That revision is a commit in this repository and holds `crates/fiddle-runtime/src/ledger/client.rs` |
| `FACTORY_LEDGER_TOKEN` | set and not blank. The script prints only "set" or "unset" |
| `FACTORY_LEDGER_URL` | set, starts with `https://`, and has no `@`, no blank, no control character, no `{` and no `}`. The host part is the text after `https://` and before the first `/`, `?` or `#`. When it starts with `[`, it is `[`, hexadecimal digits, `:` and `.` with at least one `:`, then `]`, then an optional `:` and digits. Otherwise, when it ends with `:` and zero or more digits, the script removes them, and the rest is not empty. Outside a bracketed host, the URL has no `[` and no `]`. curl also gets `--globoff`, so it reads no URL pattern. The check tests the text only. A blank is a character of the class `[:space:]` and a control character is one of `[:cntrl:]`, in the C locale, which the script sets. In the live lane, `GET /v1/whoami` is what shows that the host answers. The script does not repeat a URL that fails the check |
| `FIDDLE_LEDGER_LIVE_INVOCATION` | `jira:`, an upper-case letter, zero or more upper-case letters or digits, `-`, and a number that does not start with 0; or `cve`; or `pr:<owner>/<repo>#<number>`, where the owner is letters, digits and `-` and does not start with `-`, the repository is letters, digits, `.`, `_` and `-`, and the number does not start with 0. These are the routes of the queues `toil`, `cve` and `steer` |
| `FIDDLE_LEDGER_CONFIG` | a file that `tomllib` reads as TOML. The script does not repeat its text. The document has no top-level key `factory` in any form. `ledger` is a table, and `ledger.outcomes` is a table, in any TOML form. `ledger` has no `endpoint` key and no `token` key in any form, so the run uses `FACTORY_LEDGER_URL` and `FACTORY_LEDGER_TOKEN`. `actor`, `queue`, `trigger` and `spool` are strings when present. `python3` compares the decoded `actor`, `queue` and `trigger` strings exactly, so a string with a trailing newline does not pass. A `spool` that is present is not empty and holds no control character. `actor` is `identities`. `trigger` is `manual` or absent. `queue` is present and not empty, and when the invocation is valid, it is the queue of the invocation |
| `spool` | a `ledger.spool` in a document that passes its check, or else a `FACTORY_LEDGER_SPOOL` that is not empty. A `ledger.spool` that is empty or holds a control character fails the `FIDDLE_LEDGER_CONFIG` check, so `FACTORY_LEDGER_SPOOL` does not replace it |
| `declaration` | `FIDDLE_LEDGER_DECLARATION` names a directory in a git work tree. The clone has exactly one `remote.origin.url`, read with `git config -z` so that no byte is lost. It is not empty, it holds no control character, and it is exactly `https://github.com/snowplow-incubator/snowplow-identities`, `git@github.com:snowplow-incubator/snowplow-identities` or `ssh://git@github.com/snowplow-incubator/snowplow-identities`, each with or without `.git`. `git remote get-url origin` gives the same text, so no `insteadOf` rule rewrites it. `origin/HEAD` names a remote-tracking branch that exists in the clone and resolves to a commit. Only the live `git ls-remote` shows that the remote still has that branch. At that branch, the first line of `.factory/factory.yaml` that starts with `name:` gives `identities`, `.factory/agents/identities.yaml` exists, and `git grep` finds no `APPROVER-TO-BE-NAMED` under `.factory`. When `git grep` cannot read the tree, the check fails |

The declaration check reads the clone as of its last fetch. Before the run,
the live lane asks the remote with `git ls-remote` and refuses when the clone
is behind.

No offline check can prove that the ledger holds a factory token for
`identities`. The live lane checks that with `GET /v1/whoami`.

The variable names `FACTORY_LEDGER_URL` (`LEDGER_URL_ENV`) and
`FACTORY_LEDGER_TOKEN` (`LEDGER_TOKEN_ENV`) are the names in
`crates/fiddle-cli/src/config.rs`. `FACTORY_LEDGER_SPOOL` is `SPOOL_ENV`. The
script adds `FIDDLE_LEDGER_LIVE_INVOCATION`, `FIDDLE_LEDGER_CONFIG` and
`FIDDLE_LEDGER_DECLARATION`.

## What the live lane does

`scripts/live-factory-ledger.sh` with no argument:

1. Checks the 13 prerequisites, and exits 2 when one is missing.
2. Refuses a token that cannot be sent as a bearer header.
3. Refuses when the remote of the declaration clone does not answer, or holds
   a different commit than the clone.
4. Reads `GET /v1/whoami`. It refuses unless the ledger answers HTTP 200 with
   kind `factory` and subject `identities`.
5. Runs `fiddle config check --json`. It refuses unless the command exits 0
   and the report shows no
   `[factory]` table, the factory `identities`, the actor `identities` and the
   queue of the invocation.
6. Runs `fiddle run <invocation> --json` once, and measures the wall time.
   Before it reads the report, it reads the report for the token. When the
   report holds it, the script deletes the report and fails, and prints no
   field of it.
7. Fails unless the report is `fiddle.run.v0` with an `export` object,
   `export.status` is `delivered`, `activation.run_id` is a lower-case UUID, and
   `export.records` names at least one id.
8. Reads `GET /v1/records?run_id=<run id>&limit=1000`. It fails unless the
   ledger answers HTTP 200 with fewer than 1000 records, every id in
   `export.records` is there, and each was written by `identities`.
9. Posts those records again, without the server fields `seq`, `recorded_at`,
   `written_by` and `factory`. It fails unless the ledger answers
   HTTP 200 and `{accepted: 0, duplicates: N}` for N records. The replay sends the content
   that the ledger returned, not the bytes that fiddle sent. When the two
   differ, the ledger answers 409, refuses the whole batch, and the lane fails.
   `baseline.json` records this as `replay.form` `read-back`. The replay
   proves that the ledger holds each record it returned for the run, and takes
   that content again as a duplicate. It does not prove that the batch fiddle
   sent, byte for byte, replays as a duplicate.
10. Writes `baseline.json` to its evidence directory.
11. Reads each file in its evidence directory for the token. It fails when one
    holds it.
    Otherwise it prints PASS and the path of `baseline.json`.

The script refuses to start when xtrace is on, from `bash -x` or from
`SHELLOPTS`, because a trace prints the token. The token goes to curl on
standard input, never as an argument. curl gets `-q` first, so it reads no
`.curlrc`. After each request, the script reads the answer, the status and
the curl diagnostics for the token. When one holds it, the script deletes each
file of that request that holds it, and stops. Before PASS and again when the
script exits, it reads each file in its evidence directory for the token,
deletes each file that holds it, and reports how many. Its scan list is not
in that directory and holds only file names. The script does not print the stderr of
`fiddle run` or of `fiddle config check`. These two scans find a token in
them. When `grep` or `find` cannot read a file or a directory, the script
stops once, because it cannot tell whether the file holds the token. It does
not scan again at exit. It deletes its scan list when it exits. A signal that
stops the script during the exit scan can leave the list. The list holds file
names, not the token. The script writes no secret, starts no workflow and changes no
declaration.

The script compares a value that it reads from the document, from git, from
the ledger or from the run report in one of five ways: in `python3` or `jq`, on
the decoded value; on the exact bytes that `git config -z` prints, for the
origin URL; after it checks that the value is 40 hexadecimal digits; on one
line of text, which holds no newline; or as a number that `jq` prints. A
value with a trailing newline passes none of these. The script does not
compare the branch name of `origin/HEAD`. It uses that name, and git refuses a
branch name with a control character. The HTTP status is the `%{http_code}` text that curl writes, with no
newline.

Exit codes: 0 is a written baseline. 2 is a refusal before `fiddle run`
starts. After `fiddle run` starts, every failure is 1.

## How to run

The user runs the live lane, after approving the paid run and the ledger
writes.

```sh
scripts/live-factory-ledger.sh --check-prerequisites
scripts/live-factory-ledger.sh
```

## Result

Copy each value from `baseline.json`. A value the run report does not hold
stays "unknown".

### Provenance

| field | value |
| --- | --- |
| work item (invocation) | not measured |
| factory and actor | not measured |
| queue | not measured |
| build (`fiddle --version`) | not measured |
| model | not measured |
| fixture revision | not measured |
| declaration commit | not measured |
| run UUID (`activation.run_id`) | not measured |
| report ref (`report`) | not measured |
| started at | not measured |

### Outcome

| field | value |
| --- | --- |
| exit code | not measured |
| domain outcome | not measured |
| outcome class | not measured |
| ledger outcome | not measured |
| milestone | not measured |

### Usage

| field | value |
| --- | --- |
| wall time | not measured |
| model calls | not measured |
| input tokens | not measured |
| cache read tokens | not measured |
| cache write tokens | not measured |
| output tokens | not measured |
| usage per model | not measured |
| estimated cost (priced) | not measured |
| reported cost (provider) | not measured |
| retries | not measured |
| sensor time | not measured |

The estimated cost is `activation.estimated_cost` (`CostEstimate`), priced from
a price table. The reported cost is the sum of `reported_usd` over the usage
lines (`ModelUsage`). The lane writes it only when every line has
`reported_cost` `complete`, and "unknown" otherwise. The run report holds no
retry count and no sensor time, so the lane writes "unknown" for both. It also
writes "unknown" for the milestone.

### Ledger

| field | value |
| --- | --- |
| export status | not measured |
| records written | not measured |
| records read back | not measured |
| replay form | not measured |
| replay | not measured |
