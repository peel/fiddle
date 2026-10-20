#!/usr/bin/env bash
set -uo pipefail

MANIFEST="${1:-}"
SCHEMA="fiddle.profile-pilot.v1"
ARMS_REQUIRED='["minimal_final_gate","guided_final_gate","guided_on_demand","guided_on_failure"]'
KINDS_REQUIRED='["toil","pr_repair","cve_repair","no_change","missing_input","rejection"]'

refuse() { echo "COMPARE PROFILES: CANNOT RUN  ($*)"; exit 2; }

command -v jq >/dev/null 2>&1 || refuse "jq is not on PATH, so the manifest cannot be read"
[ -n "$MANIFEST" ] && [ -f "$MANIFEST" ] || refuse "no pilot manifest was named, or it is not a file: '${MANIFEST}'"
jq -e 'type == "object"' "$MANIFEST" >/dev/null 2>&1 || refuse "the manifest is not a JSON object"

get() {
  local name="$1" filter="$2" what="$3" value
  value=$(jq -r "$filter" "$MANIFEST" 2>/dev/null) || refuse "jq could not read $what from the manifest"
  printf -v "$name" '%s' "$value"
}

positive() { case "$1" in ''|*[!0-9]*|0) return 1 ;; *) return 0 ;; esac; }

get SEEN '.schema' 'the schema'
[ "$SEEN" = "$SCHEMA" ] || refuse "the manifest schema is not $SCHEMA"
get PILOT '.pilot // ""' 'the pilot name'
[ -n "$PILOT" ] || refuse "the manifest names no pilot"
get TRIALS '.trials_per_case | if type == "number" then . else "" end' 'trials_per_case'
positive "$TRIALS" && [ "${#TRIALS}" -le 10 ] && [ "$TRIALS" -le 4294967295 ] \
  || refuse "trials_per_case is not a whole number from 1 to 4294967295: '$TRIALS'"

get ARMS '.arms | length' 'the arms'
[ "$ARMS" = 4 ] || refuse "the manifest declares $ARMS arms; a comparison runs exactly 4"
get MISSING "$ARMS_REQUIRED - [.arms[].arm] | join(\", \")" 'the arm names'
[ -z "$MISSING" ] || refuse "the manifest declares no arm $MISSING"
get SEEN '[.arms[] | select((.profile // "") == "")] | length' 'the arm profiles'
[ "$SEEN" = 0 ] || refuse "an arm names no profile"

get CASES '.cases | length' 'the cases'
get MISSING "$KINDS_REQUIRED - [.cases[].kind] | join(\", \")" 'the case kinds'
[ -z "$MISSING" ] || refuse "the manifest declares no $MISSING case"
get SEEN '[.cases[].kind] | length == (unique | length)' 'the case kinds'
[ "$SEEN" = true ] || refuse "the manifest declares a case kind twice"
[ "$CASES" = 6 ] || refuse "the manifest declares $CASES cases; the pilot runs the 6 named fixtures"
get SEEN '[.cases[].name] | length == (unique | length)' 'the case names'
[ "$SEEN" = true ] || refuse "the manifest names a case twice"

get SEEN '[.models[].capability] | length == (unique | length)' 'the models'
[ "$SEEN" = true ] || refuse "the manifest declares two model configurations for one capability"
get MISSING '[.cases[].capability] - [.models[].capability] | unique | join(", ")' 'the models'
[ -z "$MISSING" ] || refuse "the manifest declares no model configuration for $MISSING"
get CAPABILITIES '[.cases[].capability] | unique | length' 'the capabilities'

get REVISION '.price_revision // ""' 'the price revision'
[ -n "$REVISION" ] || refuse "the manifest pins no price revision"
BUDGET=""
for LIMIT in max_calls max_processed_tokens max_cost_micros expires_at_unix_ms; do
  get VALUE ".budget.$LIMIT | if type == \"number\" then . else \"\" end" "budget.$LIMIT"
  positive "$VALUE" || refuse "budget.$LIMIT is not a positive whole number, so the pilot has no explicit total budget: '$VALUE'"
  BUDGET="$BUDGET $LIMIT $VALUE,"
done

get PINNED '[.cases[] | select(.corpus != null)] | length' 'the corpus pins'
PLANNED=$((ARMS * CASES * TRIALS))
echo "PILOT $PILOT: $ARMS arms x $CASES cases x $TRIALS trials per case = $PLANNED planned trials"
echo "MODELS: $CAPABILITIES capabilities, one model configuration each"
echo "BUDGET:$BUDGET price revision $REVISION"
echo "CORPUS: pinned for $PINNED of $CASES cases"
echo "PAID TRIALS LAUNCHED: 0"
