#!/usr/bin/env bash
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SCRIPT="$ROOT/scripts/compare-factory-profiles.sh"
FIXTURE="$ROOT/tests/fixtures/factory/profile-pilot.json"
CORPUS="$ROOT/tests/fixtures/factory/profile-pilot-corpus.json"
CVE="$ROOT/tests/fixtures/factory/cve-pilot.json"
CVE_CORPUS="$ROOT/tests/fixtures/factory/cve-pilot-corpus.json"
FAILED=0
CHECKED=0
EXPECTED=39

fail() { echo "factory-profile-pilot: FAIL: $*" >&2; FAILED=$((FAILED + 1)); }

DIR=$(mktemp -d "${TMPDIR:-/tmp}/factory-profile-pilot-XXXXXX") || exit 2
trap 'rm -rf "$DIR"' EXIT

[ -f "$FIXTURE" ] || { echo "factory-profile-pilot: CANNOT RUN (no manifest at $FIXTURE)" >&2; exit 2; }
[ -f "$CVE" ] && [ -f "$CVE_CORPUS" ] || { echo "factory-profile-pilot: CANNOT RUN (no CVE pilot manifest or corpus file)" >&2; exit 2; }
[ -f "$CORPUS" ] || { echo "factory-profile-pilot: CANNOT RUN (no corpus file at $CORPUS)" >&2; exit 2; }
command -v jq >/dev/null 2>&1 || { echo "factory-profile-pilot: CANNOT RUN (jq is not on PATH)" >&2; exit 2; }

CANARY="$DIR/paid-calls"
SHIMS="$DIR/shims"
mkdir -p "$SHIMS"
HANDOFF="$DIR/handoff"
printf '#!/bin/sh\necho "$*" >> "%s"\nexit 0\n' "$HANDOFF" > "$SHIMS/fiddle"
chmod +x "$SHIMS/fiddle"
for TOOL in curl wget claude codex; do
  printf '#!/bin/sh\necho "%s $*" >> "%s"\nexit 0\n' "$TOOL" "$CANARY" > "$SHIMS/$TOOL"
  chmod +x "$SHIMS/$TOOL"
done

CALLS=$(jq -r '.budget.max_calls' "$FIXTURE")
TOKENS=$(jq -r '.budget.max_processed_tokens' "$FIXTURE")
MONEY=$(jq -r '.budget.max_cost_micros' "$FIXTURE")

expect() {
  CHECKED=$((CHECKED + 1))
  local what="$1" code="$2" words="$3"; shift 3
  local out rc
  out=$(env -u FIDDLE_PILOT_MAX_CALLS -u FIDDLE_PILOT_MAX_TOKENS -u FIDDLE_PILOT_MAX_COST_MICROS \
    PATH="$SHIMS:$PATH" "$@" 2>&1); rc=$?
  [ "$rc" -eq "$code" ] || fail "$what: exited $rc, expected $code: $out"
  case "$out" in *"$words"*) ;; *) fail "$what: expected '$words' in: $out" ;; esac
}

world() {
  local name="$1" manifest_filter="$2" corpus_filter="$3"
  mkdir -p "$DIR/$name"
  jq "$manifest_filter" "$FIXTURE" > "$DIR/$name/profile-pilot.json" \
    || { echo "factory-profile-pilot: CANNOT RUN (jq could not build the $name manifest)" >&2; exit 2; }
  jq "$corpus_filter" "$CORPUS" > "$DIR/$name/profile-pilot-corpus.json" \
    || { echo "factory-profile-pilot: CANNOT RUN (jq could not build the $name corpus)" >&2; exit 2; }
  echo "$DIR/$name/profile-pilot.json"
}

cve_world() {
  local name="$1" manifest_filter="$2"
  mkdir -p "$DIR/$name"
  jq "$manifest_filter" "$CVE" > "$DIR/$name/cve-pilot.json" \
    || { echo "factory-profile-pilot: CANNOT RUN (jq could not build the $name manifest)" >&2; exit 2; }
  cp "$CVE_CORPUS" "$DIR/$name/" || { echo "factory-profile-pilot: CANNOT RUN (could not copy the CVE corpus)" >&2; exit 2; }
  echo "$DIR/$name/cve-pilot.json"
}

