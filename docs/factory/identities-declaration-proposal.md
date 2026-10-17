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
| `snowplow-incubator/snowplow-identities` at `main` | `release.yml` | `push: tags: '*'` | builds the image `snowplow/icecube:<tag>`, scans it with Wiz and pushes it. A merge into `main` does not release |
| `snowplow-incubator/snowplow-identities` at `fiddle/cve-remediation-runs-fiddle` (`4dc28f0`) | `cve-remediation.yml` | the same `cron` and `workflow_dispatch` | `fiddle run cve` from the release `v0.42.0`, pinned by sha256, with the document `fiddle.toml` |
| `snowplow-incubator/snowplow-identities` at `fiddle-ai-trial` (`ada03f0`), an unmerged trial | `fiddle-toil-trial.yml` | `pull_request_review: submitted` on #311, when an `OWNER`, `MEMBER` or `COLLABORATOR` writes `/fiddle jira:<KEY>` in the review body | `fiddle run jira:<KEY>` from `v0.45.0-pr.2`, pinned by sha256, with the document `.github/fiddle-ai/deployment.toml`, as the App |
| `snowplow-incubator/snowplow-identities` at `fiddle-ai-trial` (`ada03f0`), an unmerged trial | `fiddle-ai.yml` | today, only `pull_request_review: submitted` on #311, when an `OWNER`, `MEMBER` or `COLLABORATOR` mentions `@` and the handle in the variable `FIDDLE_AI_HANDLE`. The file also names `issue_comment: created`, which starts no run until the file is on `main` | `fiddle run "pr:<owner>/<repo>#<n>"` from `v0.45.0-pr.2`, pinned by sha256, with the same document, as the App |
| `peel/fiddle` at `feat/observation-runtime` (`d620090`) | `acceptance-repo.yml`, `github-effects.yml`, `release.yml`, `rust.yml`, `skill-quality.yml` | push, pull request, tag and dispatch | the gate, the acceptance lanes and the release. None of them runs fiddle against `identities` |

GitHub runs a `schedule` trigger only from the default branch. The `cron` line
on `fiddle/cve-remediation-runs-fiddle` therefore starts no fiddle run, and each
fiddle run there is a manual dispatch.

The branch `fiddle-ai-trial` is the head of pull request #311, "fiddle-ai trial
(do not merge)", which is open. `fiddle-toil-trial.yml` begins "Trial only. Do
not merge." GitHub runs a `pull_request_review` workflow from the pull request's
merge ref, which holds the branch's workflow files. Only #311's merge ref holds
the two trial workflows, so a review starts them only on #311. GitHub runs an
`issue_comment` workflow only from the default branch, and `main` (`c66d7b0`)
has no `fiddle-ai.yml`, so a comment starts no fiddle run.
`fiddle-toil-trial.yml` has 3 runs: 1 succeeded and 2 failed.
`fiddle-ai.yml` has 4 runs: the job ran in 2 and was skipped in 2. All 7 runs
are on `pull_request_review` of #311, on 2026-10-15 and 2026-10-16. None is on
`issue_comment`. Pull request #312, from the branch `fiddle/ISP-302`, was
opened by `snowplow-identities-ai[bot]` on 2026-10-16 and is open. Its merge
ref has no `fiddle-ai.yml`, it has no review, and no fiddle workflow ran on it. `fiddle-ai.yml` is
the template `docs/technical/host-workflow-fiddle-ai.yml` of `peel/fiddle` (ADR
093), with the tag, the digest, the checkout ref, a Go setup step and an upload
step changed. These are event-triggered runs, not manual dispatches. Decision 3
asks how they relate to the declared `trigger: manual`.

No fiddle release holds the ledger export yet. `v0.45.0-pr.2`, the newest tag,
has no `crates/fiddle-runtime/src/ledger/client.rs`. Both pinned releases,
`v0.42.0` and `v0.45.0-pr.2`, are older.

## Mapping

