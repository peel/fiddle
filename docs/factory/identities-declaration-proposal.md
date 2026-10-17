# The identities factory: a declaration proposal

Status: draft for operator review. Nobody has applied it.
Cites: fiddle-kvb2, fiddle-void, fiddle-ws70, docs/technical/decisions/095-the-ledger-export-is-an-effect-that-cannot-change-the-run.md, docs/technical/RUNBOOKS.md, crates/fiddle-cli/src/config.rs, crates/fiddle-runtime/src/ledger/export.rs, crates/fiddle-runtime/src/ledger/project.rs, crates/fiddle-runtime/src/capability/cve.rs, tests/fixtures/ledger/ledger.md, LEDGER_URL_ENV, LEDGER_TOKEN_ENV, SPOOL_ENV, OutcomeClass, DeclarationError, CVE_LABEL, UNPROVED_LABEL

This document proposes how fiddle joins the factory pattern as the factory
`identities`. It is the declaration-review checkpoint that fiddle-kvb2 keeps
before any host workflow or secret changes.

This document changes nothing. It installs no tool, writes no secret, changes no
workflow and turns on no recurring trigger. The live proof in task 1.g stays
blocked until an operator approves and applies a declaration.

The pattern and the field names come from `snowplow-devops/factory` at
`695f0ecaa6f893f27cb906a521d1f9ad39de6633`: `README.md`,
`docs/declaring-a-factory.md` and `schema/factory.schema.json`.

## What is already decided

| decision | value | source |
| --- | --- | --- |
| the factory name | `identities` | fiddle-kvb2: "Factory and actor are both identities, already decided" |
| the actor that fiddle writes on every `run.*` record | `identities` | the same sentence |
| how fiddle writes records | `GET /v1/whoami` and `POST /v1/records` over reqwest, with no SDK and no CLI subprocess | ADR 095 |
| the token fiddle uses | a factory token, never a person token | ADR 095; `fiddle config check` exits 2 on a person token |
| the trigger | `manual`, until a person grants more from the ledger | fiddle-kvb2: "Keep manual triggers until any separately reviewed migration" |

## Where fiddle runs today

Read on 2026-10-17 with `gh api`.

| repository and ref | workflow | trigger | what it runs |
| --- | --- | --- | --- |
| `snowplow-incubator/snowplow-identities` at `main` (`c66d7b0`) | `cve-remediation.yml` | `cron: "0 3 * * *"` and `workflow_dispatch` | the Wiz scan and `anthropics/claude-code-action`. It does not run fiddle |
| `snowplow-incubator/snowplow-identities` at `main` | `jira-quickfix.yml` | `repository_dispatch` and `workflow_dispatch` | `anthropics/claude-code-action` with the fiddle skills plugin. It does not run the fiddle binary |
| `snowplow-incubator/snowplow-identities` at `fiddle/cve-remediation-runs-fiddle` (`4dc28f0`) | `cve-remediation.yml` | the same `cron` and `workflow_dispatch` | `fiddle run cve` from the release `v0.42.0`, pinned by sha256 |
| `peel/fiddle` | `acceptance-repo.yml`, `github-effects.yml`, `release.yml`, `rust.yml`, `skill-quality.yml` | push, pull request, tag and dispatch | the gate, the acceptance lanes and the release. None of them runs fiddle against `identities` |

GitHub runs a `schedule` trigger only from the default branch. The `cron` line
on `fiddle/cve-remediation-runs-fiddle` therefore starts no fiddle run, and each
fiddle run there is a manual dispatch. The toil route (`fiddle run jira:KEY`)
and the pull request route (`fiddle run "pr:<owner>/<repo>#<n>"`) have no
workflow in `snowplow-identities`. A person runs them by hand.

No fiddle release holds the ledger export yet. `v0.45.0-pr.2`, the newest tag,
has no `crates/fiddle-runtime/src/ledger/client.rs`.

## Mapping

