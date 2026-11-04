#!/usr/bin/env bash
set -uo pipefail
export LC_ALL=C

REQUIRE_LIVE=0
ONLY=all
EVIDENCE=""
LIVE_LANES="live-confinement live-cve-steering"

cannot() { echo "verify-factory-observed: CANNOT RUN: $*" >&2; echo "VERIFY: CANNOT RUN"; exit 2; }
note() { echo "verify-factory-observed: $*"; }

while [ $# -gt 0 ]; do
  case "$1" in
    --require-live) REQUIRE_LIVE=1 ;;
    --only)
      [ $# -ge 2 ] || cannot "--only needs local or live"
      ONLY="$2"; shift ;;
    --evidence)
      [ $# -ge 2 ] || cannot "--evidence needs a directory"
      EVIDENCE="$2"; shift ;;
    *) cannot "unknown argument $1; usage: verify-factory-observed.sh [--require-live] [--only local|live] [--evidence DIR]" ;;
  esac
  shift
done

case "$ONLY" in
  all|local|live) ;;
  *) cannot "--only takes local or live, not $ONLY" ;;
esac
[ "$ONLY" = live ] && [ "$REQUIRE_LIVE" -eq 0 ] && cannot "--only live runs nothing without --require-live"
[ "$ONLY" = local ] && [ "$REQUIRE_LIVE" -eq 1 ] && cannot "--only local cannot satisfy --require-live"

ROOT="$(cd "$(dirname "$0")/.." && pwd)" || cannot "the repository root does not resolve"
cd "$ROOT" || cannot "the repository root cannot be entered"

for TOOL in git jq; do
  command -v "$TOOL" >/dev/null 2>&1 || cannot "$TOOL is not on the PATH"
