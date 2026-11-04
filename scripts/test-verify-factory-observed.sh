#!/usr/bin/env bash
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/scripts/verify-factory-observed.sh"
FAILED=0
CHECKED=0
EXPECTED=43
PINNED="worker@sha256:$(printf 'a%.0s' $(seq 64))"
TOKEN="ghp_sentinel_verify_factory_observed_never_printed_7c2d"

fail() { echo "test-verify-factory-observed: FAIL: $*" >&2; FAILED=$((FAILED + 1)); }

JQ=$(command -v jq) || { echo "test-verify-factory-observed: CANNOT RUN: jq is not on the PATH" >&2; exit 2; }
GIT=$(command -v git) || { echo "test-verify-factory-observed: CANNOT RUN: git is not on the PATH" >&2; exit 2; }

DIR=$(mktemp -d "${TMPDIR:-/tmp}/test-verify-factory-observed-XXXXXX") || exit 2
trap 'rm -rf "$DIR"' EXIT

mkdir -p "$DIR/bare" "$DIR/no-server" "$DIR/docker" "$DIR/passing" "$DIR/gh-broken" "$DIR/local" "$DIR/dropping" "$DIR/steering"
for bin in bare no-server docker passing gh-broken local steering; do
  ln -s "$JQ" "$DIR/$bin/jq"
  ln -s "$GIT" "$DIR/$bin/git"
done

cat > "$DIR/no-server/docker" <<'EOF'
#!/bin/sh
exit 1
EOF

cat > "$DIR/docker/docker" <<'EOF'
#!/bin/sh
case "$1" in
  version) echo "29.0.0 linux/arm64" ;;
  image) echo "sha256:$(printf 'b%.0s' $(seq 64))" ;;
  info) echo '["name=seccomp,profile=builtin"]' ;;
  ps) ;;
  rm) ;;
  *) exit 99 ;;
esac
EOF
cp "$DIR/docker/docker" "$DIR/passing/docker"
cp "$DIR/docker/docker" "$DIR/gh-broken/docker"

GUARANTEES='{"a":true,"b":true,"c":true,"d":true,"e":true,"f":true,"g":true,"h":true,"i":true,"j":true}'
cat > "$DIR/passing/cargo" <<EOF
#!/bin/sh
printf 'running 1 test\ntest prove_confinement_with_real_container_and_cli_probes ... confinement evidence: {"guarantees":$GUARANTEES,"evidence":{}}\nok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n'
EOF
cp "$DIR/passing/cargo" "$DIR/gh-broken/cargo"
cp "$DIR/passing/cargo" "$DIR/dropping/cargo"
cp "$DIR/docker/docker" "$DIR/dropping/docker"
ln -s "$GIT" "$DIR/dropping/git"
cat > "$DIR/dropping/jq" <<EOF
#!/bin/sh
"$JQ" "\$@"
rc=\$?
case "\$*" in
  *"select(. == true)"*) rm -f "\$TMPDIR"/live-factory-confinement-*/test.log ;;
esac
exit \$rc
EOF
chmod 755 "$DIR/dropping/jq"

