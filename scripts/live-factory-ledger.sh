#!/usr/bin/env bash
case "$-" in
  *x*) echo "live-factory-ledger: CANNOT RUN: xtrace is on, and a trace would print the token; run the script without bash -x and without xtrace in SHELLOPTS" >&2; exit 2 ;;
esac
unset BASH_XTRACEFD
set -uo pipefail
LC_ALL=C

FACTORY="identities"
HOME_REPOSITORY="snowplow-incubator/snowplow-identities"
EXPORT_SOURCE="crates/fiddle-runtime/src/ledger/client.rs"
LEGACY_SCHEMA="fiddle.run.v0"
TOTAL=13

RUN_STARTED=0
SCAN_LIST=""
SCAN_REFUSED=0
discard() { [ -z "$SCAN_LIST" ] || rm -f "$SCAN_LIST"; }
cannot() {
  discard
  [ "$RUN_STARTED" -eq 1 ] && { echo "live-factory-ledger: FAIL: $*" >&2; exit 1; }
  echo "live-factory-ledger: CANNOT RUN: $*" >&2
  exit 2
}
fail() { echo "live-factory-ledger: FAIL: $*" >&2; exit 1; }
note() { echo "live-factory-ledger: $*"; }

case "$#:${1:-}" in
  0:) MODE=live ;;
  1:--check-prerequisites) MODE=check ;;
  *) cannot "the only argument is --check-prerequisites; with no argument the script runs the live lane. The argument is not repeated here" ;;
esac

ROOT="$(cd "$(dirname "$0")/.." && pwd)" || cannot "the repository root does not resolve"

PRESENT=0
COUNTED=0
MISSING=()

record() {
  local name=$1 verdict=$2 detail=$3
  COUNTED=$((COUNTED + 1))
  if [ "$verdict" = present ]; then
    PRESENT=$((PRESENT + 1))
  else
    MISSING+=("$name")
  fi
  note "prerequisite $name: $verdict: $detail"
}

on_path() {
  local tool=$1
  if command -v "$tool" >/dev/null 2>&1; then
    record "$tool" present "$(command -v "$tool")"
  else
    record "$tool" missing "not on the PATH"
  fi
}

TOML_VERDICT='
import json, sys, tomllib
path, factory, wanted, invocation = sys.argv[1:5]
def answer(verdict, detail, spool=None, fixture=None):
    print(json.dumps({"config": verdict, "detail": detail, "spool": spool, "fixture": fixture}))
    sys.exit(0)
def clean(text):
    return isinstance(text, str) and text != "" and all(32 <= ord(c) != 127 for c in text)
try:
    with open(path, "rb") as source:
        document = tomllib.load(source)
except Exception:
    answer("missing", "the document is not valid TOML, and its text is not repeated here")
if "factory" in document:
    answer("missing", "the document has a factory table or key, so fiddle runs the observed route, which this lane does not measure")
ledger = document.get("ledger")
if not isinstance(ledger, dict):
    answer("missing", "the document has no [ledger] table, so the run exports nothing")
if not isinstance(ledger.get("outcomes"), dict):
    answer("missing", "the document has no [ledger.outcomes] table, so every outcome is unexported")
wrong = [key for key in ("actor", "queue", "trigger", "spool") if key in ledger and not isinstance(ledger[key], str)]
if wrong:
    answer("missing", "[ledger] " + ", ".join(wrong) + " is not a string")
if "endpoint" in ledger:
    answer("missing", "[ledger] has an endpoint key in some form, so the run would not use FACTORY_LEDGER_URL")
if "token" in ledger:
    answer("missing", "[ledger] has a token key in some form, so the run would not use FACTORY_LEDGER_TOKEN")
if "spool" in ledger and not clean(ledger["spool"]):
    answer("missing", "[ledger] spool is empty or holds a control character, and it is not repeated here")