done
if command -v sha256sum >/dev/null 2>&1; then
  sha() { sha256sum | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  sha() { shasum -a 256 | cut -d' ' -f1; }
else
  cannot "neither sha256sum nor shasum is on the PATH, so no revision can be recorded"
fi
git rev-parse --verify -q HEAD >/dev/null || cannot "$ROOT is not a Git checkout with a commit, so the source revision is unknown"

if [ "$ONLY" != live ]; then
  command -v cargo >/dev/null 2>&1 || cannot "cargo is not on the PATH; run inside nix develop"
  cargo nextest --version >/dev/null 2>&1 || cannot "cargo nextest is not installed, so the serial test groups in .config/nextest.toml cannot apply"
fi

if [ -z "$EVIDENCE" ]; then
  EVIDENCE="$ROOT/.fiddle/verify/$(date -u +%Y%m%dT%H%M%SZ)-$(git rev-parse --short HEAD)-$$"
fi
mkdir -p "$EVIDENCE" || cannot "the evidence directory $EVIDENCE cannot be made"
[ -z "$(ls -A "$EVIDENCE")" ] || cannot "the evidence directory $EVIDENCE is not empty, so this run's outcomes could mix with an earlier run's"
EVIDENCE="$(cd "$EVIDENCE" && pwd)"
LANES="$EVIDENCE/lanes.jsonl"
: > "$LANES"
note "evidence $EVIDENCE"

version_of() {
  local printed
  command -v "$1" >/dev/null 2>&1 || { echo "unavailable: $1 is not on the PATH"; return; }
  printed=$("$@" 2>/dev/null | head -1)
  [ -n "$printed" ] && echo "$printed" || echo "unavailable: $* printed nothing"
}
file_sha() { if [ -f "$1" ]; then sha < "$1"; else echo ""; fi; }

record_revisions() {
  local head branch dirty untracked diff_sha schema_ids schema_sha image image_digest server image_id image_reason
  head=$(git rev-parse HEAD)
  branch=$(git rev-parse --abbrev-ref HEAD)
  dirty=$(git status --porcelain --untracked-files=no | wc -l | tr -d ' ')
  untracked=$(git status --porcelain --untracked-files=all | grep -c '^??' || true)
  diff_sha=$(git -c diff.external= diff --no-ext-diff --binary HEAD | sha)
  schema_ids=$(grep -rhoE '"fiddle\.[a-z0-9_.-]+\.v[0-9]+"' crates --include='*.rs' | tr -d '"' | sort -u)
  schema_sha=$(printf '%s\n' "$schema_ids" | sha)
  image="${FIDDLE_CONFINEMENT_IMAGE:-}"
  image_digest=""; server=""; image_id=""; image_reason=""
  case "$image" in
    "") image_reason="FIDDLE_CONFINEMENT_IMAGE is unset" ;;
    *@sha256:*) image_digest="${image##*@}" ;;
    *) image_reason="FIDDLE_CONFINEMENT_IMAGE is not pinned by digest" ;;
  esac
  if command -v docker >/dev/null 2>&1; then
    server=$(docker version --format '{{.Server.Version}} {{.Server.Os}}/{{.Server.Arch}}' 2>/dev/null || true)
    [ -n "$image" ] && image_id=$(docker image inspect --format '{{.Id}}' "$image" 2>/dev/null || true)
  fi
  jq -n \
    --arg head "$head" --arg branch "$branch" --argjson dirty "$dirty" --argjson untracked "${untracked:-0}" \
    --arg diff_sha "$diff_sha" \
    --arg rustc "$(version_of rustc -V)" --arg cargo "$(version_of cargo -V)" \
    --arg nextest "$(version_of cargo nextest --version)" \
    --arg cargo_lock "$(file_sha Cargo.lock)" --arg flake_lock "$(file_sha flake.lock)" \
    --arg host "$(uname -sm)" \
    --arg image "$image" --arg image_digest "$image_digest" --arg image_id "$image_id" \
    --arg server "$server" --arg image_reason "$image_reason" \
    --arg schema_sha "$schema_sha" --argjson schema_count "$(printf '%s\n' "$schema_ids" | grep -c . || true)" \
    --arg ledger_schema "$(file_sha tests/fixtures/ledger/ledger.schema.json)" \
    --arg fixtures_tree "$(git rev-parse HEAD:tests/fixtures 2>/dev/null || true)" \
    --argjson fixtures_dirty "$(git status --porcelain -- tests/fixtures | wc -l | tr -d ' ')" \
    --arg pilot "$(file_sha tests/fixtures/factory/profile-pilot.json)" \
    '{
      source: {head: $head, branch: $branch, modified_paths: $dirty, untracked_paths: $untracked, diff_sha256: $diff_sha},
      build: {rustc: $rustc, cargo: $cargo, nextest: $nextest, cargo_lock_sha256: $cargo_lock, flake_lock_sha256: $flake_lock, host: $host},
      image: {name: (if $image == "" then null else $image end), digest: (if $image_digest == "" then null else $image_digest end),
              id: (if $image_id == "" then null else $image_id end), docker_server: (if $server == "" then null else $server end),
              unrecorded: (if $image_reason == "" then null else $image_reason end)},
      schema: {identifiers: $schema_count, identifiers_sha256: $schema_sha, ledger_schema_sha256: $ledger_schema},
      corpus: {fixtures_tree: $fixtures_tree, fixtures_modified_paths: $fixtures_dirty, profile_pilot_sha256: $pilot}
    }' > "$EVIDENCE/revisions.json"
}

lane() {
  local name="$1" status="$2" code="$3" reason="$4" log="$5" counts="${6:-null}"
  jq -nc --arg name "$name" --arg status "$status" --arg code "$code" --arg reason "$reason" \
    --arg log "$log" --argjson counts "$counts" \
    '{name: $name, status: $status, exit: (if $code == "" then null else ($code | tonumber) end),
      reason: (if $reason == "" then null else $reason end), log: (if $log == "" then null else $log end),
      counts: $counts}' >> "$LANES"
  printf '  %-22s %-12s %s\n' "$name" "$(printf '%s' "$status" | tr 'a-z_' 'A-Z ')" "$reason"
}