cat > "$DIR/steering/gh" <<'EOF'
#!/bin/sh
S="$FAKE_GH_STATE"
run=$(cat "$S/run" 2>/dev/null || echo 100)
case "$*" in
  "api repos/peel/fiddle-test --jq .default_branch") echo main ;;
  "api repos/peel/fiddle-test/contents/"*) printf '  FIDDLE_TAG: %s\n' "$FIDDLE_CVE_TAG" | base64 ;;
  "api repos/peel/fiddle-test/branches"*) ;;
  "api user"*) echo operator ;;
  "pr list"*"--jq .[].number") [ -f "$S/opened" ] && [ ! -f "$S/closed" ] && echo 7; exit 0 ;;
  "pr list"*"--jq .[0].number") [ -f "$S/opened" ] && echo 7; exit 0 ;;
  "pr close"*) : > "$S/closed"; [ -z "${FAKE_DROP_DIFF:-}" ] || rm -f "$TMPDIR"/live-cve-*.diff ;;
  "run list"*) echo "$run" ;;
  "workflow run"*) echo $((run + 1)) > "$S/run"; : > "$S/opened" ;;
  "run view "*"--json status,conclusion"*) echo "completed success" ;;
  "run view "*"--json event"*) echo pull_request_review ;;
  "run view "*"--log") printf 'Verified %s binary\ndisposition = pull_request #7\n' "$FIDDLE_CVE_TAG" ;;
  "pr view 7 "*"--json author"*) echo fiddle-app ;;
  "pr view 7 "*"--json body"*) echo "Attempts: 2" ;;
  "pr diff"*) if [ -f "$S/reviewed" ]; then echo '+// bumped to clear CVE-2025-30204 (golang-jwt/jwt/v4 before v4.5.2)'; else echo '+require example.com/x v1'; fi ;;
  "pr review"*) : > "$S/reviewed"; echo $((run + 1)) > "$S/run" ;;
  *) echo "fake gh: unexpected call: $*" >&2; exit 99 ;;
esac
EOF
chmod 755 "$DIR/steering/gh"

cat > "$DIR/gh-broken/gh" <<'EOF'
#!/bin/sh
echo "HTTP 401: Bad credentials" >&2
exit 1
EOF
cat > "$DIR/local/cargo" <<'EOF'
#!/bin/sh
BINARIES="fiddle-core fiddle-runtime::factory_lease fiddle-acceptance::factory_concurrent_effect fiddle-acceptance::factory_integrated fiddle-acceptance::factory_budget_profiles fiddle-acceptance::m0_skeleton"
case "$1 $2" in
  "nextest --version") echo "cargo-nextest 0.0.0-fake" ;;
  "-V "*) echo "cargo 0.0.0-fake" ;;
  "metadata "*) printf '{"target_directory":"%s","packages":[{"targets":[{"name":"fiddle_core","doctest":true}]}]}\n' "$FAKE_TARGET" ;;
  "nextest list")
    printf '{"test-count":6,"rust-suites":{'
    sep=""
    for b in $BINARIES; do printf '%s"%s":{"binary-id":"%s","testcases":{"t":{"ignored":false}}}' "$sep" "$b" "$b"; sep=","; done
    printf '}}\n' ;;
  "nextest run")
    mkdir -p "$FAKE_TARGET/nextest/gate"
    failures=0; [ -n "${FAKE_FAIL:-}" ] && failures=1
    {
      printf '<testsuites tests="6" failures="%s" errors="0">\n' "$failures"
      for b in $BINARIES; do
        f=0; [ -n "${FAKE_FAIL:-}" ] && [ "$b" = fiddle-acceptance::m0_skeleton ] && f=1
        printf '<testsuite name="%s" tests="1" failures="%s" errors="0">\n' "$b" "$f"
        if [ "$f" -eq 1 ]; then
          printf '<testcase name="t" classname="%s">\n<failure message="broken"/>\n</testcase>\n' "$b"
        else
          printf '<testcase name="t" classname="%s"/>\n' "$b"
        fi
        printf '</testsuite>\n'
      done
      printf '</testsuites>\n'
    } > "$FAKE_TARGET/nextest/gate/junit.xml"
    echo "Summary [ 0.1s] 6 tests run"
    [ "$failures" -eq 0 ] || exit 100 ;;
  "test --workspace") printf '   Doc-tests fiddle_core\n\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n' ;;
  *) exit 99 ;;
esac
EOF
chmod 755 "$DIR"/*/docker "$DIR"/*/cargo "$DIR"/gh-broken/gh

BASE=/usr/bin:/bin
RUNS=0

run() {
  RUNS=$((RUNS + 1))
  EVIDENCE="$DIR/evidence-$RUNS"
  OUT=$(env -u FIDDLE_GITHUB_TOKEN -u FIDDLE_CVE_TAG -u FIDDLE_CONFINEMENT_IMAGE -u FIDDLE_CVE_REPO "$@" 2>&1)
  RC=$?
}