actor, queue, trigger = ledger.get("actor"), ledger.get("queue"), ledger.get("trigger")
if actor != factory:
    answer("missing", "[ledger] actor is " + json.dumps(actor) + ", not " + json.dumps(factory))
if trigger is not None and trigger != "manual":
    answer("missing", "[ledger] trigger is present and is not manual, and the declaration keeps manual")
if queue is None or queue == "":
    answer("missing", "[ledger] names no queue")
if wanted and queue != wanted:
    answer("missing", "[ledger] queue is " + json.dumps(queue) + ", and " + invocation + " runs on the queue " + wanted)
spool = ledger.get("spool")
workspace = document.get("workspace")
fixture = workspace.get("fixture") if isinstance(workspace, dict) else None
answer("present", "legacy route, [ledger] actor " + json.dumps(actor) + ", queue " + json.dumps(queue) + ", trigger " + (json.dumps(trigger) if trigger is not None else "manual by default"),
       json.dumps(spool) if "spool" in ledger else None,
       fixture if clean(fixture) else None)
'

check_fiddle() {
  if ! command -v fiddle >/dev/null 2>&1; then
    record fiddle missing "not on the PATH"
    return
  fi
  local version revision
  version=$(fiddle --version 2>/dev/null) || { record fiddle missing "fiddle --version did not answer"; return; }
  local form='^fiddle [^[:space:]]+ \(([0-9a-f]{40})\)$'
  revision=""
  [[ "$version" =~ $form ]] && revision=${BASH_REMATCH[1]}
  if [ -z "$revision" ]; then
    record fiddle missing "the answer of fiddle --version is not exactly one line of the form fiddle <version> (<40-digit revision>), so whether it holds the ledger export is unknown"
  elif ! command -v git >/dev/null 2>&1; then
    record fiddle missing "git is not on the PATH, so revision $revision cannot be read"
  elif ! git -C "$ROOT" cat-file -e "$revision^{commit}" 2>/dev/null; then
    record fiddle missing "revision $revision is not in this repository, so whether it holds the ledger export is unknown"
  elif ! git -C "$ROOT" cat-file -e "$revision:$EXPORT_SOURCE" 2>/dev/null; then
    record fiddle missing "revision $revision has no $EXPORT_SOURCE, so it holds no ledger export"
  else
    BUILD="$version"
    record fiddle present "$(command -v fiddle), revision $revision holds $EXPORT_SOURCE"
  fi
}

check_python() {
  if ! command -v python3 >/dev/null 2>&1; then
    record python3 missing "not on the PATH; the script reads the deployment document with tomllib"
  elif ! python3 -I -c 'import tomllib' >/dev/null 2>&1; then
    record python3 missing "$(command -v python3) has no tomllib; the script needs python 3.11 or later to read the deployment document"
  else
    record python3 present "$(command -v python3), with tomllib"
  fi
}

check_token() {
  if [ -n "${FACTORY_LEDGER_TOKEN:-}" ] && [ -n "${FACTORY_LEDGER_TOKEN//[[:space:]]/}" ]; then
    record FACTORY_LEDGER_TOKEN present "set"
  else
    record FACTORY_LEDGER_TOKEN missing "unset"
  fi
}

