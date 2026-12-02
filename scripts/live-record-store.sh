#!/usr/bin/env bash
set -euo pipefail

REPO="${FIDDLE_EFFECTS_REPO:-peel/fiddle-effects-acceptance}"
URL="${FIDDLE_LIVE_RECORD_URL:-https://github.com/$REPO.git}"
HEADER_KEY="http.https://github.com/.extraHeader"
SETTLE="${FIDDLE_LIVE_RECORD_SETTLE:-60}"
TEST="a_record_round_trips_races_and_conflicts_on_github"
CHECKS=4

refuse() {
  echo "live-record-store: REFUSED: $*" >&2
  exit 2
}

note() { echo "live-record-store: $*"; }

[ -n "${FIDDLE_GITHUB_TOKEN:-}" ] || refuse "FIDDLE_GITHUB_TOKEN is unset or empty; it must be a token that can push to $REPO. This lane refuses rather than skips, because a skipped lane reads like a passing one."
for tool in gh git jq cargo base64; do
  command -v "$tool" >/dev/null 2>&1 || refuse "$tool must be on PATH"
done
case "$SETTLE" in
  '' | *[!0-9]*) refuse "FIDDLE_LIVE_RECORD_SETTLE is \"$SETTLE\", not a number of seconds" ;;
esac

ROOT=$(cd "$(dirname "$0")/.." && pwd)
TMP=$(mktemp -d "${TMPDIR:-/tmp}/fiddle-live-record-XXXXXX")
trap 'rm -rf "$TMP"' EXIT

ENCODED=$(printf 'x-access-token:%s' "$FIDDLE_GITHUB_TOKEN" | base64 | tr -d '\n')

redact() {
  local line
  while IFS= read -r line || [ -n "$line" ]; do
    line=${line//"$FIDDLE_GITHUB_TOKEN"/[redacted]}
    line=${line//"$ENCODED"/[redacted]}
    printf '%s\n' "$line"
  done
}

authed_git() {
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 \
    GIT_CONFIG_COUNT=2 \
    GIT_CONFIG_KEY_0="$HEADER_KEY" GIT_CONFIG_VALUE_0="" \
    GIT_CONFIG_KEY_1="$HEADER_KEY" GIT_CONFIG_VALUE_1="Authorization: Basic $ENCODED" \
    git "$@"
}

export GH_TOKEN="$FIDDLE_GITHUB_TOKEN"
export GH_CONFIG_DIR="$TMP/gh"
export GH_PROMPT_DISABLED=1
export NO_COLOR=1
unset GITHUB_TOKEN || true
mkdir -p "$GH_CONFIG_DIR"

START=$(date -u +%Y-%m-%dT%H:%M:%SZ)

runs_since_start() {
  gh api "repos/$REPO/actions/runs?per_page=100&created=%3E%3D$START" \
    --jq '[.workflow_runs[] | select(.event == "push" or .event == "create")] | length' 2>/dev/null
}

total_runs() {
  gh api "repos/$REPO/actions/runs?per_page=1" --jq .total_count 2>/dev/null
}

number() {
  case "$1" in
    '' | *[!0-9]*) return 1 ;;
    *) return 0 ;;
  esac
}

BEFORE=$(total_runs) || refuse "the workflow run count of $REPO cannot be read"
number "$BEFORE" || refuse "the workflow run count of $REPO is not a number"

note "cloning $URL with full history into a temporary directory"
authed_git clone -q "$URL" "$TMP/records" 2>&1 | redact >&2 \
  || refuse "the clone of $URL failed"
[ -d "$TMP/records/.git" ] || refuse "the clone of $URL made no repository"
[ "$(git -C "$TMP/records" rev-parse --is-shallow-repository)" = false ] \
  || refuse "the clone of $URL is shallow"