| primitive | proposed id | what it maps |
| --- | --- | --- |
| source | `jira` | the Jira project `ISP` at `https://snplow.atlassian.net`, where people file toil tickets and where the CVE workflow files the findings it cannot patch |
| source | `github` | `snowplow-incubator/snowplow-identities`, its pull requests and its reviews |
| source | `wiz` | the container-image scan that `cve-remediation.yml` runs with `wizcli` |
| queue | `toil` | `ISP` tickets with the label `fiddle/toil`, of type `Task` or `Bug`, not done. The label is the `[jira.labels] toil_trigger` default in `docs/technical/RUNBOOKS.md` |
| queue | `cve` | findings of the scan that have a fixed version |
| queue | `review` | open pull requests that fiddle opened in `snowplow-identities`. This is the gate's queue |
| queue | `steer` | fiddle's open pull requests that a reviewer sent back with changes requested |
| agent | `identities` | fiddle itself, on all three routes: `toil`, `cve` and the pull request route |
| gate | `merge` | a person merges the pull request into `main`. It is the one release gate |
| environment | `identities-actions` | the GitHub-hosted runners of `snowplow-identities` |
| person | `APPROVER-TO-BE-NAMED` | not named. The operator names the approver. See "Operator approval" |

The plan gate is passed at filing. A toil ticket carries its own plan, because
the gate in `fiddle run jira:KEY` refuses a ticket that asks a question. A CVE
finding carries its plan too: move the package to the fixed version. The work
gate collapses into the release gate, because the merge is the release.

## Proposed declaration

Eight files under `.factory/`. The approver id is in upper case on purpose. The
schema requires `^[a-z][a-z0-9-]*$`, so `factory validate` refuses the files
until the operator writes a real person id.

`.factory/factory.yaml`

```yaml
name: identities
description: >
  fiddle works requests against snowplow-incubator/snowplow-identities:
  labelled Jira toil tickets, container-scan findings with a fixed version,
  and pull requests a reviewer sent back. Each request ends at a pull
  request that a person merges.
sources:
  - id: jira
    kind: jira
    purpose: Holds the ISP tickets fiddle is asked to work, and the tickets the CVE workflow files for findings it cannot patch.
  - id: github
    kind: github
    purpose: Holds snowplow-incubator/snowplow-identities, the pull requests fiddle opens there, and their reviews.
  - id: wiz
    kind: wiz
    purpose: Holds the container-image scan findings that the CVE workflow reads.
people:
  - id: APPROVER-TO-BE-NAMED
    role: Owns snowplow-identities. Merges or sends back each pull request fiddle opens.
    reads: [review]
covers:
  - repo: snowplow-incubator/snowplow-identities
    source: github
    note: fiddle opens its pull requests here, and the host workflows live here.
ledger: https://ledger.firn.snplow.net
```

`.factory/queues/toil.yaml`

```yaml
id: toil
source: jira
filter: project = ISP AND labels = "fiddle/toil" AND issuetype in (Task, Bug) AND statusCategory != Done
plainLanguage: ISP tickets a person labelled for fiddle, of type Task or Bug, not done yet.
yields: requests
order: oldest-first
```

`.factory/queues/cve.yaml`

```yaml
id: cve
source: wiz
filter: wizcli scan container-image icecube:scan
plainLanguage: >
  Findings of the container-image scan that name a fixed version. The
  workflow builds the image icecube:scan, scans it, and keeps the findings
  with a non-empty fixedVersion.
yields: requests
order: oldest-first
```

`.factory/queues/review.yaml`

```yaml
id: review
source: github
filter: is:pr is:open repo:snowplow-incubator/snowplow-identities author:app/snowplow-identities-ai
plainLanguage: Open pull requests that fiddle opened with its App identity, waiting for a person to merge them.
yields: proposals
order: oldest-first
```

`.factory/queues/steer.yaml`

```yaml
id: steer
source: github
filter: is:pr is:open repo:snowplow-incubator/snowplow-identities author:app/snowplow-identities-ai review:changes_requested
plainLanguage: >
  fiddle's open pull requests that a reviewer sent back. A person runs
  fiddle on the pull request by hand, and fiddle answers the review.
yields: requests
order: oldest-first
```

`.factory/agents/identities.yaml`

```yaml
id: identities
kind: agent
reads: [steer, cve, toil]
trigger:
  kind: manual
  detail: An operator dispatches cve-remediation.yml from the Actions tab of snowplow-identities, or runs fiddle by hand on a ticket or a pull request.
  via: .github/workflows/cve-remediation.yml
  environment: identities-actions
automation: none
runs:
  harness: fiddle
  model: claude-opus-5
  workspace: declaration
  prompt: >
    fiddle works {{ item }} on the route its reference selects. A Jira key
    runs the toil route, the CVE sweep runs the cve route, and a pull request
    runs the pull request route. fiddle writes run.started and run.finished
    itself, over the ledger's HTTP API.
```

`.factory/gates/merge.yaml`