check_url() {
  local url=${FACTORY_LEDGER_URL:-}
  local rest authority host
  if [ -z "$url" ]; then
    record FACTORY_LEDGER_URL missing "unset"
    return
  fi
  rest=${url#*://}
  authority=${rest%%[/?#]*}
  case "$url" in
    *@*) record FACTORY_LEDGER_URL missing "holds an @, so it can name a user name or a password; a credential travels only as the bearer token, and the URL is not repeated here"; return ;;
  esac
  case "$url" in
    https://?*) ;;
    *) record FACTORY_LEDGER_URL missing "not https; the token travels over https only"; return ;;
  esac
  case "$url" in
    *[[:space:][:cntrl:]]*) record FACTORY_LEDGER_URL missing "holds a blank or a control character, and the URL is not repeated here"; return ;;
  esac
  case "$url" in
    *[{}]*) record FACTORY_LEDGER_URL missing "holds a { or a }, which curl can read as a URL pattern, and the URL is not repeated here"; return ;;
  esac
  local bracketed='^\[[0-9A-Fa-f.]*:[0-9A-Fa-f:.]*\](:[0-9]+)?$' outside=$url
  case "$authority" in
    "["*)
      [[ "$authority" =~ $bracketed ]] \
        || { record FACTORY_LEDGER_URL missing "names no host: a host in [ and ] holds only hexadecimal digits, : and ., with at least one :"; return; }
      outside="https://${rest#"$authority"}" ;;
    *)
      host=$authority
      [[ "$host" =~ ^(.*):[0-9]*$ ]] && host=${BASH_REMATCH[1]}
      [ -n "$host" ] || { record FACTORY_LEDGER_URL missing "names no host"; return; } ;;
  esac
  case "$outside" in
    *[][]*) record FACTORY_LEDGER_URL missing "holds a [ or a ] outside a bracketed host, which curl can read as a URL pattern, and the URL is not repeated here"; return ;;
  esac
  BASE_URL=${url%/}
  record FACTORY_LEDGER_URL present "$BASE_URL"
}