RUN="${GITHUB_RUN_ID:-local}-$(date +%s)"
note "running $TEST for run $RUN"
set +e
(
  cd "$ROOT"
  FIDDLE_LIVE_RECORD_REPOSITORY="$TMP/records" \
    FIDDLE_LIVE_RECORD_REMOTE="$URL" \
    FIDDLE_LIVE_RECORD_RUN="$RUN" \
    cargo test -p fiddle-runtime --test live_record_store -- \
    --ignored --exact "$TEST" --nocapture
) >"$TMP/test.log" 2>&1
TESTED=$?
set -e

SUMMARY=$(sed -n 's/^LIVE RECORD STORE: //p' "$TMP/test.log" | tail -n 1)
if [ -z "$SUMMARY" ] || ! printf '%s' "$SUMMARY" | jq -e . >/dev/null 2>&1; then
  redact <"$TMP/test.log" | tail -n 40 >&2
  refuse "the live test printed no summary (cargo exit $TESTED), so no check could run"
fi

FAILED=()

if printf '%s' "$SUMMARY" | jq -e '.created == "stored" and .updated == "stored" and .stale_conflict == "conflict"' >/dev/null; then
  :
else
  FAILED+=("create, update and stale conflict")
fi

if printf '%s' "$SUMMARY" | jq -e '.race == ["conflict","stored"] or .race == ["unavailable","unavailable"]' >/dev/null; then
  :
else
  FAILED+=("race outcome")
fi

note "waiting $SETTLE seconds for a workflow that the pushes might start"
sleep "$SETTLE"
STARTED=$(runs_since_start) || refuse "the workflow runs of $REPO since $START cannot be read"
number "$STARTED" || refuse "the workflow runs of $REPO since $START are not a number"
AFTER=$(total_runs) || refuse "the workflow run count of $REPO cannot be read again"
number "$AFTER" || refuse "the second workflow run count of $REPO is not a number"
if [ "$STARTED" != 0 ]; then
  FAILED+=("no workflow started ($STARTED push or create runs since $START; total $BEFORE then $AFTER)")
fi

RECORD_REF=$(printf '%s' "$SUMMARY" | jq -r .record_ref)
WORK=${RECORD_REF##*/}
LISTED=$(authed_git -C "$TMP/records" ls-remote origin 'refs/fiddle/records/*' 2>/dev/null | cut -f2) \
  || refuse "ls-remote of $URL failed"
authed_git clone -q "$URL" "$TMP/plain" 2>&1 | redact >&2 || refuse "the plain clone of $URL failed"
FETCHED=$(git -C "$TMP/plain" for-each-ref --format='%(refname)')
if ! printf '%s\n' "$LISTED" | grep -qxF "$RECORD_REF"; then
  FAILED+=("the remote lists the record ref")
elif printf '%s\n' "$FETCHED" | grep -qE -- "^refs/fiddle/|$WORK\$"; then
  FAILED+=("a plain clone fetches no record ref")
fi

PASSED=$((CHECKS - ${#FAILED[@]}))
if [ "${#FAILED[@]}" -eq 0 ] && [ "$TESTED" -eq 0 ]; then
  echo "LIVE RECORD STORE: PASS, $PASSED of $CHECKS checks (run $RUN, workflow runs $BEFORE then $AFTER, 0 started)"
  STATUS=0
else
  echo "LIVE RECORD STORE: FAIL, $PASSED of $CHECKS checks (cargo exit $TESTED)"
  for failed in "${FAILED[@]}"; do
    echo "  failed: $failed"
  done
  STATUS=1
fi

echo "LIVE RECORD REASONS:"
printf '%s' "$SUMMARY" | jq -r '
  (.race_reasons[] | "  store race: \(.)"),
  (.push_races[] | select(.pushes) | .round as $round | .pushes[]
    | (.lines[] | "  push race \($round): \(.)"),
      (.stderr[] | "  push race \($round) stderr: \(.)"))
' | redact
exit "$STATUS"