| primitive | proposed id | what it maps |
| --- | --- | --- |
| source | `jira` | the Jira project `ISP` at `https://snplow.atlassian.net`, where people file toil tickets and where the CVE workflow files the findings it cannot patch |
| source | `github` | `snowplow-incubator/snowplow-identities`, its pull requests and its reviews |
| source | `wiz` | the container-image scan that `cve-remediation.yml` runs with `wizcli` |
| queue | `toil` | `ISP` tickets with the label `fiddle/toil`, of type `Task` or `Bug`, not done. The label is the `[jira.labels] toil_trigger` default in `docs/technical/RUNBOOKS.md`, and the trial document writes it |
| queue | `cve` | findings of the scan with severity `HIGH` or `CRITICAL`, or with a known exploit and a fixed version |
| queue | `review` | open pull requests that fiddle opened in `snowplow-identities`. This is the gate's queue |
| queue | `steer` | fiddle's open pull requests that a reviewer sent back with changes requested. Today no send-back on a fiddle pull request starts a run, because no fiddle pull request holds `fiddle-ai.yml` and `main` does not. A person runs fiddle on it by hand |
| agent | `identities` | fiddle itself, on all three routes: `toil`, `cve` and the pull request route |
| gate | `merge` | a person merges the pull request into `main`. The draft declares it the release gate. Decision 2 asks the operator to confirm or change that |
| environment | `identities-actions` | the GitHub-hosted runners of `snowplow-identities` |
| person | `APPROVER-TO-BE-NAMED` | not named. The operator names the approver. See "Operator approval" |

The plan gate is passed at filing. A toil ticket carries its own plan, because
the gate in `fiddle run jira:KEY` refuses a ticket that asks a question. A CVE
finding with a fixed version carries its plan too: move the package to the
fixed version.

The merge is not the release in `snowplow-identities`. `release.yml` releases on
a tag push. The draft still declares the merge gate as `kind: release`, which is
correct only if the operator accepts the merge as the release and says so.
Decision 2 records the choice.

## Proposed declaration

Eight files under `.factory/`. The approver id is in upper case on purpose. The
schema requires `^[a-z][a-z0-9-]*$`, so `factory validate` refuses the files
until the operator writes a real person id.

`.factory/factory.yaml`

```yaml
name: identities
description: >
  fiddle works requests against snowplow-incubator/snowplow-identities:
  labelled Jira toil tickets, container-scan findings, and pull requests a
  reviewer sent back. Each request ends at a pull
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
  Findings of the container-image scan with severity HIGH or CRITICAL, or
  with a known exploit and a fixed version. The workflow builds the image
  icecube:scan and scans it. It splits the findings into those with a fixed
  version and those without, and runs fiddle when either list is not empty.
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
  fiddle's open pull requests that a reviewer sent back. Today no send-back
  starts a run, because fiddle-ai.yml is only on the trial branch, and a
  person runs fiddle on the pull request by hand. After fiddle-ai.yml merges
  to main, a review or a comment that mentions the App handle starts a run.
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
  detail: An operator dispatches cve-remediation.yml from the Actions tab of snowplow-identities. On the trial pull request #311 only, a member starts a toil run or a pull request run with a review that names fiddle. A person runs fiddle by hand on any other ticket or pull request. Decision 3 settles whether review-started runs count as manual.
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

fiddle reads one `[ledger]` table per deployment document, and each table names
one queue. Three tables follow, one for each route. On the trial branch the toil
route and the pull request route read one document,
`.github/fiddle-ai/deployment.toml`. That document must split in two before
export, or every pull request run is recorded on the `toil` queue. The split is
a host change for separate review. The endpoint comes from
`FACTORY_LEDGER_URL`, the token from `FACTORY_LEDGER_TOKEN` and the spool from
`FACTORY_LEDGER_SPOOL`, so no table writes them. Every table writes
`trigger = "manual"`. fiddle writes that value on each `run.started`; it does not
read the event that started the run.

The CVE document, `fiddle.toml` on `fiddle/cve-remediation-runs-fiddle`:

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

The pull request document:

```toml
[ledger]
actor = "identities"
queue = "steer"
trigger = "manual"