run_workspace() {
  local dir="$EVIDENCE/workspace" target junit rc report
  mkdir -p "$dir"
  cargo metadata --no-deps --format-version 1 > "$dir/metadata.json" 2> "$dir/metadata.log" && : > "$dir/doc-enumerated"
  target=$(jq -r .target_directory "$dir/metadata.json" 2>/dev/null)
  [ -n "$target" ] && [ "$target" != null ] || target="$ROOT/target"
  junit="$target/nextest/gate/junit.xml"
  rm -f "$junit"
  unset NEXTEST_PROFILE NEXTEST_RETRIES NEXTEST_RUN_IGNORED NEXTEST_FAIL_FAST
  cargo nextest list --workspace --all-features --message-format json > "$dir/nextest-list.json" 2> "$dir/list.log" && : > "$dir/listed"
  cargo nextest run --workspace --all-features --no-fail-fast --profile gate > "$dir/test.log" 2>&1
  rc=$?
  [ -f "$junit" ] && cp "$junit" "$dir/junit.xml"
  cargo test --workspace --all-features --doc > "$dir/doc.log" 2>&1 || rc=1
  scripts/gate-report-nextest.sh "$dir" > "$dir/report.log" 2>&1
  report=$?
  local totals
  totals=$(grep -E '^  TOTALS:' "$dir/report.log" | tail -1 | sed 's/^ *TOTALS: //')
  case "$report" in
    0) [ "$rc" -eq 0 ] && lane workspace pass "$rc" "$totals" "workspace/report.log" \
         || lane workspace fail "$rc" "the runner failed although every listed test reported: $totals" "workspace/report.log" ;;
    1) lane workspace fail "$rc" "$totals" "workspace/report.log" ;;
    *) lane workspace fail "$rc" "the report refused to count this run: $(grep -E 'UNRELIABLE|REFUSED|UNKNOWN' "$dir/report.log" | head -1)" "workspace/report.log" ;;
  esac
  [ "$report" -le 1 ] && [ -f "$dir/observed-tests" ] && [ -f "$dir/expected-tests" ]
}

CLASSIFY='
  function lane_of(b) {
    if (b !~ /::/ || b ~ /::bin\//) return "unit"
    if (b ~ /^fiddle-acceptance::(factory_concurrent_effect|factory_integrated|factory_record_restart)$/) return "git-races"
    if (b ~ /^fiddle-acceptance::(factory_.*|ledger_optional|capability_selection|crate_boundary|core_shape)$/) return "observed-acceptance"
    if (b ~ /^fiddle-acceptance::/) return "legacy-acceptance"
    return "integration"
  }
'
REQUIRED_BINARIES="git-races:fiddle-acceptance::factory_concurrent_effect git-races:fiddle-acceptance::factory_integrated legacy-acceptance:fiddle-acceptance::m0_skeleton integration:fiddle-runtime::factory_lease"

attribute() {
  local name="$1" dir="$EVIDENCE/workspace"
  local expected observed failed missing binaries absent="" entry counts detail
  expected=$(awk -F'\t' -v want="$name" "$CLASSIFY"' lane_of($1) == want' "$dir/expected-tests" | wc -l | tr -d ' ')
  binaries=$(awk -F'\t' -v want="$name" "$CLASSIFY"' lane_of($1) == want { print $1 }' "$dir/expected-tests" | sort -u | wc -l | tr -d ' ')
  observed=$(awk -F'\t' -v want="$name" "$CLASSIFY"' lane_of($1) == want && $3 == "pass"' "$dir/observed-tests" | wc -l | tr -d ' ')
  failed=$(awk -F'\t' -v want="$name" "$CLASSIFY"' lane_of($1) == want && $3 != "pass"' "$dir/observed-tests" | wc -l | tr -d ' ')
  missing=$(comm -23 <(awk -F'\t' -v want="$name" "$CLASSIFY"' lane_of($1) == want { print $1 "\t" $2 }' "$dir/expected-tests" | sort) \
                     <(awk -F'\t' -v want="$name" "$CLASSIFY"' lane_of($1) == want { print $1 "\t" $2 }' "$dir/observed-tests" | sort) | wc -l | tr -d ' ')
  for entry in $REQUIRED_BINARIES; do
    [ "${entry%%:*}" = "$name" ] || continue
    grep -q "^${entry#*:}	" "$dir/expected-tests" || absent="$absent ${entry#*:}"
  done
  counts=$(jq -nc --argjson p "$observed" --argjson f "$failed" --argjson e "$expected" --argjson b "$binaries" --argjson m "$missing" \
    '{passed: $p, failed: $f, not_reported: $m, listed: $e, binaries: $b}')
  detail="$observed passed, $failed failed, $missing not reported of $expected listed tests in $binaries binaries"
  if [ -n "$absent" ]; then
    lane "$name" fail "" "the listing holds no test in the required binaries$absent" "workspace/report.log" "$counts"
  elif [ "$expected" -eq 0 ]; then
    lane "$name" fail "" "no listed test belongs to this lane, so it measured nothing" "workspace/report.log" "$counts"
  elif [ "$failed" -ne 0 ] || [ "$missing" -ne 0 ]; then
    lane "$name" fail "" "$detail" "workspace/report.log" "$counts"
  else
    lane "$name" pass "" "$detail" "workspace/report.log" "$counts"
  fi
}

run_confinement() {
  local log="live-confinement.log" kept="live-confinement-test.log" rc reason raw retained="" counts="null"
  bash scripts/live-factory-confinement.sh --require-docker > "$EVIDENCE/$log" 2>&1
  rc=$?
  raw=$(sed -n 's/^live-factory-confinement: log //p' "$EVIDENCE/$log" | tail -1)
  if [ -n "$raw" ] && [ -f "$raw" ] && cp "$raw" "$EVIDENCE/$kept"; then
    retained="$kept"
    counts=$(jq -nc --arg raw "$kept" '{raw_log: $raw}')
  fi
  case "$rc" in
    0) if [ -n "$retained" ] && grep -q '^test result: ok\. 1 passed; 0 failed' "$EVIDENCE/$kept"; then
         lane live-confinement pass "$rc" "$(grep -E 'PASS' "$EVIDENCE/$log" | tail -1 | sed 's/^live-factory-confinement: //')" "$log" "$counts"
       else
         lane live-confinement fail "$rc" "the lane passed, but the raw test log it names (${raw:-none}) is missing or holds no passing result, so its outcome cannot be retained" "$log" "$counts"
       fi ;;
    2) reason=$(sed -n 's/^live-factory-confinement: CANNOT RUN: //p' "$EVIDENCE/$log" | tail -1)
       lane live-confinement incomplete "$rc" "${reason:-the lane could not run and gave no reason}" "$log" "$counts" ;;
    *) reason=$(sed -n 's/^live-factory-confinement: FAIL: //p' "$EVIDENCE/$log" | tail -1)
       lane live-confinement fail "$rc" "${reason:-the lane exited $rc}" "$log" "$counts" ;;
  esac
}