PIN='{"source": ("a" * 64), "case": ("b" * 64), "acceptance": ("c" * 64)}'
OTHER='{"source": ("a" * 64), "case": ("d" * 64), "acceptance": ("c" * 64)}'
PROVENANCE='{"repository": "fixture", "tree": "base", "revision": ("e" * 40), "input": "case.json", "oracle": "fiddle/acceptance"}'
ALL_PINNED_CORPUS=".cases |= map(.corpus = $PIN | .provenance = $PROVENANCE | del(.gap))"
ALL_PINNED_MANIFEST=".cases |= map(.corpus = $PIN) | .prices.cache_write_micros_per_million = 2500000"
PRICED='.prices.cache_write_micros_per_million = 2500000'

expect "the shipped manifest checks offline and plans 4 x 6 x 2 trials" 0 "= 48 planned trials" \
  bash "$SCRIPT" --check-manifest "$FIXTURE"
expect "the offline check launches no paid trial" 0 "PAID TRIALS LAUNCHED: 0" \
  bash "$SCRIPT" --check-manifest "$FIXTURE"
expect "the offline check names the corpus denominator" 0 "CORPUS: pinned for 0 of 6 cases" \
  bash "$SCRIPT" --check-manifest "$FIXTURE"
expect "the offline check names the trial ceiling" 0 "TRIAL BUDGET: 50000000 of a 50000000-micro ceiling" \
  bash "$SCRIPT" --check-manifest "$FIXTURE"
expect "the offline check names the unverified cache-write price" 0 "cache_write unverified" \
  bash "$SCRIPT" --check-manifest "$FIXTURE"
expect "an unknown mode is refused" 2 "CANNOT RUN" \
  bash "$SCRIPT" --launch "$FIXTURE"

expect "the paid path without any operator budget is refused" 2 "FIDDLE_PILOT_MAX_CALLS is not set" \
  bash "$SCRIPT" --manifest "$FIXTURE"
expect "the paid path without the operator money budget is refused" 2 "FIDDLE_PILOT_MAX_COST_MICROS is not set" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" bash "$SCRIPT" --manifest "$FIXTURE"
expect "an operator budget that is not a number is refused" 2 "FIDDLE_PILOT_MAX_COST_MICROS is not a positive whole number" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="90 dollars" bash "$SCRIPT" --manifest "$FIXTURE"
expect "an operator money budget above the manifest total is refused" 2 "max_cost_micros: the operator approves $((MONEY + 1)), above the manifest total $MONEY" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$((MONEY + 1))" bash "$SCRIPT" --manifest "$FIXTURE"
expect "an operator money budget below the manifest total is refused" 2 "max_cost_micros: the operator approves $((MONEY - 1)), below the manifest total $MONEY" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$((MONEY - 1))" bash "$SCRIPT" --manifest "$FIXTURE"
expect "an operator call budget above the manifest total is refused" 2 "max_calls: the operator approves $((CALLS + 1)), above the manifest total $CALLS" \
  env FIDDLE_PILOT_MAX_CALLS="$((CALLS + 1))" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" bash "$SCRIPT" --manifest "$FIXTURE"
expect "an operator token budget above the manifest total is refused" 2 "max_processed_tokens: the operator approves $((TOKENS + 1)), above the manifest total $TOKENS" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$((TOKENS + 1))" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" bash "$SCRIPT" --manifest "$FIXTURE"

expect "a trial budget over \$50 is refused offline" 2 "trial_budget.max_cost_micros is 50000001, above the 50000000-micro trial ceiling" \
  bash "$SCRIPT" --check-manifest "$(world over-fifty '.trial_budget.max_cost_micros = 50000001' '.')"
