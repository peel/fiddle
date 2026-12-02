#!/usr/bin/env bash
set -euo pipefail

REPO="${FIDDLE_EFFECTS_REPO:-peel/fiddle-effects-acceptance}"
URL="${FIDDLE_LIVE_RECORD_URL:-https://github.com/$REPO.git}"
HEADER_KEY="http.https://github.com/.extraHeader"
SETTLE="${FIDDLE_LIVE_RECORD_SETTLE:-60}"
TEST="a_record_round_trips_races_and_conflicts_on_github"
TARGET_WORKFLOW="fiddle-check.yml"
BASE="main"
ROUNDS=5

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
[[ "$REPO" =~ ^[A-Za-z0-9][A-Za-z0-9-]*/[A-Za-z0-9][A-Za-z0-9._-]*$ ]] \
  || refuse "FIDDLE_EFFECTS_REPO must be a bare owner/name, and this is not one: $REPO"
case "$URL" in
  "https://github.com/$REPO" | "https://github.com/$REPO.git") ;;
  /* | file://*) note "the record URL is a local path or file URL, for an offline run; run counts and the target checks read $REPO" ;;
  *) refuse "FIDDLE_LIVE_RECORD_URL must be https://github.com/$REPO or https://github.com/$REPO.git, spelled exactly, or a local path or file:// URL for an offline run" ;;
esac

ROOT=$(cd "$(dirname "$0")/.." && pwd)
TMP=$(mktemp -d "${TMPDIR:-/tmp}/fiddle-live-record-XXXXXX")
trap 'rm -rf "$TMP"' EXIT

ENCODED=$(printf 'x-access-token:%s' "$FIDDLE_GITHUB_TOKEN" | base64 | tr -d '\n')

redact() {
  local line
  while IFS= read -r line || [ -n "$line" ]; do
    line=${line//"$ENCODED"/[redacted]}
    line=${line//"$FIDDLE_GITHUB_TOKEN"/[redacted]}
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

export GH_CONFIG_DIR="$TMP/gh"
export GH_PROMPT_DISABLED=1
export NO_COLOR=1
unset GITHUB_TOKEN GH_TOKEN || true
mkdir -p "$GH_CONFIG_DIR"

ghapi() {
  GH_TOKEN="$FIDDLE_GITHUB_TOKEN" gh api "$@" 2>"$TMP/gh.err"
}

why() {
  redact <"$TMP/gh.err" | tail -n 3 | tr '\n' ' '
}

number() {
  case "$1" in
    '' | *[!0-9]*) return 1 ;;
    *) return 0 ;;
  esac
}

note "target repository: $REPO"
facts=$(ghapi "repos/$REPO" --jq '"\(.visibility) \(.default_branch)"') \
  || refuse "$REPO cannot be read: $(why)"
read -r visibility default_branch <<<"$facts"
[ "$visibility" = public ] || refuse "$REPO is $visibility; this lane runs only against the public disposable effects repository"
[ "$default_branch" = "$BASE" ] || refuse "$REPO's default branch is $default_branch, not $BASE; this is not the effects repository"
ghapi "repos/$REPO/collaborators" >/dev/null \
  || refuse "$REPO is not in this credential's repository selection (/collaborators is not 200): $(why)"
if ghapi "repos/$REPO/actions/secrets" >/dev/null; then
  refuse "the credential can enumerate $REPO's secrets; it is scoped too broadly"
fi
ghapi "repos/$REPO/contents/.github/workflows/$TARGET_WORKFLOW" -H "Accept: application/vnd.github.raw" >/dev/null \
  || refuse "$REPO has no .github/workflows/$TARGET_WORKFLOW, so it is not the effects repository: $(why)"

BOM=$(printf '\357\273\277')

triggers_on_push_or_create() {
  sed -e "1s/^$BOM//" -e 's/#.*$//' | awk '
    { key = tolower($0) }
    key ~ /^["\047]?(on|true)["\047]?[[:space:]]*:/ { inon = 1; sub(/^[^:]*:/, ""); print; next }
    inon && /^[^[:space:]]/ { inon = 0 }
    inon { print }
  ' | grep -Eiq '(^|[^A-Za-z0-9_-])(push|create)([^A-Za-z0-9_-]|$)'
}

paths=$(ghapi "repos/$REPO/actions/workflows?per_page=100" --jq '.workflows | if type == "array" then .[].path else error("no workflows list") end') \
  || refuse "the workflows of $REPO cannot be listed: $(why)"
PUSH_WORKFLOWS=()
while IFS= read -r workflow; do
  [ -n "$workflow" ] || continue
  ghapi "repos/$REPO/contents/$workflow" -H "Accept: application/vnd.github.raw" >"$TMP/workflow.yml" \
    || refuse "the workflow $workflow of $REPO cannot be read: $(why)"
  if triggers_on_push_or_create <"$TMP/workflow.yml"; then
    PUSH_WORKFLOWS+=("$workflow")
  fi
done <<<"$paths"
WORKFLOW_COUNT=$(printf '%s\n' "$paths" | grep -c . || true)
if [ "${#PUSH_WORKFLOWS[@]}" -eq 0 ]; then
  MEASURE_RUNS=0
  note "none of the $WORKFLOW_COUNT workflows of $REPO triggers on push or create, so 'no workflow started' is not measurable there"
else
  MEASURE_RUNS=1
  note "workflows of $REPO that trigger on push or create: ${PUSH_WORKFLOWS[*]}"
fi

START=$(date -u +%Y-%m-%dT%H:%M:%SZ)
FILTER="created=%3E%3D$START"

MAX_PAGES=10

runs_since_start() {
  local select="$1" answer page=1 total=0
  printf '[]' >"$TMP/runs.json"
  while :; do
    answer=$(ghapi "repos/$REPO/actions/runs?per_page=100&page=$page&$FILTER") \
      || refuse "the workflow runs of $REPO since $START cannot be read: $(why)"
    printf '%s' "$answer" | jq -e '(.workflow_runs | type == "array") and (.total_count | type == "number")' >/dev/null 2>&1 \
      || refuse "the workflow runs of $REPO since $START are not a list of runs"
    total=$(printf '%s' "$answer" | jq .total_count)
    printf '%s' "$answer" | jq --slurpfile seen "$TMP/runs.json" '$seen[0] + .workflow_runs' >"$TMP/runs.next"
    mv "$TMP/runs.next" "$TMP/runs.json"
    counted=$(jq length "$TMP/runs.json")
    [ "$counted" -lt "$total" ] || break
    [ "$(printf '%s' "$answer" | jq '.workflow_runs | length')" -gt 0 ] \
      || refuse "the workflow runs of $REPO since $START list $counted runs and total_count says $total"
    page=$((page + 1))
    [ "$page" -le "$MAX_PAGES" ] \
      || refuse "$REPO has $total workflow runs since $START, more than $MAX_PAGES pages of 100"
  done
  jq "[.[] | select($select)] | length" "$TMP/runs.json"
}

if [ "$MEASURE_RUNS" = 1 ]; then
  ALL_BEFORE=$(runs_since_start true)
  number "$ALL_BEFORE" || refuse "the run count of $REPO since $START is not a number"
fi

note "cloning $URL with full history into a temporary directory" | redact
authed_git clone -q "$URL" "$TMP/records" 2>&1 | redact >&2 \
  || refuse "the clone of $URL failed"
[ -d "$TMP/records/.git" ] || refuse "the clone of $URL made no repository"
[ "$(git -C "$TMP/records" rev-parse --is-shallow-repository)" = false ] \
  || refuse "the clone of $URL is shallow"

note "building the live test without the token in the environment"
(
  cd "$ROOT"
  env -u FIDDLE_GITHUB_TOKEN -u GH_TOKEN \
    cargo test -p fiddle-runtime --test live_record_store --no-run --message-format=json
) >"$TMP/build.json" 2>"$TMP/build.err" \
  || { tail -n 20 "$TMP/build.err" | redact >&2; refuse "the live test does not build"; }
BINARY=$(jq -r 'select(.reason == "compiler-artifact" and .target.name == "live_record_store" and .profile.test == true) | .executable // empty' "$TMP/build.json" | tail -n 1)
[ -n "$BINARY" ] && [ -x "$BINARY" ] || refuse "the build named no live_record_store test binary"

RUN="${GITHUB_RUN_ID:-local}-$(date +%s)"
note "running $TEST for run $RUN"
set +e
(
  cd "$ROOT/crates/fiddle-runtime"
  FIDDLE_LIVE_RECORD_REPOSITORY="$TMP/records" \
    FIDDLE_LIVE_RECORD_REMOTE="$URL" \
    FIDDLE_LIVE_RECORD_RUN="$RUN" \
    "$BINARY" --ignored --exact "$TEST" --nocapture
) >"$TMP/test.log" 2>&1
TESTED=$?
set -e

SUMMARY=$(sed -n 's/^LIVE RECORD STORE: //p' "$TMP/test.log" | tail -n 1)
if [ -z "$SUMMARY" ] || ! printf '%s' "$SUMMARY" | jq -e . >/dev/null 2>&1; then
  redact <"$TMP/test.log" | tail -n 40 >&2
  refuse "the live test printed no summary (exit $TESTED), so no check could run"
fi

FAILED=()
MEASURED=0
HELD=0
held() { MEASURED=$((MEASURED + 1)); HELD=$((HELD + 1)); }
failed() { MEASURED=$((MEASURED + 1)); FAILED+=("$1"); }

if printf '%s' "$SUMMARY" | jq -e '.created == "stored" and .updated == "stored" and .stale_conflict == "conflict"' >/dev/null; then
  held
else
  failed "create, update and stale conflict: $(printf '%s' "$SUMMARY" | jq -r '[["created", "updated", "stale_conflict"][] as $step | "\($step) \(.[$step] // "not run")\(if .[$step + "_reason"] then " (" + .[$step + "_reason"] + ")" else "" end)"] | join("; ")' | redact)"
fi

if printf '%s' "$SUMMARY" | jq -e '.race == ["conflict","stored"] or .race == ["unavailable","unavailable"]' >/dev/null; then
  held
else
  failed "race outcome: $(printf '%s' "$SUMMARY" | jq -c '.race // "not run"')"
fi

if [ "$MEASURE_RUNS" = 1 ]; then
  note "waiting $SETTLE seconds for a workflow that the pushes might start"
  sleep "$SETTLE"
  STARTED=$(runs_since_start '.event == "push" or .event == "create"')
  ALL_AFTER=$(runs_since_start true)
  number "$STARTED" && number "$ALL_AFTER" || refuse "a run count of $REPO since $START is not a number"
  RUNS_TEXT="runs since $START ($FILTER) in $REPO: $ALL_BEFORE then $ALL_AFTER of any event, $STARTED push or create"
  if [ "$STARTED" = 0 ]; then
    held
  else
    failed "no workflow started ($RUNS_TEXT)"
  fi
else
  RUNS_TEXT="no workflow started: not measurable, no push or create workflow among the $WORKFLOW_COUNT workflows of $REPO"
fi

RECORD_REF=$(printf '%s' "$SUMMARY" | jq -r .record_ref)
WORK=${RECORD_REF##*/}
LISTED=$(authed_git -C "$TMP/records" ls-remote origin 'refs/fiddle/records/*' 2>"$TMP/git.err" | cut -f2) \
  || refuse "ls-remote of $URL failed: $(redact <"$TMP/git.err" | tail -n 2 | tr '\n' ' ')"