expect() {
  CHECKED=$((CHECKED + 1))
  local what="$1" code="$2" words="$3"
  [ "$RC" -eq "$code" ] || fail "$what: exited $RC, expected $code: $OUT"
  case "$OUT" in *"$words"*) ;; *) fail "$what: expected '$words' in: $OUT" ;; esac
}

expect_no_full_pass() {
  CHECKED=$((CHECKED + 1))
  case "$OUT" in *"VERIFY: PASS"*) fail "$1: a subset run printed the full PASS verdict: $OUT" ;; esac
}

lane_status() { "$JQ" -r --arg name "$1" '.lanes[] | select(.name == $name) | .status' "$EVIDENCE/evidence.json" 2>/dev/null; }

expect_lane() {
  CHECKED=$((CHECKED + 1))
  local what="$1" name="$2" status="$3" got
  got=$(lane_status "$name")
  [ "$got" = "$status" ] || fail "$what: lane $name is '${got:-absent}', expected $status: $OUT"
}

run env PATH="$DIR/bare:$BASE" bash "$SCRIPT" --frobnicate --evidence "$DIR/evidence-unknown"
expect "an unknown argument refuses" 2 "unknown argument --frobnicate"

run env PATH="$DIR/bare:$BASE" bash "$SCRIPT" --only live
expect "live lanes without --require-live refuse rather than run nothing" 2 "runs nothing without --require-live"

run env PATH="$DIR/bare:$BASE" bash "$SCRIPT" --only local --require-live
expect "a local-only run cannot satisfy --require-live" 2 "cannot satisfy --require-live"

run env PATH="$DIR/bare:$BASE" bash "$SCRIPT" --only local --evidence "$DIR/evidence-local"
expect "a local run with no cargo refuses" 2 "cargo is not on the PATH"

mkdir -p "$DIR/used" && : > "$DIR/used/earlier"
run env PATH="$DIR/bare:$BASE" bash "$SCRIPT" --require-live --only live --evidence "$DIR/used"
expect "a non-empty evidence directory refuses" 2 "is not empty"

run env PATH="$DIR/bare:$BASE" bash "$SCRIPT" --require-live --only live --evidence "$DIR/evidence-$((RUNS + 1))"
expect "no docker, no token: the run is incomplete, not a pass" 3 "VERIFY: INCOMPLETE"
expect_lane "no docker program" live-confinement incomplete
expect_lane "no token" live-cve-steering incomplete
CHECKED=$((CHECKED + 1))
"$JQ" -e '.verdict == "incomplete" and (.lanes | all(.reason != null and .log != null))' "$EVIDENCE/evidence.json" >/dev/null \
  || fail "an incomplete lane must carry its reason and a retained log: $(cat "$EVIDENCE/evidence.json" 2>/dev/null)"
CHECKED=$((CHECKED + 1))
"$JQ" -e --arg head "$(cd "$ROOT" && git rev-parse HEAD)" \
  '.revisions | (.source.head == $head) and has("build") and has("image") and has("schema") and has("corpus")' \
  "$EVIDENCE/evidence.json" >/dev/null || fail "the evidence must record the source, build, image, schema and corpus revisions"

run env PATH="$DIR/no-server:$BASE" bash "$SCRIPT" --require-live --only live --evidence "$DIR/evidence-$((RUNS + 1))"
expect "a docker program with no server is incomplete" 3 "no Docker server answers"

run env PATH="$DIR/docker:$BASE" bash "$SCRIPT" --require-live --only live --evidence "$DIR/evidence-$((RUNS + 1))"
expect "an unset image is incomplete" 3 "FIDDLE_CONFINEMENT_IMAGE is unset"

run env PATH="$DIR/docker:$BASE" FIDDLE_GITHUB_TOKEN="$TOKEN" bash "$SCRIPT" --require-live --only live --evidence "$DIR/evidence-$((RUNS + 1))"
expect "a token without a release tag is incomplete" 3 "FIDDLE_CVE_TAG"
CHECKED=$((CHECKED + 1))
if grep -rqF "$TOKEN" "$EVIDENCE" || printf '%s' "$OUT" | grep -qF "$TOKEN"; then
  fail "the token reached the output or the retained evidence"