check_invocation() {
  local invocation=${FIDDLE_LEDGER_LIVE_INVOCATION:-}
  if [ -z "$invocation" ]; then
    record FIDDLE_LEDGER_LIVE_INVOCATION missing "unset"
    return
  fi
  if [[ "$invocation" =~ ^jira:[A-Z][A-Z0-9]*-[1-9][0-9]*$ ]]; then
    QUEUE_WANTED=toil
  elif [ "$invocation" = cve ]; then
    QUEUE_WANTED=cve
  elif [[ "$invocation" =~ ^pr:[A-Za-z0-9][A-Za-z0-9-]*/[A-Za-z0-9._-]+#[1-9][0-9]*$ ]]; then
    QUEUE_WANTED=steer
  else
    record FIDDLE_LEDGER_LIVE_INVOCATION missing "not jira:<KEY>, cve or pr:<owner>/<repo>#<number>, the three routes the $FACTORY declaration reads"
    return
  fi
  record FIDDLE_LEDGER_LIVE_INVOCATION present "$invocation, on the queue $QUEUE_WANTED"
}

check_config() {
  local config=${FIDDLE_LEDGER_CONFIG:-}
  local verdict
  if [ -z "$config" ]; then
    record FIDDLE_LEDGER_CONFIG missing "unset; name the deployment document the live run loads"
    return
  fi
  [ -f "$config" ] || { record FIDDLE_LEDGER_CONFIG missing "$config is not a file"; return; }
  command -v jq >/dev/null 2>&1 && python3 -I -c 'import tomllib' >/dev/null 2>&1 \
    || { record FIDDLE_LEDGER_CONFIG missing "jq or python3 with tomllib is absent, so the document cannot be read"; return; }
  verdict=$(python3 -I -c "$TOML_VERDICT" "$config" "$FACTORY" "${QUEUE_WANTED:-}" "${FIDDLE_LEDGER_LIVE_INVOCATION:-}" 2>/dev/null) \
    && jq -e '.config == "present" or .config == "missing"' >/dev/null 2>&1 <<<"$verdict" \
    || { record FIDDLE_LEDGER_CONFIG missing "python3 could not read the document"; return; }
  if ! jq -e '.config == "present"' >/dev/null <<<"$verdict"; then
    record FIDDLE_LEDGER_CONFIG missing "$(jq -r .detail <<<"$verdict")"
    return
  fi
  CONFIG="$config"
  CONFIG_VERDICT="$verdict"
  CONFIG_QUEUE="${QUEUE_WANTED:-}"
  record FIDDLE_LEDGER_CONFIG present "$config: $(jq -r .detail <<<"$verdict")"
}

check_spool() {
  if [ -n "${CONFIG_VERDICT:-}" ] && jq -e '.spool != null' >/dev/null <<<"$CONFIG_VERDICT"; then
    record spool present "[ledger] spool $(jq -r .spool <<<"$CONFIG_VERDICT")"
  elif [ -n "${FACTORY_LEDGER_SPOOL:-}" ]; then
    record spool present "FACTORY_LEDGER_SPOOL $FACTORY_LEDGER_SPOOL"
  else
    record spool missing "neither [ledger] spool nor FACTORY_LEDGER_SPOOL names one, and fiddle has no default spool"
  fi
}

check_declaration() {
  local clone=${FIDDLE_LEDGER_DECLARATION:-}
  local top origins origin resolved branch tip name
  if [ -z "$clone" ]; then
    record declaration missing "FIDDLE_LEDGER_DECLARATION is unset; name a local clone of $HOME_REPOSITORY"
    return
  fi
  command -v git >/dev/null 2>&1 || { record declaration missing "git is not on the PATH, so the clone cannot be read"; return; }
  [ -d "$clone" ] || { record declaration missing "FIDDLE_LEDGER_DECLARATION is not a directory"; return; }
  top=$(git -C "$clone" rev-parse --show-toplevel 2>/dev/null) || { record declaration missing "FIDDLE_LEDGER_DECLARATION is not a git clone"; return; }
  origins=$(git -C "$clone" config -z --get-all remote.origin.url 2>/dev/null | tr -cd '\0' | wc -c | tr -d ' ')
  [ "$origins" = 1 ] || { record declaration missing "the clone names $origins origin URLs, not 1"; return; }
  IFS= read -r -d '' origin < <(git -C "$clone" config -z --get-all remote.origin.url 2>/dev/null)
  [ -n "$origin" ] || { record declaration missing "the origin URL of the clone is empty"; return; }
  case "$origin" in
    *[[:cntrl:]]*) record declaration missing "the origin URL of the clone holds a control character, and it is not repeated here"; return ;;
  esac
  resolved=$(git -C "$clone" remote get-url origin 2>/dev/null; printf x)
  [ "$resolved" = "$origin"$'\n'x ] || { record declaration missing "a url insteadOf rule rewrites the origin of the clone, so the remote git asks is not the one the clone names"; return; }
  case "$origin" in
    "https://github.com/$HOME_REPOSITORY"|"https://github.com/$HOME_REPOSITORY.git"|"git@github.com:$HOME_REPOSITORY"|"git@github.com:$HOME_REPOSITORY.git"|"ssh://git@github.com/$HOME_REPOSITORY"|"ssh://git@github.com/$HOME_REPOSITORY.git") ;;
    *) record declaration missing "the origin of the clone is not github.com/$HOME_REPOSITORY in the https, git@ or ssh:// form"; return ;;
  esac
  branch=$(git -C "$clone" symbolic-ref --quiet --short refs/remotes/origin/HEAD 2>/dev/null) \
    || { record declaration missing "origin/HEAD is not set in the clone, so its default branch is unknown; run git remote set-head origin --auto"; return; }
  tip=$(git -C "$clone" rev-parse --verify --quiet "$branch^{commit}") || { record declaration missing "$branch does not resolve in the clone"; return; }
  name=$(git -C "$clone" show "$branch:.factory/factory.yaml" 2>/dev/null | sed -n 's/^name:[[:space:]]*//p' | head -1)
  [ -n "$name" ] || { record declaration missing "$branch:.factory/factory.yaml is absent or names no factory, so no declaration is applied"; return; }
  [ "$name" = "$FACTORY" ] || { record declaration missing "$branch:.factory/factory.yaml names the factory $name, not $FACTORY"; return; }
  git -C "$clone" cat-file -e "$branch:.factory/agents/$FACTORY.yaml" 2>/dev/null \
    || { record declaration missing "$branch:.factory/agents/$FACTORY.yaml is absent, so the agent fiddle writes as is not declared"; return; }
  git -C "$clone" grep -q -F APPROVER-TO-BE-NAMED "$branch" -- .factory 2>/dev/null
  case $? in
    0) record declaration missing "$branch:.factory still holds APPROVER-TO-BE-NAMED, so the operator has not named the approver"; return ;;
    1) ;;
    *) record declaration missing "git grep could not read $branch:.factory, so whether it still holds APPROVER-TO-BE-NAMED is unknown"; return ;;
  esac
  DECLARATION_CLONE="$top"
  DECLARATION_BRANCH="$branch"
  DECLARATION_TIP="$tip"
  record declaration present "$branch:.factory names $FACTORY at $tip, as of the last fetch of the clone; the live lane checks the remote again"
}