authed_git clone -q "$URL" "$TMP/plain" 2>&1 | redact >&2 || refuse "the plain clone of $URL failed"
FETCHED=$(git -C "$TMP/plain" for-each-ref --format='%(refname)')
if ! printf '%s\n' "$LISTED" | grep -qxF "$RECORD_REF"; then
  failed "the remote lists the record ref"
elif printf '%s\n' "$FETCHED" | grep -qE -- "^refs/fiddle/|$WORK\$"; then
  failed "a plain clone fetches no record ref"
else
  held
fi

NOT_MEASURED=$((1 - MEASURE_RUNS))
UNMEASURED_TEXT=""
[ "$NOT_MEASURED" = 0 ] || UNMEASURED_TEXT="; $NOT_MEASURED not measurable"
if [ "${#FAILED[@]}" -eq 0 ] && [ "$TESTED" -eq 0 ]; then
  echo "LIVE RECORD STORE: PASS, $HELD of $MEASURED measured checks$UNMEASURED_TEXT (run $RUN; $RUNS_TEXT)"
  STATUS=0
else
  if [ "$TESTED" -ne 0 ]; then
    echo "LIVE RECORD STORE: FAIL, the live test exited $TESTED; $HELD of $MEASURED measured checks held$UNMEASURED_TEXT (run $RUN; $RUNS_TEXT)"
  else
    echo "LIVE RECORD STORE: FAIL, $HELD of $MEASURED measured checks held$UNMEASURED_TEXT (run $RUN; $RUNS_TEXT)"
  fi
  for check in ${FAILED[@]+"${FAILED[@]}"}; do
    echo "  failed: $check"
  done
  STATUS=1