fi

run env PATH="$DIR/docker:$BASE" FIDDLE_GITHUB_TOKEN="$TOKEN" FIDDLE_CVE_TAG=v0.0.0-test bash "$SCRIPT" --require-live --only live --evidence "$DIR/evidence-$((RUNS + 1))"
expect "a token and tag without gh is incomplete" 3 "the gh program"

run env PATH="$DIR/passing:$BASE" FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT" --require-live --only live --evidence "$DIR/evidence-$((RUNS + 1))"
expect "one passing live lane beside one incomplete lane is still incomplete" 3 "VERIFY: INCOMPLETE (1 of 2 lanes passed"
expect_lane "the confinement lane that passed" live-confinement pass
CHECKED=$((CHECKED + 1))
grep -q '^test result: ok\. 1 passed; 0 failed' "$EVIDENCE/live-confinement-test.log" 2>/dev/null \
  && "$JQ" -e '.lanes[] | select(.name == "live-confinement") | .counts.raw_log == "live-confinement-test.log"' "$EVIDENCE/evidence.json" >/dev/null \
  || fail "a passing confinement lane must retain the raw test log it names in the evidence"

mkdir -p "$DIR/lane-tmp"
run env PATH="$DIR/dropping:$BASE" TMPDIR="$DIR/lane-tmp" FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT" --require-live --only live --evidence "$DIR/evidence-$((RUNS + 1))"
expect "a passing confinement lane whose raw test log is gone is a failure" 1 "raw test log it names"
expect_lane "the confinement lane with no raw test log" live-confinement fail
expect_no_full_pass "a lane with no raw test log"

run env PATH="$DIR/gh-broken:$BASE" FIDDLE_CONFINEMENT_IMAGE="$PINNED" FIDDLE_GITHUB_TOKEN="$TOKEN" FIDDLE_CVE_TAG=v0.0.0-test \
  bash "$SCRIPT" --require-live --only live --evidence "$DIR/evidence-$((RUNS + 1))"
expect "a live lane that ran and failed is a failure, not incomplete" 1 "VERIFY: FAIL"
expect_lane "the steering lane that ran" live-cve-steering fail
CHECKED=$((CHECKED + 1))
if grep -rqF "$TOKEN" "$EVIDENCE" || printf '%s' "$OUT" | grep -qF "$TOKEN"; then
  fail "the token reached the output or the retained evidence of a lane that ran"
fi

run env PATH="$DIR/local:$BASE" FAKE_TARGET="$DIR/target-$((RUNS + 1))" bash "$SCRIPT" --only local --evidence "$DIR/evidence-$((RUNS + 1))"
expect "a local-only run that passes names itself a subset" 4 "VERIFY: LOCAL PASS (live lanes not run"
expect_no_full_pass "a local-only run"
CHECKED=$((CHECKED + 1))
"$JQ" -e '.verdict == "local_pass" and ([.lanes[] | select(.status != "pass")] | length) == 0 and ([.lanes[] | select(.name | startswith("live-"))] | length) == 0' \
  "$EVIDENCE/evidence.json" >/dev/null || fail "a local-only pass must record local_pass with no live lane: $(cat "$EVIDENCE/evidence.json" 2>/dev/null)"
expect_lane "the race lane of a local-only run" git-races pass

run env PATH="$DIR/local:$BASE" FAKE_TARGET="$DIR/target-$((RUNS + 1))" bash "$SCRIPT" --evidence "$DIR/evidence-$((RUNS + 1))"
expect "a run without --require-live that passes names itself a subset" 4 "VERIFY: LOCAL PASS (live lanes not run"
expect_no_full_pass "a run without --require-live"
expect_lane "a live lane that was not required" live-confinement not_required

run env PATH="$DIR/local:$BASE" FAKE_TARGET="$DIR/target-$((RUNS + 1))" FAKE_FAIL=1 bash "$SCRIPT" --only local --evidence "$DIR/evidence-$((RUNS + 1))"
expect "a local-only run with a failing test fails" 1 "VERIFY: FAIL"
expect_lane "the legacy lane holding the failure" legacy-acceptance fail