on_path jq
on_path curl
on_path git
on_path grep
on_path find
check_fiddle
check_python
check_token
check_url
check_invocation
check_config
check_spool
check_declaration

[ "$COUNTED" -eq "$TOTAL" ] || cannot "the script counted $COUNTED prerequisites and expects $TOTAL"

note "route: legacy. The lane loads a document with no [factory] table, because it reads the legacy report fiddle.run.v0; an observed run also exports a ledger batch, and this lane does not measure it"
note "scope: the declaration line reads the clone at its last fetch. That the ledger holds a factory token for $FACTORY is checked only by the live lane, with GET /v1/whoami"

if [ "$PRESENT" -ne "$TOTAL" ]; then
  ABSENT_NAMES=$(printf '%s, ' "${MISSING[@]}")
  ABSENT_NAMES=${ABSENT_NAMES%, }
  note "$PRESENT of $TOTAL prerequisites present; missing: $ABSENT_NAMES"
  cannot "$((TOTAL - PRESENT)) of $TOTAL prerequisites are missing ($ABSENT_NAMES), so the lane does not start"
fi
note "$PRESENT of $TOTAL prerequisites present"
[ "$MODE" = check ] && exit 0

[[ "$FACTORY_LEDGER_TOKEN" =~ ^[!-~]+$ ]] && [[ "$FACTORY_LEDGER_TOKEN" != *[\"\\]* ]] \
  || cannot "the token cannot be sent as a bearer header"

umask 077
EVIDENCE=$(mktemp -d "${TMPDIR:-/tmp}/live-factory-ledger-XXXXXX") || cannot "no evidence directory can be made"
note "evidence $EVIDENCE"

SCAN_LIST=$(mktemp "${TMPDIR:-/tmp}/live-factory-ledger-list-XXXXXX") || cannot "no file list for the token scan can be made"

holds_token() {
  grep -qF -f <(printf '%s\n' "$FACTORY_LEDGER_TOKEN") "$1"
  case $? in
    0) return 0 ;;
    1) return 1 ;;
  esac
  SCAN_REFUSED=1
  cannot "grep could not read $1 for the token, so whether it holds the token is unknown"
}

leaks() {
  local file
  SCANNED=0
  LEAKED=0
  find "$EVIDENCE" -type f -print0 > "$SCAN_LIST" \
    || { SCAN_REFUSED=1; cannot "find could not list the files the script wrote, so whether one holds the token is unknown"; }
  while IFS= read -r -d '' file; do
    SCANNED=$((SCANNED + 1))
    if holds_token "$file"; then
      rm -f "$file"
      LEAKED=$((LEAKED + 1))
    fi
  done < "$SCAN_LIST"
  discard
}

sweep() {
  local status=$?
  [ -n "${EVIDENCE:-}" ] && [ -d "$EVIDENCE" ] && [ "$SCAN_REFUSED" -eq 0 ] || { discard; exit "$status"; }
  leaks
  [ "$LEAKED" -eq 0 ] && exit "$status"
  echo "live-factory-ledger: FAIL: $LEAKED of $SCANNED files the script wrote held the token and were deleted" >&2
  [ "$RUN_STARTED" -eq 1 ] && exit 1
  exit 2
}
trap sweep EXIT

scrubbed() {
  local file leaked=0
  for file in "$@"; do
    [ -f "$file" ] && holds_token "$file" && { rm -f "$file"; leaked=$((leaked + 1)); }
  done
  return "$leaked"
}

ledger() {
  local method=$1 route=$2 out=$3 body=${4:-}
  local -a data=()
  [ -n "$body" ] && data=(--header 'Content-Type: application/json' --data-binary "@$body")
  HTTP_STATUS=""
  printf 'header = "Authorization: Bearer %s"\n' "$FACTORY_LEDGER_TOKEN" \
    | curl -q --config - --globoff --silent --show-error --proto '=https' --max-redirs 0 --max-time 30 \
        --request "$method" --header 'Accept: application/json' ${data[@]+"${data[@]}"} \
        --output "$out" --write-out '%{http_code}' "$BASE_URL/$route" > "$out.status" 2> "$out.curl"
  local rc=$?
  scrubbed "$out" "$out.curl" "$out.status" \
    || cannot "a file of the request $method /$route held the token; each file of that request that held it was deleted"
  IFS= read -r -d '' HTTP_STATUS < "$out.status" 2>/dev/null
  return "$rc"
}

REMOTE_TIP=$(git -C "$DECLARATION_CLONE" ls-remote origin "refs/heads/${DECLARATION_BRANCH#origin/}" 2>/dev/null | cut -f1)
[ -n "$REMOTE_TIP" ] || cannot "the origin of the declaration clone did not answer for ${DECLARATION_BRANCH#origin/}"
[[ "$REMOTE_TIP" =~ ^[0-9a-f]{40}$ ]] || cannot "the origin of the declaration clone answered more than one commit for ${DECLARATION_BRANCH#origin/}"
[ "$REMOTE_TIP" = "$DECLARATION_TIP" ] || cannot "the clone holds $DECLARATION_TIP and the remote holds $REMOTE_TIP; fetch the clone and check again"

ledger GET v1/whoami "$EVIDENCE/whoami.json" || cannot "the ledger did not answer GET /v1/whoami ($(head -c 300 "$EVIDENCE/whoami.json.curl" 2>/dev/null))"
[ "$HTTP_STATUS" = 200 ] || cannot "GET /v1/whoami answered HTTP $HTTP_STATUS"
jq -e '.kind == "factory"' "$EVIDENCE/whoami.json" >/dev/null 2>&1 \
  || cannot "GET /v1/whoami answered a token of kind $(jq -c '.kind' "$EVIDENCE/whoami.json" 2>/dev/null); the lane writes only with a factory token"
jq -e --arg factory "$FACTORY" '.subject == $factory' "$EVIDENCE/whoami.json" >/dev/null 2>&1 \
  || cannot "GET /v1/whoami answered the factory $(jq -c '.subject' "$EVIDENCE/whoami.json" 2>/dev/null), not $FACTORY"
note "whoami: kind factory, subject $FACTORY"

fiddle --config "$CONFIG" config check --json > "$EVIDENCE/config-check.json" 2> "$EVIDENCE/config-check.stderr"
RC=$?
[ "$RC" -eq 0 ] || cannot "fiddle config check exited $RC; read $EVIDENCE/config-check.stderr"
jq -e --arg factory "$FACTORY" --arg queue "$CONFIG_QUEUE" \
  '(.factory == null) and .ledger.identity.factory == $factory and .ledger.actor == $factory and .ledger.queue == $queue' \
  "$EVIDENCE/config-check.json" >/dev/null \
  || cannot "fiddle config check does not report the legacy route, the factory $FACTORY, the actor $FACTORY and the queue $CONFIG_QUEUE"

FIXTURE=$(jq -r '.fixture // empty' <<<"$CONFIG_VERDICT")
FIXTURE_REVISION=unknown
[ -n "$FIXTURE" ] && FIXTURE_REVISION=$(git -C "$FIXTURE" rev-parse HEAD 2>/dev/null || echo unknown)

STARTED=$(date -u +%s)
STARTED_AT=$(date -u +%Y-%m-%dT%H:%M:%SZ)
RUN_STARTED=1
fiddle --config "$CONFIG" run "$FIDDLE_LEDGER_LIVE_INVOCATION" --json > "$EVIDENCE/run.json" 2> "$EVIDENCE/run.stderr"
RUN_EXIT=$?
FINISHED=$(date -u +%s)
note "fiddle run $FIDDLE_LEDGER_LIVE_INVOCATION exited $RUN_EXIT after $((FINISHED - STARTED)) s"
scrubbed "$EVIDENCE/run.json" \
  || fail "the run report held the token; it was deleted, and no field of it is printed"

jq -e --arg schema "$LEGACY_SCHEMA" '.schema == $schema and (.export | type) == "object"' "$EVIDENCE/run.json" >/dev/null 2>&1 \
  || fail "the run printed no $LEGACY_SCHEMA report with an export; read $EVIDENCE/run.stderr"
jq -e '.export.status == "delivered"' "$EVIDENCE/run.json" >/dev/null \
  || fail "the export is $(jq -c '.export.status' "$EVIDENCE/run.json"), not delivered: $(jq -c '{refusal: .export.refusal, http_status: .export.http_status, reason: .export.reason, diagnostics: .export.diagnostics}' "$EVIDENCE/run.json")"
jq -e '.activation.run_id | type == "string" and test("\\A[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\\z")' "$EVIDENCE/run.json" >/dev/null \
  || fail "the run report has no activation.run_id in the UUID form"
RUN_ID=$(jq -r '.activation.run_id' "$EVIDENCE/run.json")
WRITTEN=$(jq -c '.export.records' "$EVIDENCE/run.json")
SENT=$(jq '.export.records | length' "$EVIDENCE/run.json")
[ "$SENT" -gt 0 ] || fail "the export delivered no record id"

ledger GET "v1/records?run_id=$RUN_ID&limit=1000" "$EVIDENCE/records.json" || fail "the ledger did not answer GET /v1/records for run $RUN_ID"
[ "$HTTP_STATUS" = 200 ] || fail "GET /v1/records answered HTTP $HTTP_STATUS"
READ=$(jq '.records | length' "$EVIDENCE/records.json" 2>/dev/null) || fail "GET /v1/records answered no records array"
[ "$READ" -lt 1000 ] || fail "GET /v1/records filled its limit of 1000, so the read may be incomplete"
ABSENT=$(jq -c --argjson want "$WRITTEN" '$want - [.records[].id]' "$EVIDENCE/records.json")
[ "$ABSENT" = "[]" ] || fail "the ledger holds $((SENT - $(jq 'length' <<<"$ABSENT"))) of $SENT records the export named; absent: $ABSENT"
FOREIGN=$(jq --arg factory "$FACTORY" --argjson want "$WRITTEN" '[.records[] | select(.id | IN($want[])) | select(.written_by != $factory)] | length' "$EVIDENCE/records.json")
[ "$FOREIGN" -eq 0 ] || fail "$FOREIGN of $SENT records were written by another subject than $FACTORY"
note "records: $SENT of $SENT written ids read back for run $RUN_ID, each written by $FACTORY"

jq --argjson want "$WRITTEN" '{records: [.records[] | select(.id | IN($want[])) | del(.seq, .recorded_at, .written_by, .factory)]}' \
  "$EVIDENCE/records.json" > "$EVIDENCE/replay.json"
ledger POST v1/records "$EVIDENCE/replay-answer.json" "$EVIDENCE/replay.json" || fail "the ledger did not answer the replay"
[ "$HTTP_STATUS" = 200 ] || fail "the replay answered HTTP $HTTP_STATUS: $(head -c 300 "$EVIDENCE/replay-answer.json")"
jq -e --argjson sent "$SENT" '.accepted == 0 and .duplicates == $sent' "$EVIDENCE/replay-answer.json" >/dev/null \
  || fail "the replay of $SENT records answered $(jq -c '{accepted, duplicates}' "$EVIDENCE/replay-answer.json"), not 0 accepted and $SENT duplicates"
ACCEPTED=0
DUPLICATES=$SENT
note "replay of the read-back form: 0 accepted, $DUPLICATES of $SENT duplicates"

jq -n \
  --slurpfile run "$EVIDENCE/run.json" \
  --arg invocation "$FIDDLE_LEDGER_LIVE_INVOCATION" \
  --arg factory "$FACTORY" \
  --arg queue "$CONFIG_QUEUE" \
  --arg build "$BUILD" \
  --arg fixture "${FIXTURE:-unknown}" \
  --arg fixture_revision "$FIXTURE_REVISION" \
  --arg declaration "$DECLARATION_BRANCH at $DECLARATION_TIP" \
  --arg started_at "$STARTED_AT" \
  --argjson wall_seconds "$((FINISHED - STARTED))" \
  --argjson run_exit "$RUN_EXIT" \
  --argjson read "$SENT" \
  --argjson accepted "$ACCEPTED" \
  --argjson duplicates "$DUPLICATES" '
  $run[0] as $r
  | ($r.activation.usage // []) as $usage
  | {
      provenance: {
        invocation: $invocation, factory: $factory, actor: $factory, queue: $queue,
        build: $build, models: [$usage[].model], fixture: $fixture,
        fixture_revision: $fixture_revision, declaration: $declaration,
        run_id: $r.activation.run_id, attempt_id: $r.activation.attempt_id,
        report: ($r.report // "unknown"), started_at: $started_at
      },
      outcome: {
        exit: $run_exit, domain: $r.outcome, class: $r.activation.outcome.class,
        ledger: ($r.export.ledger_outcome // "unknown"), milestone: "unknown"
      },
      usage: {
        wall_seconds: $wall_seconds,
        calls: ([$usage[].calls] | add // 0),
        unreported_calls: ([$usage[].unreported_calls] | add // 0),
        input_tokens: ([$usage[].input_tokens] | add // 0),
        cache_read_tokens: ([$usage[].cache_read_tokens] | add // 0),
        cache_write_tokens: ([$usage[].cache_write_tokens] | add // 0),
        output_tokens: ([$usage[].output_tokens] | add // 0),
        per_model: $usage,
        estimated_usd: ($r.activation.estimated_cost // "unknown"),
        reported_usd: (if ($usage | length) > 0 and all($usage[]; .reported_cost == "complete")
                       then ([$usage[].reported_usd] | add) else "unknown" end),
        retries: "unknown",
        sensor_seconds: "unknown"
      },
      ledger: {
        status: $r.export.status, records: $read, read_back: $read,
        replay: {
          form: "read-back",
          accepted: $accepted, duplicates: $duplicates,
          proves: "the ledger holds each record that GET /v1/records returned for the run under its id, and takes that content again as a duplicate",
          does_not_prove: "that the batch fiddle sent, byte for byte, replays as a duplicate; the replay sends the content the ledger returned"
        }
      }
    }' > "$EVIDENCE/baseline.json" || fail "the baseline report could not be written"
leaks
[ "$LEAKED" -eq 0 ] || fail "$LEAKED of $SCANNED files the script wrote held the token and were deleted"

note "PASS: baseline written to $EVIDENCE/baseline.json (run $RUN_ID, $SENT of $SENT records read back, read-back replay 0 accepted and $DUPLICATES of $SENT duplicates)"