fi

REACHED=$(printf '%s' "$SUMMARY" | jq '[.push_races[] | select(.pushes) | select(all(.pushes[]; (.lines | length) > 0 and all(.lines[]; test("^[ +*]\t") or test("\\[remote rejected\\]")))) ] | length')
echo "LIVE RECORD REASONS:"
RAN=$(printf '%s' "$SUMMARY" | jq '[.push_races[] | select(.pushes)] | length')
echo "  push race: $REACHED of $RAN rounds reached GitHub ($RAN of $ROUNDS rounds ran; a round reached GitHub when each push was a server-side update or a [remote rejected])"
[ "$REACHED" != 0 ] || echo "  push race: GitHub lock spelling not observed"
BOTH=$(printf '%s' "$SUMMARY" | jq '[.push_races[] | select(.pushes) | select(all(.pushes[]; (.lines | length) > 0 and all(.lines[]; test("\\[remote rejected\\]")))) ] | length')
echo "  push race: both pushes rejected: $BOTH of $REACHED rounds that reached GitHub"
printf '%s' "$SUMMARY" | jq -r '
  (to_entries[] | select(.key | endswith("_reason")) | "  \(.key): \(.value)"),
  ((.race_reasons // [])[] | "  store race: \(.)"),
  (.push_races[] | select(.round == "base") | (.lines[] | "  base push: \(.)"), (.stderr[] | "  base push stderr: \(.)")),
  (.push_races[] | select(.pushes) | .round as $round | .pushes[]
    | (.lines[] | "  push race \($round): \(.)"),
      (.stderr[] | "  push race \($round) stderr: \(.)"))
' | redact
exit "$STATUS"