[ledger.outcomes]
finished = { outcome = "done" }
no_change = { outcome = "done" }
nothing_selected = { outcome = "nothing-to-do" }
handed_off = { outcome = "escalated" }
broken = { outcome = "failed" }
```

`waiting` has no row in any table. A legacy run that suspends maps to
`waiting` (`crates/fiddle-runtime/src/ledger/export.rs`), and a suspended run
waits on a person or on CI. None of the four ledger outcomes says "waits on CI",
and `nothing-to-do` is reserved for a run that selected no work. With no row,
the run reports `unexported` with an `unmapped_outcome` diagnostic, and it sends
nothing. Decision 4 below asks the operator to choose.

`DeclarationError` refuses a table that maps `nothing_selected` to any outcome
but `nothing-to-do`, or gives it a queue move. All three tables keep that rule.

## Proposed home

**Owner decision required.** The `.factory/` directory goes in one repository.
The owner of that repository approves the declaration and every change to it.

| candidate | for | against |
| --- | --- | --- |
| `snowplow-incubator/snowplow-identities` (proposed) | The host workflows, the secrets and the covered code are here. `via` and `workspace: declaration` resolve in this repository as written | Its owners have not agreed to hold a `.factory/` directory. It is in `snowplow-incubator`, so the private validate action does not reach it (see "Operator prerequisites") |
| `peel/fiddle` | fiddle's code and its ledger configuration rules are here | fiddle serves more than one deployment. `identities` describes one deployment, not the program. `via` must change to `snowplow-incubator/snowplow-identities:.github/workflows/cve-remediation.yml`, and `workspace` must change |
| `snowplow-devops/applied-ai` | It is the first running factory instance | It covers other work and other approvers. The `identities` owners do not own it |

## Operator approval

The operator answers each item before anybody applies the declaration. This
document records no answer.

1. The home repository and its owner. See "Proposed home".
2. The release gate. `release.yml` in `snowplow-identities` releases on a tag
   push, not on a merge. Choose one:
   - Keep `merge` as `kind: release`, and record that the operator accepts the
     merge as the release and why.
   - Change `merge` to `kind: work`, and declare a release gate whose approver
     pushes the tag. Its queue needs a source and a filter for "merged and not
     yet tagged", which this draft does not have. Name them with the gate.

   Then write the approver's person id in `people` and in each gate. Add more
   people, or `multiApprover`, if the owner wants them.
3. The trigger. The declaration says `kind: manual`, `automation: none`, and
   every `[ledger]` table writes `trigger = "manual"`. Today the two trial
   workflows start fiddle only on a `pull_request_review` of #311 that a member
   writes. Choose one:
   - The member's review or comment is the person launching the run by hand,
     and `trigger` stays `manual`. Write that in the agent's `detail`.
   - The runs are event-triggered. Then `trigger: event` is a promotion, which
     a person grants from the ledger of manual runs and records as a decision.
     Until then, the trial workflows do not export to the ledger.

   Today no send-back on a fiddle pull request starts a run, and no comment
   starts one. Two paths apply only after `fiddle-ai.yml` merges to `main`: a
   comment that mentions the handle, and a mention on any pull request, not
   only on fiddle's own. No declared queue yields a pull request that fiddle
   did not open. Before that merge, decide whether to add a queue for it or to
   limit the workflow to fiddle's pull requests.
4. The `waiting` outcome. Choose one: keep it unmapped, so a suspended run is
   not exported; or map it to `escalated`, which also counts a wait on CI as a
   handoff to a person.
5. The `cve` and `toil` filters. The factory CLI ships source evaluators for
   `linear` and `github` only (`cli/internal/source/` at the pinned revision).
   `factory run` and `factory locate` cannot evaluate the `jira` queue `toil` or
   the `wiz` queue `cve`. Wiz has no query language, so the `cve` filter is the
   scan command.
6. The `review` and `steer` filters select on `author:app/snowplow-identities-ai`.
   They select a pull request only when fiddle opened it with the App token. The
   CVE workflow mints that token only when `FIDDLE_APP_ID` is set. Confirm the
   App slug and that every route uses it.
7. The model. The agent declares `claude-opus-5`, the model in the CVE
   document. The trial document `.github/fiddle-ai/deployment.toml` sets
   `claude-sonnet-5`. One agent declares one model. Choose the model, or
   declare one agent for each route.
8. The writer of `run.*` records. `docs/declaring-a-factory.md` says that an
   agent's `run.started` and `run.finished` "come from `factory run`, never from
   anywhere else". fiddle writes them itself, over HTTP, as ADR 095 decides. The
   operator accepts this for the agent `identities`, or asks the ledger owners
   in `#applied-ai` first.
