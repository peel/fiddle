#!/usr/bin/env bash
set -uo pipefail

SCHEMA="fiddle.profile-pilot.v1"
CORPUS_SCHEMA="fiddle.profile-pilot-corpus.v1"
TRIAL_CEILING=50000000
ARMS_REQUIRED='["minimal_final_gate","guided_final_gate","guided_on_demand","guided_on_failure"]'
KINDS_REQUIRED='["toil","pr_repair","cve_repair","no_change","missing_input","rejection"]'

refuse() { echo "COMPARE PROFILES: CANNOT RUN  ($*)"; echo "PAID TRIALS LAUNCHED: 0"; exit 2; }

MODE=check
case "${1:-}" in
  --check-manifest) MANIFEST="${2:-}"; [ "$#" -eq 2 ] || refuse "--check-manifest takes exactly one manifest" ;;
  --manifest) MODE=paid; MANIFEST="${2:-}"; [ "$#" -eq 2 ] || refuse "--manifest takes exactly one manifest" ;;
  -*) refuse "unknown mode '${1}': use --check-manifest <manifest> offline or --manifest <manifest> for the paid pilot" ;;
  *) MANIFEST="${1:-}"; [ "$#" -le 1 ] || refuse "a positional manifest takes no other argument" ;;
esac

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
    at("the manifest"; keys_exactly(["arms","budget","cases","corpus_file","models","pilot","price_revision","prices","schema","trial_budget","trials_per_case"]; ["omitted"])),
    (if (.omitted // [] | type) != "array" then "omitted is not a list" else
      (.omitted // [] | to_entries[] | .key as $i | .value
        | if type != "object" then "omitted[\($i)] is not an object" else
            at("omitted[\($i)]"; keys_exactly(["kind","reason"]; [])),
            (if (.kind | IN("toil","pr_repair","cve_repair","no_change","missing_input","rejection")) then empty else "omitted[\($i)].kind is not a known case kind" end),
            (if (.reason | text) and (.reason | length) > 0 then empty else "omitted[\($i)].reason is not a non-empty string" end)
          end) end),
    (if (.corpus_file | text) then empty else "corpus_file is not a string" end),
    (if (.prices | type) != "object" then "prices is not an object" else
      at("prices"; .prices | keys_exactly(["cache_read_micros_per_million","cache_write_micros_per_million","currency","fresh_input_micros_per_million","output_micros_per_million","source"]; [])),
      (if (.prices.source | text) then empty else "prices.source is not a string" end),
      (if (.prices.currency | text) then empty else "prices.currency is not a string" end),
      (.prices | to_entries[] | select(.key != "currency" and .key != "source") | select(.value != null or .key != "cache_write_micros_per_million")
        | if (.value | whole(9007199254740991)) then empty
          else "prices.\(.key) is not a whole number this script can hold exactly (0 to 9007199254740991)" end)
    end),
    (if (.trial_budget | type) != "object" then "trial_budget is not an object" else
      at("trial_budget"; .trial_budget | keys_exactly(["max_cost_micros"]; [])),
      (if (.trial_budget.max_cost_micros | whole(9007199254740991)) then empty
       else "trial_budget.max_cost_micros is not a whole number this script can hold exactly (0 to 9007199254740991)" end)
    end),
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
get SEEN '[(.omitted // [])[].kind] | length == (unique | length)' 'the omitted kinds'
[ "$SEEN" = true ] || refuse "the manifest declares a kind omitted twice"
get SEEN '[(.omitted // [])[].kind] - ([(.omitted // [])[].kind] - [.cases[].kind]) | join(", ")' 'the omitted kinds'
[ -z "$SEEN" ] || refuse "the manifest declares a $SEEN case and also declares that kind omitted"
get MISSING "$KINDS_REQUIRED - [.cases[].kind] - [(.omitted // [])[].kind] | join(\", \")" 'the case kinds'
[ -z "$MISSING" ] || refuse "the manifest declares no $MISSING case and does not declare it omitted"
get OMITTED '[(.omitted // [])[] | "OMITTED: \(.kind): \(.reason)"] | join("\n")' 'the omitted kinds'
get KINDS_DECLARED '[.cases[].kind] | length' 'the case kinds'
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

get MONEY '.budget.max_cost_micros' 'the money bound'
get TRIAL '.trial_budget.max_cost_micros' 'the trial budget'
positive "$TRIAL" || refuse "trial_budget.max_cost_micros is not a positive whole number: '$TRIAL'"
[ "$TRIAL" -le "$TRIAL_CEILING" ] \
  || refuse "trial_budget.max_cost_micros is $TRIAL, above the $TRIAL_CEILING-micro trial ceiling"
[ "$TRIAL" -le "$MONEY" ] || refuse "trial_budget.max_cost_micros is $TRIAL, above the pilot total $MONEY"

get CURRENCY '.prices.currency' 'the price currency'
[ -n "$CURRENCY" ] || refuse "prices names no currency"
get RATES '.prices | "fresh_input \(.fresh_input_micros_per_million), cache_read \(.cache_read_micros_per_million), output \(.output_micros_per_million), cache_write \(.cache_write_micros_per_million // "unverified")"' 'the prices'
get PRICE_SOURCE '.prices.source' 'the price source'
[ -n "$PRICE_SOURCE" ] || refuse "prices names no source"
get CACHE_WRITE '.prices.cache_write_micros_per_million // ""' 'the cache-write price'

get CORPUS_NAME '.corpus_file' 'the corpus file name'
case "$CORPUS_NAME" in
  ''|/*|*..*) refuse "corpus_file is not a plain path beside the manifest: '$CORPUS_NAME'" ;;
esac
CORPUS_FILE="$(dirname "$MANIFEST")/$CORPUS_NAME"
[ -f "$CORPUS_FILE" ] || refuse "the corpus file $CORPUS_NAME does not exist beside the manifest"
jq -e . "$CORPUS_FILE" >/dev/null 2>&1 || refuse "the corpus file $CORPUS_NAME is not JSON"

CORPUS_SHAPE='
def text: type == "string" and length > 0;
def digest: type == "string" and test("^[0-9a-f]{64}$");
def first_problem(f): first(f) // empty;
first_problem(
  if type != "object" then "it is not a JSON object"
  elif (keys != ["cases","schema"]) then "it holds keys other than schema and cases"
  elif .schema != $schema then "its schema is not \($schema)"
  elif (.cases | type) != "array" then "its cases are not a list"
  else
    (.cases[] | if type != "object" then "a case is not an object"
      elif (.name | text | not) then "a case names no name"
      elif .corpus == null then
        (if (keys != ["corpus","gap","name"]) then "case \(.name) pins no corpus and does not record exactly its gap"
         elif (.gap | text | not) then "case \(.name) records an empty gap"
         else empty end)
      elif (.provenance == null) then "the corpus file pins case \(.name) without provenance"
      elif (keys != ["corpus","name","provenance"]) then "case \(.name) holds keys other than name, corpus and provenance"
      elif (.corpus | type) != "object" or (.corpus | keys) != ["acceptance","case","source"]
        or ([.corpus[] | digest] | all | not) then "case \(.name) pins a corpus that is not three 64-character lowercase hexadecimal digests"
      elif (.provenance | type) != "object" or (.provenance | keys) != ["input","oracle","repository","revision","tree"]
        or ([.provenance[] | text] | all | not) then "case \(.name) records provenance that is not a repository, tree, oracle, input and revision"
      elif (.provenance.revision | test("^[0-9a-f]{40}$") | not) then "case \(.name) records a revision that is not a 40-character Git object id"
      else empty end)
  end)
'
PROBLEM=$(jq -r --arg schema "$CORPUS_SCHEMA" "$CORPUS_SHAPE" "$CORPUS_FILE" 2>/dev/null) \
  || refuse "jq could not read the corpus file shape"
[ -z "$PROBLEM" ] || refuse "the corpus file $CORPUS_NAME is not a $CORPUS_SCHEMA document: $PROBLEM"

MISMATCH=$(jq -r --slurpfile corpus "$CORPUS_FILE" '
  ($corpus[0].cases | map({key: .name, value: .}) | from_entries) as $file
  | ([.cases[].name] | sort) as $names
  | if ($names != ($corpus[0].cases | map(.name) | sort)) then
      "the corpus file names the cases \($corpus[0].cases | map(.name) | sort | join(", ")), and the manifest \($names | join(", "))"
    else
      first(.cases[] | select(.corpus != $file[.name].corpus)
        | "the corpus of case \(.name) does not match the corpus file: the manifest pins \(.corpus // "nothing" | tojson), the corpus file \($file[.name].corpus // "nothing" | tojson)") // empty
    end' "$MANIFEST" 2>/dev/null) || refuse "jq could not compare the manifest with the corpus file"
[ -z "$MISMATCH" ] || refuse "$MISMATCH"

get PINNED '[.cases[] | select(.corpus != null)] | length' 'the corpus pins'
GAPS=$(jq -r '.cases[] | select(.corpus == null) | "CORPUS GAP: \(.name): \(.gap)"' "$CORPUS_FILE" 2>/dev/null) \
  || refuse "jq could not read the corpus gaps"
PLANNED=$((ARMS * CASES * TRIALS))
echo "PILOT $PILOT: $ARMS arms x $CASES cases x $TRIALS trials per case = $PLANNED planned trials"
echo "MODELS: $CAPABILITIES capabilities, one model configuration each"
echo "BUDGET:$BUDGET price revision $REVISION"
echo "TRIAL BUDGET: $TRIAL of a $TRIAL_CEILING-micro ceiling, inside the pilot total $MONEY"
echo "PRICES: $CURRENCY micros per million tokens: $RATES"
echo "PRICE SOURCE: $PRICE_SOURCE"
echo "SCOPE: $KINDS_DECLARED of 6 case kinds declared"
[ -z "$OMITTED" ] || printf '%s\n' "$OMITTED"
echo "CORPUS: pinned for $PINNED of $CASES cases"
[ -z "$GAPS" ] || printf '%s\n' "$GAPS"

if [ "$MODE" = check ]; then
  echo "PAID TRIALS LAUNCHED: 0"
  exit 0
fi

for VARIABLE in FIDDLE_PILOT_MAX_CALLS FIDDLE_PILOT_MAX_TOKENS FIDDLE_PILOT_MAX_COST_MICROS; do
  [ -n "${!VARIABLE+set}" ] || refuse "$VARIABLE is not set: the operator must set the approved pilot total before a paid launch"
  VALUE="${!VARIABLE}"
  positive "$VALUE" && [ "${#VALUE}" -le 16 ] \
    || refuse "$VARIABLE is not a positive whole number of at most 16 digits"
done
for PAIR in "max_calls FIDDLE_PILOT_MAX_CALLS" "max_processed_tokens FIDDLE_PILOT_MAX_TOKENS" "max_cost_micros FIDDLE_PILOT_MAX_COST_MICROS"; do
  LIMIT="${PAIR% *}"; VARIABLE="${PAIR#* }"
  get DECLARED ".budget.$LIMIT" "budget.$LIMIT"
  APPROVED="${!VARIABLE}"
  [ "$APPROVED" -gt "$DECLARED" ] \
    && refuse "$LIMIT: the operator approves $APPROVED, above the manifest total $DECLARED; a pilot launches only on the total the operator approved"
  [ "$APPROVED" -lt "$DECLARED" ] \
    && refuse "$LIMIT: the operator approves $APPROVED, below the manifest total $DECLARED; a pilot launches only on the total the operator approved"
done

get EXPIRES '.budget.expires_at_unix_ms' 'the budget expiry'
NOW_MS=$(( $(date +%s) * 1000 ))
[ "$NOW_MS" -lt "$EXPIRES" ] || refuse "the pilot budget expired at $EXPIRES ms; the time is $NOW_MS ms"

[ -n "$CACHE_WRITE" ] || refuse "prices.cache_write_micros_per_million is unverified, so a money limit cannot bound a request that writes the cache; supply the verified cache-write price before a paid launch"

[ "$PINNED" -eq "$CASES" ] || refuse "corpus pinned for $PINNED of $CASES cases; a paid pilot runs only on a fully pinned corpus"

[ -n "${FIDDLE_PILOT_CONFIG:-}" ] \
  || refuse "FIDDLE_PILOT_CONFIG is not set: name the fiddle document whose [agent] and [factory.provider] the pilot uses"
[ -f "$FIDDLE_PILOT_CONFIG" ] || refuse "FIDDLE_PILOT_CONFIG is not a file: '$FIDDLE_PILOT_CONFIG'"
[ -n "${FIDDLE_PILOT_EVIDENCE:-}" ] \
  || refuse "FIDDLE_PILOT_EVIDENCE is not set: name an empty directory for the trial reports"
[ -d "$FIDDLE_PILOT_EVIDENCE" ] && [ -z "$(ls -A "$FIDDLE_PILOT_EVIDENCE")" ] \
  || refuse "FIDDLE_PILOT_EVIDENCE is not an empty directory: '$FIDDLE_PILOT_EVIDENCE'"
FIDDLE="${FIDDLE_BIN:-fiddle}"
command -v "$FIDDLE" >/dev/null 2>&1 || refuse "the fiddle binary '$FIDDLE' is not on PATH; set FIDDLE_BIN"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
echo "HANDING OFF: $PLANNED planned trials to $FIDDLE pilot"
CAPTURE=()
case "${FIDDLE_PILOT_CAPTURE:-}" in
  '') ;;
  1) CAPTURE=(--capture); echo "CAPTURE: every model exchange under $FIDDLE_PILOT_EVIDENCE/capture, without the key" ;;
  *) refuse "FIDDLE_PILOT_CAPTURE is '$FIDDLE_PILOT_CAPTURE'; set it to 1 to capture, or leave it unset" ;;
esac
exec "$FIDDLE" --config "$FIDDLE_PILOT_CONFIG" pilot --manifest "$MANIFEST" --evidence "$FIDDLE_PILOT_EVIDENCE" --root "$ROOT" ${CAPTURE[@]+"${CAPTURE[@]}"}
