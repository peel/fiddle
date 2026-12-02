# 098 — Records live in the target repository under refs/fiddle/records

Status: accepted
Cites: crates/fiddle-runtime/src/factory/git_record.rs, crates/fiddle-cli/src/factory.rs, scripts/live-record-store.sh, crates/fiddle-runtime/tests/factory_record_cas.rs, crates/fiddle-acceptance/tests/factory_record_credential.rs, RecordStore, record_git, credential_for, lost_a_lock, refuse_shallow, NO_CREDENTIAL_PATH, StoreError, a_record_lives_outside_the_branches_and_a_plain_clone_does_not_fetch_it, a_leftover_ref_lock_is_never_read_as_a_conflict, a_shallow_record_repository_is_refused_and_its_full_twin_is_stored, a_shallow_record_repository_is_refused_with_exit_2_and_names_its_remedy, every_network_call_of_the_store_offers_the_header_and_no_argv_or_error_holds_the_token, only_a_github_remote_of_the_github_repository_gets_the_token, only_a_networked_remote_without_a_token_is_told_it_has_no_credential, config_check_reaches_a_github_record_remote_with_the_github_token_and_prints_none_of_it, a_github_record_remote_of_another_repository_is_refused_before_git_runs, a_github_record_remote_without_a_github_table_is_refused_before_git_runs

## Context

fiddle-4izo, unit U1. ADR 096 kept each record as the branch `refs/heads/<record_prefix>/<work key>`, and the store gave git no token (`NO_CREDENTIAL_PATH`). So a record remote on github.com could not authenticate, and each record was a branch that a clone of the remote fetches.

## Decision

**A record is the ref `refs/fiddle/records/<record_prefix>/<work key>`. The store offers the `[github]` token only to the `[github]` repository on github.com.**

- `record_ref` in `RecordStore` names the record ref, and `reach` lists `refs/fiddle/records/<record_prefix>/*`. The local refs `refs/fiddle/observed` and `refs/fiddle/peeked` do not change.
- `record_git` in `crates/fiddle-cli/src/factory.rs` reads `[github]` only for a remote that starts with `https://github.com/`. `credential_for` compares the rest of the remote, without one `.git` suffix and without regard to case, with the `[github]` repository. When they are equal, the store uses the `[github]` git client and its token. The token goes to git only through `GitCli::offer_credential`, in the environment, as the `http.https://github.com/.extraHeader` header.
- Another repository on github.com is refused with `record_refused`, exit 2, before git runs. A github.com remote and a document with no `[github]` table is refused the same way.
- A local path, a `file://` remote and a remote on another host never read `[github]`, so an unset `[github]` token cannot refuse them. This is read off `record_git`; no test holds it.
- A push that the remote refuses for a lost ref lock, while the record ref still has the expected revision, is `StoreError::Unavailable`, `record_unavailable`, exit 11. `lost_a_lock` names the reasons. The store compares the remote head with the expected revision first, so a push that lost to another writer that moved the ref stays a conflict. When the other writer still holds the lock and has not moved the ref yet, the push reads as exit 11 once, and the next run reads the conflict.
- `refuse_shallow` refuses a shallow record repository at open with `StoreError::Shallow`, `record_refused`, exit 2. The message names `fetch-depth: 0`.
- `NO_CREDENTIAL_PATH` is added to a failed `ls-remote`, `fetch` or `push` of a networked remote only when the store offered that remote no token.

## Consequences

- The runner checks out the record repository with `persist-credentials: false` (ADR 046) and with `fetch-depth: 0`.
- ssh gets no agent, and an https remote on another host gets no token.
- fiddle keeps every record ref. A retention rule is necessary before the first production deployment (docs/BACKLOG.md).
- This supersedes the record ref and the credential sentence of ADR 096.

Measured offline, by the tests in Cites:

- The remote holds only the record ref and no branch, and a plain clone of the remote fetches no ref that names the work (`a_record_lives_outside_the_branches_and_a_plain_clone_does_not_fetch_it`).
- `a_leftover_ref_lock_is_never_read_as_a_conflict` holds the outcomes: a held lock on an existing or an absent ref is retryable, and a ref that another writer creates during the push is a conflict. It asserts outcomes, not git's text, and `lost_a_lock` accepts six spellings.
- Every network call of the store carries the header, no local call carries it, and no argument or error text holds the token (`every_network_call_of_the_store_offers_the_header_and_no_argv_or_error_holds_the_token`, `config_check_reaches_a_github_record_remote_with_the_github_token_and_prints_none_of_it`).

Measured by hand, not held by a test: on 2026-12-02, git 2.51.2 refused a push to a ref whose `.lock` file existed with `[remote rejected] (reference already exists)`, for an existing ref and for an absent ref, with and without `--force-with-lease`. It gave the same text when a `pre-receive` hook created the ref during the push.

Not measured:

- How GitHub answers a push to `refs/fiddle/records/*`: whether a workflow starts, whether a ruleset blocks it, and which reason it gives for a lost lock.
- Whether GitHub can refuse both of two concurrent pushes to one ref. The lock rule rests on this argument.

`scripts/live-record-store.sh` measures these points against GitHub and prints each race reason. It has not run yet.