9. The `[ledger.outcomes]` rows and queue moves above. They decide what the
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
| a fiddle release that holds the ledger export | the fiddle maintainer | no release holds it; the host pins `v0.42.0` and the trial pins `v0.45.0-pr.2` |
| access to the private `snowplow-devops/factory` validate action from the home repository | the owner of `snowplow-devops/factory` | argued, not observed: the access setting of `snowplow-devops/factory` could not be read (the API answered 404). The upstream `docs/declaring-a-factory.md` says the action is private and is reachable after the switch "Accessible from repositories in the snowplow-devops organization". `gh api` reports `snowplow-devops/factory` as `private`. GitHub lets a private repository share its actions only with its own organization, and `snowplow-identities` is in `snowplow-incubator`. Without other access, or a home in `snowplow-devops`, the CI step of step 1 cannot run |
| read access to `snowplow-devops/factory` for the person who installs the CLI | the owner of `snowplow-devops/factory` | not checked for the operator |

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

### 3. Add the `[ledger]` table to each deployment document

This is a host change for separate review. This task does not make it.

- Add the CVE table above to `fiddle.toml` on `fiddle/cve-remediation-runs-fiddle`.
- Split `.github/fiddle-ai/deployment.toml` on `fiddle-ai-trial` into a toil
  document and a pull request document. Point `FIDDLE_CONFIG` in
  `fiddle-toil-trial.yml` and `fiddle-ai.yml` at the matching one. Add the toil
  table and the pull request table.
- Move each pinned `FIDDLE_TAG` and `FIDDLE_SHA256` to a release that holds the
  ledger export. An older release refuses the unknown `[ledger]` key.

### 4. Wire the token and the URL into each step that runs fiddle

This is a workflow change for separate review. This task does not make it.

Add these lines to the `env` of the step that runs fiddle: "Run fiddle for CVE
remediation" in `cve-remediation.yml`, "Run fiddle on the ticket" in
`fiddle-toil-trial.yml` and "Run fiddle on the pull request" in `fiddle-ai.yml`.

```yaml
FACTORY_LEDGER_TOKEN: ${{ secrets.FACTORY_LEDGER_TOKEN }}
FACTORY_LEDGER_URL: ${{ vars.FACTORY_LEDGER_URL }}
```

Add `FACTORY_LEDGER_SPOOL` in the same place, as step 5 says. Give the token to
no other step.

### 5. Keep the spool on the host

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
- Use a different key prefix in each workflow.
- `cve-remediation.yml` has `concurrency: group: cve-remediation`, and
  `fiddle-toil-trial.yml` has `group: fiddle-toil-trial`, so each runs one job
  at a time. `fiddle-ai.yml` groups by pull request number. Today it runs only
  on #311, but after it merges to `main`, two of its runs on different pull
  requests can overlap. The later save then holds only its
  own run's spool, and a batch that only the earlier run spooled is lost.
  Give `fiddle-ai.yml` one group for the whole workflow, or accept that loss.

A cache entry that nobody reads for seven days is evicted, and a spooled batch
in it is lost. Read `export.status` in each run report. Each `spooled` status
needs a later run that flushes the spool.

### 6. Check the identity before the first run

The CVE workflow runs `fiddle config check --capability cve_mitigate --json`,
and both trial workflows run `fiddle config check --config "$FIDDLE_CONFIG"`,
each under `set -euo pipefail` before fiddle runs. With a `[ledger]` table, that
command asks `GET /v1/whoami`. A person token or a refused token exits 2. An
unreachable ledger exits 11. Either fails the step before fiddle runs. Run
`fiddle config check --json` once with each document, read
`ledger.identity.factory`, and confirm it is `identities`.

### 7. Keep the manual trigger

Dispatch each CVE run by hand from the Actions tab. Do not merge a `cron` line
that runs fiddle into `main`, and do not change `[ledger] trigger` from
`manual`. Do not merge `fiddle-ai-trial` before decision 3 is taken. A person
changes any of these only after a promotion recorded as a decision.

### 8. Hand over to task 1.g

When steps 1 to 7 are done, task 1.g runs one approved activation, replays its
batch, and reads the run back under the factory `identities`.