```yaml
id: merge
kind: release
queue: review
approver: APPROVER-TO-BE-NAMED
whatCountsAsYes: The approver merges the pull request into main.
mustCarry:
  - The fiddle report bundle that the run uploaded as the fiddle-reports artifact, linked.
  - Every check the repository's ci workflow runs, reported on the head commit.
  - For a CVE pull request, the label security/cve or security/cve-unproved, and the finding it fixes.
  - For a toil pull request, the Jira ticket it works, linked from the ticket.
sendBackTo: steer
answerability:
  - What changed, and which ticket or finding asked for it?
  - What happens when the change is wrong after release?
```

`.factory/environments/identities-actions.yaml`

```yaml
id: identities-actions
description: >
  GitHub-hosted ubuntu-latest runners in snowplow-incubator/snowplow-identities.
  Each job is ephemeral. The job holds the model key, the Wiz and Jira
  credentials and the App key as repository secrets, and mints the App token.
maintained: By hand, in the workflows, secrets and variables of snowplow-incubator/snowplow-identities.
```

### The `[ledger]` table in each host document

fiddle reads one `[ledger]` table per deployment document. Each table names one
queue, so the CVE document and the toil document each get their own. The
endpoint comes from `FACTORY_LEDGER_URL`, the token from `FACTORY_LEDGER_TOKEN`
and the spool from `FACTORY_LEDGER_SPOOL`, so no table writes them.

The CVE document, `fiddle.toml` in `snowplow-identities`:

```toml
[ledger]
actor = "identities"
queue = "cve"
trigger = "manual"

[ledger.outcomes]
finished = { outcome = "done", enters = "review" }
no_change = { outcome = "done" }
nothing_selected = { outcome = "nothing-to-do" }
handed_off = { outcome = "escalated" }
broken = { outcome = "failed" }
```

The toil document:

```toml
[ledger]
actor = "identities"
queue = "toil"
trigger = "manual"

[ledger.outcomes]
finished = { outcome = "done", leaves = "toil", enters = "review" }
no_change = { outcome = "done", leaves = "toil" }
nothing_selected = { outcome = "nothing-to-do" }
handed_off = { outcome = "escalated" }
broken = { outcome = "failed" }
```

`waiting` has no row in either table. A legacy run that suspends maps to
`waiting` (`crates/fiddle-runtime/src/ledger/export.rs`), and a suspended run
waits on a person or on CI. None of the four ledger outcomes says "waits on CI",
and `nothing-to-do` is reserved for a run that selected no work. With no row,
the run reports `unexported` with an `unmapped_outcome` diagnostic, and it sends
nothing. Decision 4 below asks the operator to choose.

`DeclarationError` refuses a table that maps `nothing_selected` to any outcome
but `nothing-to-do`, or gives it a queue move. Both tables keep that rule.

## Proposed home

**Owner decision required.** The `.factory/` directory goes in one repository.
The owner of that repository approves the declaration and every change to it.

| candidate | for | against |
| --- | --- | --- |
| `snowplow-incubator/snowplow-identities` (proposed) | The host workflows, the secrets and the covered code are here. `via` and `workspace: declaration` resolve in this repository as written | Its owners have not agreed to hold a `.factory/` directory |
| `peel/fiddle` | fiddle's code and its ledger configuration rules are here | fiddle serves more than one deployment. `identities` describes one deployment, not the program. `via` must change to `snowplow-incubator/snowplow-identities:.github/workflows/cve-remediation.yml`, and `workspace` must change |
| `snowplow-devops/applied-ai` | It is the first running factory instance | It covers other work and other approvers. The `identities` owners do not own it |

## Operator approval

The operator answers each item before anybody applies the declaration. This
document records no answer.

1. The home repository and its owner. See "Proposed home".
2. The approver. Write the person id in `people` and in `gates/merge.yaml`. Add
   more people, or `multiApprover`, if the owner wants them.
3. The trigger stays `manual` and `automation` stays `none`. A promotion is a
   later grant that a person makes from the ledger of manual runs.
4. The `waiting` outcome. Choose one: keep it unmapped, so a suspended run is
   not exported; or map it to `escalated`, which also counts a wait on CI as a
   handoff to a person.
5. The `cve` filter. The factory CLI evaluates filters for `linear` and `github`
   only, and Wiz has no query language. The filter is the scan command. `factory
   locate` cannot evaluate this queue.
6. The `review` and `steer` filters select on `author:app/snowplow-identities-ai`.
   They select a pull request only when fiddle opened it with the App token. The
   CVE workflow mints that token only when `FIDDLE_APP_ID` is set. Confirm the
   App slug and that every route uses it.
