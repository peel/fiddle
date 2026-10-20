#!/usr/bin/env bash
set -uo pipefail

MANIFEST="${1:-}"
SCHEMA="fiddle.profile-pilot.v1"
ARMS_REQUIRED='["minimal_final_gate","guided_final_gate","guided_on_demand","guided_on_failure"]'
KINDS_REQUIRED='["toil","pr_repair","cve_repair","no_change","missing_input","rejection"]'

refuse() { echo "COMPARE PROFILES: CANNOT RUN  ($*)"; exit 2; }

command -v jq >/dev/null 2>&1 || refuse "jq is not on PATH, so the manifest cannot be read"
[ -n "$MANIFEST" ] && [ -f "$MANIFEST" ] || refuse "no pilot manifest was named, or it is not a file: '${MANIFEST}'"
jq -e . "$MANIFEST" >/dev/null 2>&1 || refuse "the manifest is not JSON"

get() {
  local name="$1" filter="$2" what="$3" value
  value=$(jq -r "$filter" "$MANIFEST" 2>/dev/null) || refuse "jq could not read $what from the manifest"
  printf -v "$name" '%s' "$value"
}

SHAPE='
def keys_exactly($required; $optional):
  (keys - $required - $optional) as $unknown
  | ($required - keys) as $missing
  | if ($unknown | length) > 0 then "an unknown key \($unknown[0])"
    elif ($missing | length) > 0 then "no \($missing[0])"
    else empty end;
def text: type == "string";
def whole($max): type == "number" and . == floor and . >= 0 and . <= $max;
def digest: text and test("^[0-9a-f]{64}$");
def at($where; f): (f | select(. != null) | "\($where) holds \(.)");
def first_problem(f): first(f) // empty;
first_problem(
  if type != "object" then "the manifest is not a JSON object" else
    at("the manifest"; keys_exactly(["arms","budget","cases","models","pilot","price_revision","schema","trials_per_case"]; [])),
    (if (.schema | text) then empty else "schema is not a string" end),
    (if (.pilot | text) then empty else "pilot is not a string" end),
    (if (.price_revision | text) then empty else "price_revision is not a string" end),
    (if (.trials_per_case | whole(4294967295)) then empty else "trials_per_case is not a whole number from 0 to 4294967295" end),
    (if (.arms | type) != "array" then "arms is not a list" else
      (.arms | to_entries[] | .key as $i | .value
        | if type != "object" then "arms[\($i)] is not an object" else
            at("arms[\($i)]"; keys_exactly(["arm","profile"]; [])),
            (if (.arm | IN("minimal_final_gate","guided_final_gate","guided_on_demand","guided_on_failure")) then empty else "arms[\($i)].arm is not a known arm" end),
            (if (.profile | text) then empty else "arms[\($i)].profile is not a string" end)
          end) end),
    (if (.cases | type) != "array" then "cases is not a list" else
      (.cases | to_entries[] | .key as $i | .value
        | if type != "object" then "cases[\($i)] is not an object" else
            at("cases[\($i)]"; keys_exactly(["capability","kind","name"]; ["corpus"])),
            (if (.name | text) then empty else "cases[\($i)].name is not a string" end),
            (if (.capability | text) then empty else "cases[\($i)].capability is not a string" end),
            (if (.kind | IN("toil","pr_repair","cve_repair","no_change","missing_input","rejection")) then empty else "cases[\($i)].kind is not a known case kind" end),
            (.corpus | if . == null then empty
              elif type != "object" then "cases[\($i)].corpus is neither null nor an object"
              else at("cases[\($i)].corpus"; keys_exactly(["acceptance","case","source"]; [])),
                   (if (.source | digest) and (.case | digest) and (.acceptance | digest) then empty
                    else "cases[\($i)].corpus holds a value that is not a 64-character lowercase hexadecimal digest" end)
              end)
          end) end),
    (if (.models | type) != "array" then "models is not a list" else
      (.models | to_entries[] | .key as $i | .value
        | if type != "object" then "models[\($i)] is not an object" else
            at("models[\($i)]"; keys_exactly(["capability","model","protocol","reasoning"]; [])),
            (if (.capability | text) and (.model | text) and (.reasoning | text) then empty else "models[\($i)] holds a capability, model or reasoning that is not a string" end),
            (if (.protocol | IN("chat-completions","messages")) then empty else "models[\($i)].protocol is not a supported protocol" end)
          end) end),
    (if (.budget | type) != "object" then "budget is not an object" else
      at("budget"; .budget | keys_exactly(["expires_at_unix_ms","max_calls","max_processed_tokens"]; ["max_cost_micros"])),
      (.budget | to_entries[] | select(.value != null or .key != "max_cost_micros")
        | if (.value | whole(9007199254740991)) then empty
          else "budget.\(.key) is not a whole number this script can hold exactly (0 to 9007199254740991)" end)
    end)
  end)
'

positive() { case "$1" in ''|*[!0-9]*|0) return 1 ;; *) return 0 ;; esac; }

get PROBLEM "$SHAPE" 'the manifest shape'
[ -z "$PROBLEM" ] || refuse "the manifest does not parse as a $SCHEMA document: $PROBLEM"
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
get SEEN '[.cases[] | select(.name == "" or .capability == "")] | length' 'the case names and capabilities'
[ "$SEEN" = 0 ] || refuse "a case names no case name or no capability"
get SEEN '[.models[] | select(.capability == "" or .model == "" or .reasoning == "")] | length' 'the model fields'
[ "$SEEN" = 0 ] || refuse "a model configuration names no capability, model or reasoning"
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