run_cve_steering() {
  local log="live-cve-steering.log" rc missing="" reason
  [ -n "${FIDDLE_GITHUB_TOKEN:-}" ] || missing="$missing FIDDLE_GITHUB_TOKEN (a token that can review and close pull requests on the testbed)"
  [ -n "${FIDDLE_CVE_TAG:-}" ] || missing="$missing${missing:+;} FIDDLE_CVE_TAG (the release tag the testbed workflow must run)"
  command -v gh >/dev/null 2>&1 || missing="$missing${missing:+;} the gh program"
  if [ -n "$missing" ]; then
    printf 'not run: missing%s\n' "$missing" > "$EVIDENCE/$log"
    lane live-cve-steering incomplete "" "missing$missing" "$log"
    return
  fi
  local raw="$EVIDENCE/live-cve-steering-raw" runs before after counts
  mkdir -p "$raw" || { lane live-cve-steering fail "" "the raw outcome directory $raw cannot be made" "$log"; return; }
  TMPDIR="$raw" bash scripts/live-cve-steering.sh > "$EVIDENCE/$log" 2>&1
  rc=$?
  runs=$(sed -n 's/^live-cve-steering: run \([0-9][0-9]*\) ran .*/\1/p' "$EVIDENCE/$log")
  before=""; after=""
  [ -f "$raw/live-cve-before.diff" ] && before="live-cve-steering-raw/live-cve-before.diff"
  [ -f "$raw/live-cve-after.diff" ] && after="live-cve-steering-raw/live-cve-after.diff"
  counts=$(jq -nc --arg before "$before" --arg after "$after" --arg runs "$runs" \
    '{before_diff: (if $before == "" then null else $before end), after_diff: (if $after == "" then null else $after end),
      runs: ($runs | split("\n") | map(select(. != "")))}')
  if [ "$rc" -eq 0 ]; then
    if [ -n "$before" ] && [ -n "$after" ] && [ "$(printf '%s\n' "$runs" | grep -c .)" -ge 2 ]; then
      lane live-cve-steering pass "$rc" "$(grep -E 'PASS' "$EVIDENCE/$log" | tail -1 | sed 's/^live-cve-steering: //')" "$log" "$counts"
    else
      lane live-cve-steering fail "$rc" "the lane passed, but its raw outcomes are not all retained: before diff ${before:-missing}, after diff ${after:-missing}, $(printf '%s\n' "$runs" | grep -c .) of 2 run ids" "$log" "$counts"
    fi
  else
    reason=$(sed -n 's/^live-cve-steering: FAIL: //p' "$EVIDENCE/$log" | tail -1)
    lane live-cve-steering fail "$rc" "${reason:-the lane exited $rc}" "$log" "$counts"
  fi
}