expect "a trial budget over \$50 is refused before a paid call" 2 "above the 50000000-micro trial ceiling" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" bash "$SCRIPT" --manifest "$DIR/over-fifty/profile-pilot.json"
expect "the twin: a trial budget of exactly \$50 passes the offline check" 0 "TRIAL BUDGET: 50000000 of a 50000000-micro ceiling" \
  bash "$SCRIPT" --check-manifest "$(world fifty '.trial_budget.max_cost_micros = 50000000' '.')"
expect "a trial budget above the pilot total is refused" 2 "trial_budget.max_cost_micros is 50000000, above the pilot total 40000000" \
  bash "$SCRIPT" --check-manifest "$(world above-total '.budget.max_cost_micros = 40000000' '.')"

expect "a manifest pin that the corpus file records as a gap is refused" 2 "the corpus of case toil does not match" \
  bash "$SCRIPT" --check-manifest "$(world pin-on-gap ".cases[0].corpus = $PIN" '.')"
expect "a manifest pin that differs from the corpus file pin is refused before a paid call" 2 "the corpus of case toil does not match" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" bash "$SCRIPT" --manifest \
  "$(world pin-differs ".cases[0].corpus = $OTHER | $PRICED" ".cases[0].corpus = $PIN | .cases[0].provenance = $PROVENANCE | del(.cases[0].gap)")"
expect "the twin: a manifest pin equal to the corpus file pin is counted" 0 "CORPUS: pinned for 1 of 6 cases" \
  bash "$SCRIPT" --check-manifest \
  "$(world pin-matches ".cases[0].corpus = $PIN" ".cases[0].corpus = $PIN | .cases[0].provenance = $PROVENANCE | del(.cases[0].gap)")"
expect "a corpus pin without provenance is refused" 2 "the corpus file pins case toil without provenance" \
  bash "$SCRIPT" --check-manifest \
  "$(world no-provenance ".cases[0].corpus = $PIN" ".cases[0].corpus = $PIN | del(.cases[0].gap)")"

expect "the shipped manifest with the approved budget stops at the unverified cache-write price" 2 "cache_write_micros_per_million is unverified" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" bash "$SCRIPT" --manifest "$FIXTURE"
expect "a priced manifest with no pinned corpus is refused with its denominator" 2 "corpus pinned for 0 of 6 cases" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" bash "$SCRIPT" --manifest "$(world priced "$PRICED" '.')"
expect "an expired pilot budget is refused" 2 "the pilot budget expired at" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" bash "$SCRIPT" --manifest "$(world expired "$PRICED | .budget.expires_at_unix_ms = 1000" '.')"
expect "a fully prepared manifest without a fiddle document is refused" 2 "FIDDLE_PILOT_CONFIG is not set" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" bash "$SCRIPT" --manifest "$(world prepared "$ALL_PINNED_MANIFEST" "$ALL_PINNED_CORPUS")"
expect "every refusal of the paid path still reports zero launched trials" 2 "PAID TRIALS LAUNCHED: 0" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" bash "$SCRIPT" --manifest "$DIR/prepared/profile-pilot.json"

CVE_TOKENS=$(jq -r '.budget.max_processed_tokens' "$CVE")
expect "the CVE pilot checks offline and plans 4 x 2 x 2 trials" 0 "= 16 planned trials" \
  bash "$SCRIPT" --check-manifest "$CVE"
expect "the CVE pilot pins both of its cases" 0 "CORPUS: pinned for 2 of 2 cases" \
  bash "$SCRIPT" --check-manifest "$CVE"
expect "a reduced pilot that drops an omission is refused" 2 "declares no toil case and does not declare it omitted" \
  bash "$SCRIPT" --check-manifest "$(cve_world drop-omission '.omitted |= map(select(.kind != "toil"))')"
expect "a kind both declared and omitted is refused" 2 "declares a cve_repair case and also declares that kind omitted" \
  bash "$SCRIPT" --check-manifest "$(cve_world declared-omitted '.omitted += [{"kind": "cve_repair", "reason": "both"}]')"