7. The writer of `run.*` records. `docs/declaring-a-factory.md` says that an
   agent's `run.started` and `run.finished` "come from `factory run`, never from
   anywhere else". fiddle writes them itself, over HTTP, as ADR 095 decides. The
   operator accepts this for the agent `identities`, or asks the ledger owners
   in `#applied-ai` first.
8. The `[ledger.outcomes]` rows and queue moves above. They decide what the
   ledger says about each run.

## Operator prerequisites

These are access and artifacts that this task does not have. The task records
them and guesses none of them.

| prerequisite | who | state |
| --- | --- | --- |
| write access to the home repository | its owner | not held |
| the approver's person id | the home repository's owner | not named |
| a factory token for the factory `identities` | the ledger owners, asked in `#applied-ai` | not minted |
| the repository secret `FACTORY_LEDGER_TOKEN` and the variable `FACTORY_LEDGER_URL` in `snowplow-identities` | an admin of that repository | not set |
| a host spool that survives the runner | the workflow owner | not designed into any workflow |
| a fiddle release that holds the ledger export | the fiddle maintainer | no release holds it; the host pins `v0.42.0` |
| access for the validate action, if the home repository is outside `snowplow-devops` | the owner of `snowplow-devops/factory` | not requested |

## Operator steps

Run these after the approval, in this order. Each step names its check.

### 1. Write and validate the declaration

In the home repository, on a new branch:

```sh
gh api repos/snowplow-devops/factory/contents/install.sh -H 'Accept: application/vnd.github.raw' | bash
factory ledger whoami
factory init --name identities --approver <approved-person-id>
```

Replace the files that `factory init` wrote with the eight files above, with the
approved answers in place. Then:

```sh
factory validate .factory
```

Repeat until it passes. `APPROVER-TO-BE-NAMED` fails the id pattern, so a
passing run shows that a real id replaced it. Add a workflow that runs
`snowplow-devops/factory/validate` pinned to the tag that `factory --version`
prints, and open a pull request. The owner merges it.

### 2. Provision the factory token

Ask in `#applied-ai` for a factory token for the factory `identities`. Then, as
an admin of `snowplow-identities`:

```sh
gh secret set FACTORY_LEDGER_TOKEN --repo snowplow-incubator/snowplow-identities
gh variable set FACTORY_LEDGER_URL --repo snowplow-incubator/snowplow-identities --body https://ledger.firn.snplow.net
gh secret list --repo snowplow-incubator/snowplow-identities
gh variable list --repo snowplow-incubator/snowplow-identities
```

`gh secret set` reads the value from the terminal, so the value is not in the
argument list or the shell history. Never paste the token into a ticket, a
pull request or a log.

### 3. Keep the spool on the host

fiddle spools a batch when the ledger cannot answer. A GitHub-hosted runner is
deleted after the job, and the spool goes with it. fiddle has no default spool
location and refuses a spool inside `[workspace] root`, which is
`/tmp/fiddle-workspaces` in the CVE document.

The proposed host change, for separate review with the workflow owner:

- Set `FACTORY_LEDGER_SPOOL` to `${{ runner.temp }}/fiddle-ledger/spool.ndjson`
  in the step that runs fiddle.
- Before that step, restore the directory with `actions/cache/restore`, key
  `fiddle-ledger-spool-${{ github.run_id }}`, restore key
  `fiddle-ledger-spool-`.
- After that step, with `if: always()`, save the directory with
  `actions/cache/save` under the same key.
- The workflow's `concurrency: group: cve-remediation` already runs one sweep
  at a time, so two runs do not write one spool.

A cache entry that nobody reads for seven days is evicted, and a spooled batch
in it is lost. Read `export.status` in each run report. Each `spooled` status
needs a later run that flushes the spool.

### 4. Check the identity before the first run

The CVE workflow already runs `fiddle config check --capability cve_mitigate
--json` under `set -euo pipefail`. With a `[ledger]` table, that command asks
`GET /v1/whoami`. A person token or a refused token exits 2. An unreachable
ledger exits 11. Either fails the step before fiddle runs. Run the same command
once from a manual dispatch, read `ledger.identity`, and confirm the subject is
the factory `identities`.

### 5. Keep the manual trigger

Dispatch each run by hand from the Actions tab. Do not merge a `cron` line that
runs fiddle into `main`, and do not change `[ledger] trigger` from `manual`. A
person changes either one only after a promotion recorded as a decision.

### 6. Hand over to task 1.g

When steps 1 to 5 are done, task 1.g runs one approved activation, replays its
batch, and reads the run back under the factory `identities`.
