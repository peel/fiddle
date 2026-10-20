#!/usr/bin/env bash
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/scripts/compare-factory-profiles.sh"
FIXTURE="$ROOT/tests/fixtures/factory/profile-pilot.json"
FAILED=0
CHECKED=0
EXPECTED=24

fail() { echo "test-compare-factory-profiles: FAIL: $*" >&2; FAILED=$((FAILED + 1)); }

expect() {
  CHECKED=$((CHECKED + 1))
  local what="$1" code="$2" words="$3"; shift 3
  local out rc
  out=$("$@" 2>&1); rc=$?
  [ "$rc" -eq "$code" ] || fail "$what: exited $rc, expected $code: $out"
  case "$out" in *"$words"*) ;; *) fail "$what: expected '$words' in: $out" ;; esac
}

DIR=$(mktemp -d "${TMPDIR:-/tmp}/compare-factory-profiles-XXXXXX") || exit 2
trap 'rm -rf "$DIR"' EXIT

mutated() {
  local name="$1" filter="$2"
  jq "$filter" "$FIXTURE" > "$DIR/$name.json" || { echo "test-compare-factory-profiles: jq could not build $name" >&2; exit 2; }
  echo "$DIR/$name.json"
}

expect "the shipped pilot plans 4 x 6 x 2 trials" 0 "= 48 planned trials" bash "$SCRIPT" "$FIXTURE"
expect "the shipped pilot pins no corpus yet" 0 "CORPUS: pinned for 0 of 6 cases" bash "$SCRIPT" "$FIXTURE"
expect "the script launches no paid trial" 0 "PAID TRIALS LAUNCHED: 0" bash "$SCRIPT" "$FIXTURE"
expect "a manifest that is not named is refused" 2 "CANNOT RUN" bash "$SCRIPT"
expect "a manifest that is not JSON is refused" 2 "not a JSON object" \
  bash "$SCRIPT" "$(printf 'not json' > "$DIR/text.json"; echo "$DIR/text.json")"
expect "another schema is refused" 2 "schema is not" \
  bash "$SCRIPT" "$(mutated schema '.schema = "fiddle.profile-pilot.v0"')"
expect "arms that are not a list stop jq and are refused, not counted" 2 "jq could not read the arm names" \
  bash "$SCRIPT" "$(mutated arms-number '.arms = 4')"
expect "three arms are refused" 2 "declares 3 arms" \
  bash "$SCRIPT" "$(mutated three-arms '.arms |= .[0:3]')"
expect "an arm declared twice leaves another undeclared" 2 "declares no arm guided_final_gate" \
  bash "$SCRIPT" "$(mutated arm-twice '.arms[1].arm = "minimal_final_gate"')"
expect "zero trials are refused" 2 "trials_per_case is not a whole number" \
  bash "$SCRIPT" "$(mutated no-trials '.trials_per_case = 0')"
expect "a trial count written as text is refused, not read as octal" 2 "trials_per_case is not a whole number" \
  bash "$SCRIPT" "$(mutated text-trials '.trials_per_case = "010"')"
expect "a trial count above 32 bits is refused" 2 "trials_per_case is not a whole number" \
  bash "$SCRIPT" "$(mutated huge-trials '.trials_per_case = 4294967296')"
expect "an arm without a profile is refused" 2 "an arm names no profile" \
  bash "$SCRIPT" "$(mutated no-profile '.arms[0].profile = ""')"
expect "a seventh case repeating a kind is refused" 2 "declares a case kind twice" \
  bash "$SCRIPT" "$(mutated seventh-kind '.cases += [.cases[0] | .name = "toil-again"]')"
expect "a seventh case of another kind is refused" 2 "declares 7 cases" \
  bash "$SCRIPT" "$(mutated seventh-case '.cases += [.cases[0] | .name = "other" | .kind = "other"]')"
expect "a host without jq is refused, not read as an empty manifest" 2 "jq is not on PATH" \
  env PATH=/nonexistent "$BASH" "$SCRIPT" "$FIXTURE"
expect "a missing fixture kind is refused" 2 "declares no rejection case" \
  bash "$SCRIPT" "$(mutated kind-missing '.cases |= .[0:5]')"
expect "a kind declared twice is refused" 2 "declares no pr_repair case" \
  bash "$SCRIPT" "$(mutated kind-twice '.cases[1].kind = "toil"')"
expect "a case name declared twice is refused" 2 "names a case twice" \
  bash "$SCRIPT" "$(mutated case-twice '.cases[1].name = "toil"')"
expect "two models for one capability are refused" 2 "two model configurations" \
  bash "$SCRIPT" "$(mutated model-twice '.models += [.models[0]]')"
expect "a capability without a model is refused" 2 "no model configuration for cve_mitigate" \
  bash "$SCRIPT" "$(mutated no-model '.models |= .[0:2]')"
expect "a budget without a money bound is refused" 2 "budget.max_cost_micros is not a positive" \
  bash "$SCRIPT" "$(mutated no-money '.budget.max_cost_micros = null')"
expect "a zero call bound is refused" 2 "budget.max_calls is not a positive" \
  bash "$SCRIPT" "$(mutated zero-calls '.budget.max_calls = 0')"
expect "an empty price revision is refused" 2 "pins no price revision" \
  bash "$SCRIPT" "$(mutated no-revision '.price_revision = ""')"

[ "$CHECKED" -eq "$EXPECTED" ] || { echo "test-compare-factory-profiles: ran $CHECKED of $EXPECTED checks" >&2; exit 2; }
[ "$FAILED" -eq 0 ] || exit 1
echo "test-compare-factory-profiles: $EXPECTED of $EXPECTED checks passed"