expect "an omission without a reason is refused" 2 "omitted[0].reason is not a non-empty string" \
  bash "$SCRIPT" --check-manifest "$(cve_world no-reason '.omitted[0].reason = ""')"
expect "the CVE pilot refuses the old token total" 2 "max_processed_tokens: the operator approves 450000000, below the manifest total $CVE_TOKENS" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS=450000000 FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" bash "$SCRIPT" --manifest "$CVE"
DOCUMENT="$DIR/fiddle.toml"
: > "$DOCUMENT"
EVIDENCE="$DIR/evidence"
mkdir -p "$EVIDENCE"
expect "the approved CVE pilot without an evidence directory is refused" 2 "FIDDLE_PILOT_EVIDENCE is not set" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$CVE_TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" \
  FIDDLE_PILOT_CONFIG="$DOCUMENT" bash "$SCRIPT" --manifest "$CVE"
mkdir -p "$DIR/used"
: > "$DIR/used/left-over"
expect "an evidence directory that is not empty is refused" 2 "FIDDLE_PILOT_EVIDENCE is not an empty directory" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$CVE_TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" \
  FIDDLE_PILOT_CONFIG="$DOCUMENT" FIDDLE_PILOT_EVIDENCE="$DIR/used" bash "$SCRIPT" --manifest "$CVE"
[ ! -e "$HANDOFF" ] || fail "a refused run handed off to fiddle: $(cat "$HANDOFF")"
expect "the approved CVE pilot hands its 16 trials to fiddle pilot" 0 "HANDING OFF: 16 planned trials" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$CVE_TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" \
  FIDDLE_PILOT_CONFIG="$DOCUMENT" FIDDLE_PILOT_EVIDENCE="$EVIDENCE" bash "$SCRIPT" --manifest "$CVE"
CHECKED=$((CHECKED + 1))
[ "$(cat "$HANDOFF" 2>/dev/null)" = "--config $DOCUMENT pilot --manifest $CVE --evidence $EVIDENCE --root $ROOT" ] \
  || fail "the handoff is not the one fiddle pilot command: $(cat "$HANDOFF" 2>/dev/null)"
mkdir -p "$DIR/captured"
expect "a captured pilot hands off with --capture" 0 "CAPTURE: every model exchange" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$CVE_TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" \
  FIDDLE_PILOT_CONFIG="$DOCUMENT" FIDDLE_PILOT_EVIDENCE="$DIR/captured" FIDDLE_PILOT_CAPTURE=1 bash "$SCRIPT" --manifest "$CVE"
[ "$(tail -1 "$HANDOFF")" = "--config $DOCUMENT pilot --manifest $CVE --evidence $DIR/captured --root $ROOT --capture" ] \
  || fail "the captured handoff is not the fiddle pilot command with --capture: $(tail -1 "$HANDOFF")"
expect "a capture switch other than 1 is refused" 2 "FIDDLE_PILOT_CAPTURE is 'yes'" \
  env FIDDLE_PILOT_MAX_CALLS="$CALLS" FIDDLE_PILOT_MAX_TOKENS="$CVE_TOKENS" FIDDLE_PILOT_MAX_COST_MICROS="$MONEY" \
  FIDDLE_PILOT_CONFIG="$DOCUMENT" FIDDLE_PILOT_EVIDENCE="$EVIDENCE" FIDDLE_PILOT_CAPTURE=yes bash "$SCRIPT" --manifest "$CVE"

CHECKED=$((CHECKED + 1))
[ ! -e "$CANARY" ] || fail "a run invoked a paid-call tool: $(cat "$CANARY")"

[ "$CHECKED" -eq "$EXPECTED" ] || { echo "factory-profile-pilot: ran $CHECKED of $EXPECTED checks" >&2; exit 2; }
[ "$FAILED" -eq 0 ] || { echo "factory-profile-pilot: $FAILED failed assertions in $EXPECTED checks" >&2; exit 1; }
echo "factory-profile-pilot: $EXPECTED of $EXPECTED checks passed"
