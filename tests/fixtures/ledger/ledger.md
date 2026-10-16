# The ledger contract

This document specifies the factory ledger: the record types, the
write and read protocol, and the guarantees consumers can rely on.
The typed JSON Schemas and fixtures in
[`ledger/schema/`](../ledger/schema/) make this document executable:
the schema wins where prose and schema disagree. The reasoning lives
in the [decision records](adr/INDEX.md).

The ledger is append-only. The server never edits or deletes an
accepted record. A correction is a later record.

Two definitions the whole contract rests on. **A run is one
activation of a declared actor's implementation**: it starts, does
zero or more things, and ends. A daemon records one run per unit of
work it accepts. A suspended activation (a deploy waiting at a
checkpoint) is two runs, linked by refs. **The actor that ends an
item's stay in a queue records the transition**: the builder records
build to validation, the validator records validation onward or back,
the approver's report records the movement a yes causes. Arrival has
no ending actor, so the first actor to read an item records its
entry, stamping `occurred_at` from the artifact's own creation time.

## Record spine

Every record has these fields. `id`, `type`, and `occurred_at` are
required on every record. `run_id` and `via` are mutually exclusive,
and every record has exactly one of them. The three `run.*` types
always have `run_id`, never `via`.

Name formats: `factory`, `actor`, `queue`, `gate`, and `outcome`
values match `^[a-z][a-z0-9-]*$`, maximum 64 characters. `harness` is
an open string, maximum 64 characters. Timestamps are RFC 3339 UTC
and the `Z` suffix is required: a numeric offset is rejected. The
server keeps microsecond precision: finer fractions are truncated on
write, and a replay differing only past microseconds is a duplicate,
not a conflict.

