#!/usr/bin/env bash
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/scripts/compare-factory-profiles.sh"
FIXTURE="$ROOT/tests/fixtures/factory/profile-pilot.json"
FAILED=0
CHECKED=0
EXPECTED=36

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
cp "$ROOT/tests/fixtures/factory/profile-pilot-corpus.json" "$DIR/" \
  || { echo "test-compare-factory-profiles: could not copy the corpus file" >&2; exit 2; }

mutated() {
  local name="$1" filter="$2"
  jq "$filter" "$FIXTURE" > "$DIR/$name.json" || { echo "test-compare-factory-profiles: jq could not build $name" >&2; exit 2; }
  echo "$DIR/$name.json"
}

expect "the shipped pilot plans 4 x 6 x 2 trials" 0 "= 48 planned trials" bash "$SCRIPT" "$FIXTURE"
expect "the shipped pilot pins no corpus yet" 0 "CORPUS: pinned for 0 of 6 cases" bash "$SCRIPT" "$FIXTURE"
expect "the script launches no paid trial" 0 "PAID TRIALS LAUNCHED: 0" bash "$SCRIPT" "$FIXTURE"
expect "a manifest that is not named is refused" 2 "CANNOT RUN" bash "$SCRIPT"
expect "a manifest that is not JSON is refused" 2 "the manifest is not JSON" \
  bash "$SCRIPT" "$(printf 'not json' > "$DIR/text.json"; echo "$DIR/text.json")"
expect "a case without a capability is refused, not counted as a capability" 2 "cases[0] holds no capability" \
  bash "$SCRIPT" "$(mutated no-capability 'del(.cases[0].capability)')"
expect "the twin: a case whose capability is restored passes" 0 "MODELS: 3 capabilities" \
  bash "$SCRIPT" "$(mutated no-capability-twin 'del(.cases[0].capability) | .cases[0].capability = "toil"')"
expect "a case with an empty capability is refused" 2 "names no case name or no capability" \
  bash "$SCRIPT" "$(mutated empty-capability '.cases[0].capability = ""')"
expect "a capability that is not a string is refused" 2 "cases[0].capability is not a string" \
  bash "$SCRIPT" "$(mutated number-capability '.cases[0].capability = 7')"
expect "a corpus that is not an object is refused, not counted as pinned" 2 "cases[0].corpus is neither null nor an object" \
  bash "$SCRIPT" "$(mutated text-corpus '.cases[0].corpus = "garbage"')"
expect "a corpus holding a malformed digest is refused" 2 "not a 64-character lowercase hexadecimal digest" \
  bash "$SCRIPT" "$(mutated short-corpus '.cases[0].corpus = {"source": "ab", "case": "ab", "acceptance": "ab"}')"
expect "a corpus missing a digest is refused" 2 "cases[0].corpus holds no source" \
  bash "$SCRIPT" "$(mutated partial-corpus '.cases[0].corpus = {"case": ("a" * 64), "acceptance": ("a" * 64)}')"
expect "a corpus of three digests that the corpus file does not pin is refused" 2 "the corpus of case toil does not match" \
  bash "$SCRIPT" "$(mutated pinned-corpus '.cases[0].corpus = {"source": ("a" * 64), "case": ("b" * 64), "acceptance": ("c" * 64)}')"
expect "an unknown top-level key is refused" 2 "the manifest holds an unknown key extra" \
  bash "$SCRIPT" "$(mutated extra-key '.extra = 1')"
expect "an unknown nested key is refused" 2 "budget holds an unknown key spare" \
  bash "$SCRIPT" "$(mutated extra-budget-key '.budget.spare = 1')"
expect "a missing top-level key is refused" 2 "the manifest holds no models" \
  bash "$SCRIPT" "$(mutated no-models 'del(.models)')"
expect "the twin: the shipped manifest without the extra key passes" 0 "= 48 planned trials" \
  bash "$SCRIPT" "$(mutated extra-key-twin '.extra = 1 | del(.extra)')"
expect "another schema is refused" 2 "schema is not" \
  bash "$SCRIPT" "$(mutated schema '.schema = "fiddle.profile-pilot.v0"')"
expect "arms that are not a list are refused, not counted" 2 "arms is not a list" \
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
expect "a seventh case of an unknown kind is refused" 2 "cases[6].kind is not a known case kind" \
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