mkdir -p "$DIR/gh-state-kept"
run env PATH="$DIR/steering:$BASE" FAKE_GH_STATE="$DIR/gh-state-kept" FIDDLE_GITHUB_TOKEN="$TOKEN" FIDDLE_CVE_TAG=v0.0.0-test \
  bash "$SCRIPT" --require-live --only live --evidence "$DIR/evidence-$((RUNS + 1))"
expect "a steering lane that passes beside an incomplete confinement lane is incomplete" 3 "VERIFY: INCOMPLETE (1 of 2 lanes passed"
expect_lane "the steering lane that kept its raw outcomes" live-cve-steering pass
CHECKED=$((CHECKED + 1))
grep -q '^+require' "$EVIDENCE/live-cve-steering-raw/live-cve-before.diff" 2>/dev/null \
  && grep -q 'bumped to clear' "$EVIDENCE/live-cve-steering-raw/live-cve-after.diff" 2>/dev/null \
  && "$JQ" -e '.lanes[] | select(.name == "live-cve-steering") | .counts
      | .before_diff == "live-cve-steering-raw/live-cve-before.diff"
        and .after_diff == "live-cve-steering-raw/live-cve-after.diff"
        and .runs == ["101", "102"]' "$EVIDENCE/evidence.json" >/dev/null \
  || fail "a passing steering lane must keep both diffs and both run ids: $(cat "$EVIDENCE/evidence.json" 2>/dev/null)"
CHECKED=$((CHECKED + 1))
if grep -rqF "$TOKEN" "$EVIDENCE" || printf '%s' "$OUT" | grep -qF "$TOKEN"; then
  fail "the token reached the output or the retained steering evidence"
fi

mkdir -p "$DIR/gh-state-dropped"
run env PATH="$DIR/steering:$BASE" FAKE_GH_STATE="$DIR/gh-state-dropped" FAKE_DROP_DIFF=1 FIDDLE_GITHUB_TOKEN="$TOKEN" FIDDLE_CVE_TAG=v0.0.0-test \
  bash "$SCRIPT" --require-live --only live --evidence "$DIR/evidence-$((RUNS + 1))"
expect "a steering lane that passes without its diffs is a failure" 1 "raw outcomes are not all retained"
expect_lane "the steering lane whose diffs are gone" live-cve-steering fail
expect_no_full_pass "a steering lane whose diffs are gone"

LANE="$ROOT/scripts/live-cve-steering.sh"
DEFAULTS=$(env -u FIDDLE_CVE_DIRECTION -u FIDDLE_CVE_EXPECT bash -c '
  eval "$(sed -n "/^DIRECTION=/,/}\"\$/p; /^EXPECT_IN_DIFF=/p" "$1")"
  printf "%s\n---\n%s\n" "$DIRECTION" "$EXPECT_IN_DIFF"
' _ "$LANE")
ASKED=${DEFAULTS%%$'\n---\n'*}
WANTED=${DEFAULTS##*$'\n---\n'}
CHECKED=$((CHECKED + 1))
case "$ASKED" in
  *'directly above the `require` line'*) ;;
  *) fail "the default direction must name the single \`require\` line the testbed go.mod has: $ASKED" ;;
esac
CHECKED=$((CHECKED + 1))
case "$ASKED" in
  *'`require` block'*) fail "the default direction still names a \`require\` block the testbed go.mod does not have: $ASKED" ;;
esac
CHECKED=$((CHECKED + 1))
case "$ASKED" in
  *"$WANTED"*) ;;
  *) fail "the lane's success check '$WANTED' is not the line its direction asks for: $ASKED" ;;
esac

[ "$CHECKED" -eq "$EXPECTED" ] || { echo "test-verify-factory-observed: ran $CHECKED of $EXPECTED checks" >&2; exit 2; }
[ "$FAILED" -eq 0 ] || exit 1
echo "test-verify-factory-observed: $EXPECTED of $EXPECTED checks passed"
