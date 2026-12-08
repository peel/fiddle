# 100 — An unindexed Jira create settles by bounded absence

Status: accepted; supersedes [096](096-observed-capability-records-and-extension-boundaries.md) for an `Unknown` Jira-create claim only
Cites: crates/fiddle-runtime/src/factory/claim.rs, crates/fiddle-runtime/src/jira/file_verdict.rs, crates/fiddle-runtime/src/jira/error.rs, crates/fiddle-runtime/src/cve/factory.rs, crates/fiddle-runtime/tests/factory_claim.rs, crates/fiddle-acceptance/tests/factory_cve.rs, ArrivalBarred::Unindexed, UNINDEXED_BOUND_MS, CLAIMED_AT, JiraError::Claimed, JiraError::SentUnsettled, Inspection::NotSent, an_unindexed_claim_settles_by_absence_only_once_its_bound_has_passed, a_create_answered_503_settles_by_absence_only_once_its_claim_is_past_the_bound, a_claim_past_the_bound_whose_issue_exists_settles_as_filed_and_files_nothing, a_create_answered_503_after_it_was_sent_stays_unknown_and_says_why

## Context

fiddle-ga86, before U8 of fiddle-4izo switches the CVE deployment to the observed route. ADR 096 says that only an inspection of the destination settles an `Unknown` claim, and that this build has no command that settles one. ADR 079 classes a Jira create answered 408 or 5xx after it was sent as `JiraError::SentUnsettled`, which stays `Unknown`. The next inspection reads the claim on the ledger issue, finds no issue carrying the marker, and answers `JiraError::Claimed`. Absence in Jira search does not prove that the create never landed, because the search index admits a new issue late. So one 503 from a gateway stopped every later run of the deployment, and nothing could settle the claim.

## Decision

**An `Unknown` Jira-create claim becomes `ProvenNotSent`, and the run files it again, when the inspection finds no issue carrying its marker and the claim is at least 24 hours old. Before that, it stays `Unknown`.**

The user decided this on 2026-12-07 (fiddle-4izo fix RULINGS item 5).

- `FileVerdict` writes the claim on the ledger issue with `claimed_at_ms`, the time of the write. `JiraError::Claimed` carries that time when the claim holds it.
- The CVE filing's inspection turns a `Claimed` failure that carries a time into `Inspection::NotSent` with `ArrivalBarred::Unindexed { claimed_at_ms, bound_ms }`, where `bound_ms` is `UNINDEXED_BOUND_MS`, 24 hours. That is far past the index lag of Jira Cloud. The bound is a constant, not configuration.
- `claim::run` reads the bound against its injected `Clock`. At or past `claimed_at_ms + bound_ms`, the bar holds: the claim is recorded `ProvenNotSent` and dispatched once. Before that, the claim stays `Unknown` and the run suspends with `unresolved_effect`. The suspension names the cause, the time the claim was taken, and the time from which its absence settles it.
- An inspection that finds the issue settles the claim as `Committed` with its key, whatever its age. Nothing is filed.
- Every other claimed effect keeps ADR 096: Git, GitHub, toil's Jira writes, and a Jira claim written before this change, which carries no time and so never settles by absence.

## Consequences

- Worst case: one duplicate ticket. If the create landed and the issue still cannot be found by its marker 24 hours later, the run files a second ticket that carries the same marker. That can happen if the index lags longer than the bound, or if a person removed the marker label. The claim then records the second ticket's key, and nothing in the run reports the duplicate. This is argued from the code; no test drives it.
- That worst case holds because every other path that files again needs a proof that no create was sent. The audit after RULINGS item 9 read every write in `jira/` and every Jira write toil sends. Only the claim write and the create could end not committed. The key write after a 201 could too, through an `Unconnected` error that the `?` passed on, and that path filed a second ticket with no bound. It is now `JiraError::Unrecorded`, which is `Unknown`. A toil comment or link sends one write, and a transition sends one write and up to two reads: the transitions it offers before the write and, after a 404, the credential check. Each ends not committed only when its write never left the client or the site refused it with a 4xx, so writing it again cannot write it twice. This audit is read off the code; the lanes in ADR 079 drive the create and the key write only.
- A Jira claim from before this change has no `claimed_at_ms`, so it keeps ADR 096 and stays `Unknown`.
- A claim write that fails is `JiraError::Unclaimed`, and the run deletes the claim property, best effort (ADR 079). If that delete also fails, the property stays, and it carries `claimed_at_ms`, because the failed write sent the same body as every claim write. On the observed route the claim is proven not sent, so the next run dispatches it again without an inspection: it writes the claim again and files once. The leftover property is overwritten and never read. If an inspection does read it, the bound applies as to any other claim with no issue behind it. On the legacy route, the executor reads the destination before it applies and does not read the bound, so a leftover property wedges that filing until U8 deletes the route. This is argued from the code; no test drives a failed delete.
- The legacy route has no bound at all. A create answered 5xx there stays `Unknown` on every rerun, as ADR 096 says, and only an operator settles it (`docs/technical/RUNBOOKS.md`, "A filing claim that no run settles").

Measured, by the tests in Cites:

- With an injected clock and a bound of 5 seconds, a claim one millisecond younger than its bound stays `unknown` and dispatches nothing. Its suspension reads "…; the claim was taken at 1970-01-01T00:00:01Z, and its absence settles it as not sent from 1970-01-01T00:00:06Z". At the bound with nothing at the destination, the claim history is `applying`, `proven_not_sent`, `applying`, `committed`, with one dispatch. At the bound with the request at the destination, it settles `committed` by observation and dispatches nothing more (`an_unindexed_claim_settles_by_absence_only_once_its_bound_has_passed`).
- On the observed CVE route, a create answered 503 exits 10, and so does its rerun, which names when the claim becomes settleable. After the stub tracker's claim is aged by 25 hours, the rerun exits 0, the claim is `committed`, and one ticket is filed (`a_create_answered_503_settles_by_absence_only_once_its_claim_is_past_the_bound`). The tracker's stored time is aged in place of a sleep.
- A create whose answer was lost after the issue was made, aged by 25 hours, settles `committed` on the rerun, and the tracker holds one ticket (`a_claim_past_the_bound_whose_issue_exists_settles_as_filed_and_files_nothing`).