record_revisions
note "source $(jq -r .source.head "$EVIDENCE/revisions.json"), $(jq -r .source.modified_paths "$EVIDENCE/revisions.json") modified paths"

if [ "$ONLY" != live ]; then
  if run_workspace; then
    for name in unit integration git-races observed-acceptance legacy-acceptance; do
      attribute "$name"
    done
  else
    for name in unit integration git-races observed-acceptance legacy-acceptance; do
      lane "$name" fail "" "the workspace run could not be attributed, so this lane is unmeasured" "workspace/report.log"
    done
  fi
fi

if [ "$ONLY" != local ]; then
  if [ "$REQUIRE_LIVE" -eq 1 ]; then
    run_confinement
    run_cve_steering
  else
    for name in $LIVE_LANES; do
      lane "$name" not_required "" "pass --require-live to run it; a lane that did not run is not a pass" ""
    done
  fi
fi

jq -n --slurpfile lanes "$LANES" --slurpfile revisions "$EVIDENCE/revisions.json" \
  --argjson require_live "$REQUIRE_LIVE" --arg only "$ONLY" \
  '{
    schema: "fiddle.verify-observed.v1",
    require_live: ($require_live == 1),
    only: $only,
    revisions: $revisions[0],
    lanes: $lanes,
    attributed_elsewhere: [
      {name: "ledger-live", owner: "F0 (fiddle-kvb2)", status: "not_run",
       reason: "the live ledger proof belongs to F0 and no domain lane here needs a telemetry service"},
      {name: "paid-profile-pilot", owner: "scripts/compare-factory-profiles.sh", status: "not_run",
       reason: "profiles are compared only within a separately declared paid pilot budget"}
    ]
  }
  | .verdict = (
      ["workspace", "unit", "integration", "git-races", "observed-acceptance", "legacy-acceptance",
       "live-confinement", "live-cve-steering"] as $every
      | [.lanes[] | select(.status == "pass") | .name] as $passed
      | if ([.lanes[] | select(.status == "fail")] | length) > 0 then "fail"
        elif ([.lanes[] | select(.status == "incomplete")] | length) > 0 then "incomplete"
        elif (.lanes | length) == 0 then "fail"
        elif ([.lanes[] | select(.status != "pass" and .status != "not_required")] | length) > 0 then "fail"
        elif ($every | all(. as $name | $passed | index($name) != null)) then "pass"
        elif ([.lanes[] | select(.name | startswith("live-") | not)] | length) == 0 then "live_pass"
        else "local_pass" end)' > "$EVIDENCE/evidence.json" || { echo "VERIFY: CANNOT RUN (the evidence could not be assembled)"; exit 2; }

VERDICT=$(jq -r .verdict "$EVIDENCE/evidence.json")
TOTAL=$(jq '.lanes | length' "$EVIDENCE/evidence.json")
PASSED=$(jq '[.lanes[] | select(.status == "pass")] | length' "$EVIDENCE/evidence.json")
LIVE_RAN=$(jq '[.lanes[] | select((.name | startswith("live-")) and (.status == "pass" or .status == "fail"))] | length' "$EVIDENCE/evidence.json")
LIVE_TOTAL=$(jq '[.lanes[] | select(.name | startswith("live-"))] | length' "$EVIDENCE/evidence.json")
INCOMPLETE=$(jq -r '[.lanes[] | select(.status == "incomplete") | .name] | join(", ")' "$EVIDENCE/evidence.json")

echo "  not part of this verdict: ledger-live (F0), paid-profile-pilot (separate paid budget)"
echo "evidence: $EVIDENCE/evidence.json"
case "$VERDICT" in
  pass) echo "VERIFY: PASS ($PASSED of $TOTAL lanes passed, $LIVE_RAN of $LIVE_TOTAL live lanes ran)"; exit 0 ;;
  local_pass) echo "VERIFY: LOCAL PASS (live lanes not run; $PASSED of $TOTAL lanes passed, $LIVE_RAN of 2 live lanes ran)"; exit 4 ;;
  live_pass) echo "VERIFY: LIVE PASS (local lanes not run; $PASSED of $TOTAL lanes passed)"; exit 4 ;;
  incomplete) echo "VERIFY: INCOMPLETE ($PASSED of $TOTAL lanes passed; incomplete: $INCOMPLETE)"; exit 3 ;;
  *) echo "VERIFY: FAIL ($PASSED of $TOTAL lanes passed)"; exit 1 ;;
esac