| Field | Set by | Type | Meaning |
|---|---|---|---|
| `id` | writer | UUID | Client-minted identity. A retried batch re-sends the same ids. The server skips a known id with identical content. The server rejects a known id with different content. |
| `type` | writer | enum | `run.started`, `run.finished`, `state.changed`, `edge.asserted`, `edge.retracted`, `run.event`. The list is closed and grows only by schema release. |
| `factory` | token type decides | string | Factory token: the server derives it from the token and rejects a body that carries it. Person token: required in the body, because person tokens span factories. |
| `actor` | writer | string | The declared agent, worker, or person id (from the factory's `agents/` or its `people` list) who performed the recorded act. On `run.*` records: the executing actor, agent or worker, required. On a state change written by a run: omitted, inherited from the run. On gate decisions and edge records: the deciding person, required. On every `via` write, human or webhook: required. A record without `run_id` always carries `actor`. Never a raw external identity: a webhook relay maps what it observed (a GitHub login) to the declared actor before it writes, and fails loud when it cannot. |
| `run_id` | writer | UUID | The run this record belongs to. |
| `via` | writer | string | How the ledger learned this when no run wrote it: `human`, or `webhook:<name>` with `<name>` matching `^[a-z][a-z0-9-]*$`. Legal only on `state.changed` and edge records. Edge records are always `via: human`. |
| `occurred_at` | writer | RFC 3339 UTC | When the fact happened, on the writer's clock. Durations, windows, and rollups use it. |
| `seq` | server | bigint | Strictly increasing. The cursor for pagination and sync, and the order for the edge fold. A reader at cursor N never misses a record that later becomes visible with `seq <= N`: writers serialize on a counter row inside the insert transaction, so seq order equals visibility order. |
| `recorded_at` | server | RFC 3339 UTC | When the ledger accepted the record. Diagnostics only. A large gap from `occurred_at` marks a late write. |
| `written_by` | server | string | The subject of the token that wrote the record: a factory name, or a person's email. Returned on every read, rejected on write. A `run.started` written by a person is an interactive run. |

## Record types

### `run.started`

One activation of a declared actor's implementation begins. A
sub-agent is not a run; its usage folds into the parent run's usage
lines.

| Field | Required | Meaning |
|---|---|---|
| `harness` | yes | What executes the actor's loop: `claude-code`, `n8n`, a vendor's runner. |
| `model` | no | The primary model, when known at start. |
| `session` | no | The harness session id, for tracing to a transcript. |
| `queue` | no | The queue this run read, as declared in `queues/`. |
| `trigger` | no | What actually started this run: `schedule`, `event`, `manual`. The declaration names the intended trigger; this records the real one. |
| `environment` | no | The declared environment id the run executed in. |

### `run.finished`

The same run ends. A `run.started` with no `run.finished` is the
crash signal.

| Field | Required | Meaning |
|---|---|---|
| `outcome` | yes | The run's outcome. The wire field is a free name in the spine's format. `factory run` writes one of four: see below. |
| `notes` | no | Free text, maximum 4096 bytes. The specific behind the outcome. |
| `usage` | every v3 writer | Usage lines, one per model, maximum 32. Empty when no model ran. Absent only on a run written before v3. |

A run started by `factory run` ends in one of four outcomes, and the
two loops read exactly these:

| Outcome | Meaning | Read for |
|---|---|---|
| `done` | The item left the agent's queue by the agent's work. | Promotion, once the gate's verdict on what the run produced (`gate_approved`, `gate_sent_back`, `check_passed`, `check_failed` on the produced refs) is read beside it. |
| `escalated` | The item went to a person, by the agent's judgment or a declared halt. | Rule 5: a high rate says a filter or a skill needs work. Never a demotion on its own. |
| `nothing-to-do` | The queue was empty. Reserved: an empty run is evidence. | Cron versus webhook at promotion: a high rate against a schedule says the schedule is wrong. |
| `failed` | The run did not finish, or the harness exited without reporting. | Demotion. |

Whether a `done` was right is the gate's to say, and the ledger
records that on the refs the run produced, never on the run.

A usage line is `{model, input_tokens, output_tokens,
cache_read_tokens, cache_write_tokens, calls, web_search_requests,
reported_cost?}`. `model` is required, plus at least one token count.
Counts, `calls`, and `web_search_requests` are non-negative integers;
web searches are billed per request, apart from tokens. One line per model: no two lines
share a `model` (the server's check), and a run's total is the sum of
its lines. That is the shape harnesses actually report: per-model
totals with sub-agent usage folded in, reasoning and thinking tokens
counted inside `output_tokens`. Token counts are the source of truth
for cost. Dashboards compute dollars from tokens and a price table.
`reported_cost` is the only permitted money field: a non-negative
number in USD, an optional cross-check when a harness reports one.

Every writer at v3 or later sends `usage`, so a run's cost is known:
`factory run` reads it from the harness, and both SDKs send an empty
list when given none. The server still accepts a `run.finished`
without it, from writers pinned to v2; it will require it once none
remain. Why the writers own the rule, and how `factory run` reads the
harness, is in
[usage is mandatory in the writers](adr/usage-is-mandatory-in-the-writers.md).

### `state.changed`

Work moved. `kind` is a closed enum, so one query serves every
factory.

| Kind | Meaning |
|---|---|
| `entered_queue` | The item named by `refs` entered `queue`. |
| `left_queue` | It left `queue`. |
| `gate_approved` | A person approved at the gate named by `gate`. `actor` and `gate` required. One record per approving person; whether the gate is satisfied is a projection over its records. |
| `gate_sent_back` | A person sent it back from the gate named by `gate`, reasons in `notes`. `actor` and `gate` required. |
| `check_passed` | A declared check reported clean. `rule` names the checked artifact by ref. |
| `check_failed` | A check found a problem. `rule` is optional: a failure citing a rule ref may drive the send-back the validator's grant allows; a failure with no rule is the validator's opinion, attached as evidence for the person at the gate, and never sends back. |
| `checkpoint_reached` | The deploy reached the declared checkpoint named by `checkpoint`. |
| `halted` | An automatic halt fired, reasons in `notes`. |
| `filed` | A request entered a factory's intake, from a ship or a person, in the same factory or another. The destination's writer records it. `refs.derived_from` carries what caused it. |
| `shipped` | The work reached the world: a deploy, a publication, a send. |

Fields: `kind` (required), `queue` (required, except optional on
`shipped`), `refs` (required, at least one ref), `gate` (gate kinds
only), `rule` (a ref, check kinds only), `checkpoint`
(`checkpoint_reached` only), `notes` (optional, 4096 bytes).

A rule is an artifact in the world: a CI workflow, a checklist line,
a decision record. `rule` cites it as an ordinary ref. There is no
rule registry.

Gate kinds are legal only for gates: a queue read by people that
yields proposals. The human queue is not a gate (it yields requests),
so a person working it writes ordinary transitions `via: human`,
never gate records.

Durable decisions need no vocabulary of their own. A decision enters
the corpus through a gate: `gate_approved` with `produced:` naming
the decision's ref. Supersession lives in the decision artifact,
where the corpus keeps content.

### `edge.asserted` / `edge.retracted`

A person corrects the ref graph: `{from_ref, to_ref, reason}`, with
`actor` and `via: human`. The edge is always a derivation edge, so
there is no role field. Only a person can retract. The original
record stays in the ledger.

### `run.event`

Agent-owned observations, 0-N per run, for self-learning. The shape
is `{kind, payload}`: `kind` is a free string, `payload` is JSON with
a 16KB cap. Run events are outside the contract. No dashboard, grant,
or rule may depend on a payload. Guidance: about ten per run. When a
payload field becomes something a consumer needs, promote it to a
typed record by schema release.

## Refs and the journey graph

The ledger never mints work-item identity. A record's `refs` carries
external identifiers in the form `system:key`, for example
`notion:prd-77` or `jira:PLAT-101`, grouped by role:

- `derived_from`: the upstream refs this work exists because of.
- `produced`: artifacts this work created.
- `touched`: shared artifacts modified in passing.

**The fold rule.** ledgerd's graph endpoint implements it once, and
analytics can reimplement it from this paragraph. The graph has one
edge type, derivation, keyed by the pair `(from_ref, to_ref)`. A
`state.changed` asserts every pair of one `derived_from` ref and one
`produced` ref. So `derived_from: [A, B]` with `produced: [C, D]`
asserts A→C, A→D, B→C, B→D. `edge.asserted` and `edge.retracted` act
on one pair. An edge exists if the latest record for its pair, in
`seq` order, is an assert. `touched` refs make no edges, so a shared
pipeline cannot join two unrelated features. Traversal starts at a
root ref, walks edges in the derivation direction, and visits each
node once, so cycles terminate.

A chain breaks when work crosses a manual step without its refs.
That is visible, not fatal. The next agent that sees both refs
records them together, or a person asserts the edge by CLI.

## Write protocol

`POST /v1/records` with a JSON body `{records: [...]}`.

- The server validates the batch against the schema, then inserts it
  in one transaction. All records land, or none do.
- Writes are idempotent. The server skips a record whose `id` it
  already holds with identical content, and counts it a duplicate. A
  fully duplicate batch is a no-op success. An empty batch is a
  success. A known `id` with different content rejects the batch
  whole.
- Caps, each rejecting the batch whole before any insert: 1000
  records per batch, 4MB body, 4096-byte notes and reasons, 16KB
  run-event payloads, 32 usage lines, one usage line per model, 64
  refs per role, 256-byte refs.
- Tenancy: with a factory token, a `factory` field in the body
  rejects the batch, and the server stamps the token's factory. With
  a person token, `factory` is required on every record.
- Responses: `200 {accepted, duplicates}`. Errors return
  `{error, record_index?, record_id?}`, where `error` is a message
  and the optional fields name the first bad record: `400` for
  schema-invalid or over-cap, `401`/`403` for token problems, `409`
  for an `id` reused with different content.

## Read protocol

- `GET /v1/records?after=<seq>&limit=<n>`, with filters `factory`,
  `actor`, `run_id`, `type`, `ref`, `since` (against `occurred_at`).
  Filters combine with AND. `ref` matches a record that carries that
  exact ref in any role, or as an edge record's `from_ref` or
  `to_ref`, so a ref query surfaces corrections too. `limit` defaults to 100, maximum 1000.
  Returns `{records: [...], next: <seq>}` in `seq` order. Walk `next`
  to read everything. Every returned record carries `written_by`.
  Factory tokens read their own factory. Person tokens read across
  factories.
- `GET /v1/graph?root=<ref>` returns the folded journey graph from
  `root`: `{root, nodes: [{ref, state_changes: [...]}], edges:
  [{from, to, asserted_by}], truncated}`. The server bounds traversal
  at depth 32 and 10000 nodes (server configuration, these defaults)
  and sets `truncated: true` when a bound is hit; an edge leading
  past a bound is dropped with it, so the result never points at a
  node it does not hold. This is the only fold over HTTP.

- `GET /v1/whoami` returns `{kind, subject}` for the bearer token:
  `factory` and the factory's name, or `person` and the person's
  email. A writer calls it before recording anything, so a runtime
  holding the wrong kind of token is caught before a year of runs is
  misfiled.

There are no aggregation endpoints. Dashboards and reports read
Snowflake.

## Authentication

Bearer tokens over HTTPS only. The CLI manages them: `factory ledger
token create|list|revoke`. A token is an opaque string with at least
32 bytes of entropy. Postgres stores only its SHA-256 hash, with the
token's kind, its subject (a factory name or a person's email), and
its created and revoked times. Rate limits sit at the ingress.

ledgerd can also run an internal admin listener that mints person
tokens for the firn portal, so a signed-in user gets a token without
an operator, and lets the portal's admins list, mint, and revoke
factory tokens. The public ingress never routes it. It is specified in
[ledger-admin-mint](specs/ledger-admin-mint.md) and
[ledger-admin-token-management](specs/ledger-admin-token-management.md).

- **Factory tokens** write and read one factory. Agents, workers, and
  webhook relays use them. They never write `via: human` records: the
  server refuses the batch with 403.
- **Person tokens** are bound to a person. They write gate decisions,
  edge records, the ordinary records of work a person performs
  (`via: human`), and the run records of an agent a person launches
  by hand (`run.*`), and read across factories. They never write
  webhook records: a person is not a relay, and a `via: webhook:*`
  record on a person token is 403.

The server stores the writing token's subject beside every record and
returns it on every read as `written_by`. A record's `actor` names the
declared agent, worker, or person who performed the act; `written_by`
shows who wrote the record. The two together make impersonation
auditable, and they settle one reading rule: **a run whose
`run.started` was written by a person token is an interactive run.**
It is evidence about the agent's behaviour, and never evidence for an
automation grant. A run written by a factory token is the declared
harness running the declared agent with no person steering, even when
a person pressed the button that started it.

## Availability and the spool

ledgerd is stateless. Every durable fact is in Postgres. The spool
covers one failure only: an unreachable or erroring server. Then the
SDK appends the batch to a local ndjson spool and replays it later.
The spool is one file per factory, at
`$FACTORY_LEDGER_SPOOL` or `~/.factory/spool/<factory>.ndjson`,
opened append-only so concurrent writers stay line-safe. The SDK
flushes it before the next write, and `factory ledger flush` flushes
it on demand. Record ids make replay safe to repeat. `occurred_at`
keeps late analytics honest; `recorded_at` shows the lag.

Everything else fails loud at the call site. A schema-invalid record
is a bug, never spooled. An authentication failure returns, never
spooled. A failed spool write returns. A spooled batch the server
later rejects stays in the spool, and the flush reports it. Writers
without an SDK, such as curl in CI, fail loud on everything.

## Storage and the Snowflake sync

One `records` table, unpartitioned, with a unique index on `id`.
Columns mirror the spine, plus a JSON body for type-specific fields
and a `written_by` column holding the writing token's subject.
The table syncs to Snowflake incrementally on `seq`. The sync, and
every consumer, can rely on:

- Append-only: rows are never updated or deleted, and `seq` never
  reuses or reorders.
- Additive-only schema: columns and enum values are added, never
  renamed, removed, or repurposed.
- The tokens table never syncs.

Nothing ages out of Postgres. Removing a record, for example a pasted
secret, is a manual DBA act, documented with the incident.

## Versioning

The contract versions with `ledger/schema/`. Changes are additive.
Anything else is a new major version and a deliberate migration. SDKs
and the GitHub Action pin the schema version they were built against
and prove conformance with its fixtures.
