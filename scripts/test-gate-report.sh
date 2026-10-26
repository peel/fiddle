#!/usr/bin/env bash
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PASS=0; FAIL=0; CASES=0

begin() {
  CASES=$((CASES+1)); echo "$1"
}

assert_exit() {
  local desc="$1" expected="$2" actual="$3"
  if [ "$expected" = "$actual" ]; then
    PASS=$((PASS+1)); echo "  PASS: $desc"
  else
    FAIL=$((FAIL+1)); echo "  FAIL: $desc (expected exit $expected, got $actual)"
  fi
}

assert_contains() {
  local desc="$1" needle="$2" haystack="$3"
  if [[ "$haystack" == *"$needle"* ]]; then
    PASS=$((PASS+1)); echo "  PASS: $desc"
  else
    FAIL=$((FAIL+1)); echo "  FAIL: $desc (expected to find '$needle' in:)"
    printf '%s\n' "$haystack" | sed 's/^/    /'
  fi
}

assert_absent() {
  local desc="$1" needle="$2" haystack="$3"
  if [[ "$haystack" != *"$needle"* ]]; then
    PASS=$((PASS+1)); echo "  PASS: $desc"
  else
    FAIL=$((FAIL+1)); echo "  FAIL: $desc (found '$needle', which should not be there)"
  fi
}

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

fixture() {
  local name="$1"
  DIR="$WORK/$name"
  mkdir -p "$DIR"
  printf '%s' "" > "$DIR/test.log"
}

enumerate() {
  : > "$DIR/enumerated"
  : > "$DIR/targets.json"
  for exe in "$@"; do
    printf '{"reason":"compiler-artifact","profile":{"test":true},"executable":"/repo/target/debug/deps/%s"}\n' \
      "$exe" >> "$DIR/targets.json"
  done
  printf '{"reason":"compiler-artifact","profile":{"test":false},"executable":"/repo/target/debug/libfiddle_core.rlib"}\n' \
    >> "$DIR/targets.json"
}

doctest_packages() {
  local entries=""
  for name in "$@"; do
    [ -n "$entries" ] && entries="$entries,"
    entries="$entries{\"name\":\"${name//_/-}\",\"targets\":[{\"name\":\"$name\",\"kind\":[\"lib\"],\"doctest\":true}]}"
  done
  printf '{"packages":[%s]}\n' "$entries" > "$DIR/metadata.json"
}

lane() {
  printf '     Running %s (target/debug/deps/%s)\n' "$1" "$2" >> "$DIR/test.log"
}

doc_lane() {
  printf '   Doc-tests %s\n' "$1" >> "$DIR/test.log"
}

result_ok() {
  printf 'test result: ok. %s passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n' "$1" >> "$DIR/test.log"
}

result_failed() {
  printf 'test result: FAILED. %s passed; %s failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n' "$1" "$2" >> "$DIR/test.log"
}

nx_fixture() {
  fixture "$1"
  rm -f "$DIR/test.log"
  echo nextest > "$DIR/runner"
  : > "$DIR/doc.log"
  : > "$DIR/doc-enumerated"
  printf '{"packages":[]}\n' > "$DIR/metadata.json"
}

nx_list() {
  : > "$DIR/listed"
  printf '%s\n' "$@" | jq -R -s '
    split("\n") | map(select(length > 0) | split(" ")) as $rows
    | { "test-count": ([$rows[] | select(length > 1)] | length),
        "rust-suites": (reduce $rows[] as $r ({};
          .[$r[0]] |= ((. // {"binary-id": $r[0], "status": "listed", "testcases": {}})
            | if ($r | length) > 1 then .testcases[$r[1]] = {"ignored": ($r[2] == "ignored"), "filter-match": {"status": "matches"}} else . end))) }
  ' > "$DIR/nextest-list.json"
}

nx_junit() {
  printf '%s\n' "$@" | awk '
    NF == 0 { next }
    { suite[NR] = $1; name[NR] = $2; st[NR] = $3; n = NR; if (!($1 in seen)) { seen[$1] = 1; order[++k] = $1 }
      cnt[$1]++; if ($3 == "fail") { fl[$1]++; tf++ } ; total++ }
    END {
      print "<?xml version=\"1.0\" encoding=\"UTF-8\"?>"
      printf "<testsuites name=\"nextest-run\" tests=\"%d\" failures=\"%d\" errors=\"0\" time=\"1.0\">\n", total, tf
      for (j = 1; j <= k; j++) {
        b = order[j]
        printf "    <testsuite name=\"%s\" tests=\"%d\" disabled=\"0\" errors=\"0\" failures=\"%d\">\n", b, cnt[b], fl[b] + 0
        for (i = 1; i <= n; i++) if (suite[i] == b) {
          printf "        <testcase name=\"%s\" classname=\"%s\" time=\"0.01\">\n", name[i], b
          if (st[i] == "fail") printf "            <failure message=\"thread &apos;%s&apos; panicked\" type=\"test failure\">left: &lt;1&gt;\n  right: 2</failure>\n", name[i]
          if (st[i] == "skipped") printf "            <skipped/>\n"
          printf "        </testcase>\n"
        }
        printf "    </testsuite>\n"
      }
      print "</testsuites>"
    }' > "$DIR/junit.xml"
}

nx_doc() {
  doctest_packages "$@"
  for name in "$@"; do
    printf '   Doc-tests %s\n' "$name" >> "$DIR/doc.log"
    printf 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n' >> "$DIR/doc.log"
  done
}

run() {
  RC=0
  OUT=$("$SCRIPT_DIR/gate-report.sh" "$DIR" 2>&1) || RC=$?
}

begin "Test 1: a complete green run reports every lane against the enumerated total"
fixture complete-green
enumerate fiddle_core-1111 binary_repair-2222
doctest_packages fiddle_core
lane "unittests src/lib.rs" fiddle_core-1111; result_ok 40
lane "tests/binary_repair.rs" binary_repair-2222; result_ok 12
doc_lane fiddle_core; result_ok 2
run
assert_exit "complete green -> exit 0" 0 "$RC"
assert_contains "TOTALS names the run and the total" "TOTALS: 54 passed, 0 failed, 0 ignored, 3 of 3 binaries" "$OUT"
assert_absent "no INCOMPLETE banner on a complete run" "INCOMPLETE" "$OUT"

begin "Test 2: the truncated red run the gate used to report as a denominator"
fixture truncated-red
enumerate binary_repair-2222222222222222 capability_selection-3333333333333333 cve_mitigation-4444444444444444 recovery_replay-5555555555555555
doctest_packages fiddle_core
lane "tests/binary_repair.rs" binary_repair-2222222222222222; result_ok 12
lane "tests/capability_selection.rs" capability_selection-3333333333333333; result_ok 86
lane "tests/cve_mitigation.rs" cve_mitigation-4444444444444444; result_failed 0 14
printf 'error: test failed, to rerun pass `-p fiddle-acceptance --test cve_mitigation`\n' >> "$DIR/test.log"
run
assert_exit "truncated red -> exit 1" 1 "$RC"
assert_contains "TOTALS carries the shortfall, not a bare count" "3 of 5 binaries" "$OUT"
assert_contains "says the run is incomplete" "INCOMPLETE: 3 of 5 test binaries reported a result." "$OUT"
assert_contains "refuses to let TOTALS read as coverage" "not what this workspace covers" "$OUT"
assert_contains "names the lane that never ran without its cargo hash" "  recovery_replay" "$OUT"
assert_contains "names the doc-test lane that never ran" "doc:fiddle_core" "$OUT"
assert_absent "does not list a lane that did run" "binary_repair" "${OUT#*NOT REACHED}"
assert_contains "still names the failing lane" "!! cve_mitigation" "$OUT"

begin "Test 3: a complete red run reports failures without an incompleteness banner"
fixture complete-red
enumerate fiddle_core-1111 cve_mitigation-4444
doctest_packages fiddle_core
lane "unittests src/lib.rs" fiddle_core-1111; result_ok 40
lane "tests/cve_mitigation.rs" cve_mitigation-4444; result_failed 0 14
doc_lane fiddle_core; result_ok 2
run
assert_exit "complete red -> exit 1" 1 "$RC"
assert_contains "TOTALS shows full coverage" "3 of 3 binaries" "$OUT"
assert_absent "no INCOMPLETE banner" "INCOMPLETE" "$OUT"
assert_contains "attributes the failure to the right lane" "!! cve_mitigation" "$OUT"
assert_contains "attributes the passing lane to the right row" "unit:src/lib" "$OUT"

begin "Test 4: a result line following no header is an attribution failure, not a row"
fixture orphan-result
enumerate fiddle_core-1111
doctest_packages fiddle_core
result_ok 40
lane "unittests src/lib.rs" fiddle_core-1111; result_ok 40
doc_lane fiddle_core; result_ok 2
run
assert_exit "orphan result -> exit 3" 3 "$RC"
assert_contains "says the report is unreliable" "REPORT UNRELIABLE" "$OUT"
assert_contains "says why the table cannot be trusted" "attributes them to the wrong lane" "$OUT"

begin "Test 5: with no enumeration the count is declared unknown rather than complete"
fixture no-enumeration
lane "tests/binary_repair.rs" binary_repair-2222; result_ok 12
printf 'error: could not compile `fiddle-core` (lib test)\n' > "$DIR/targets.log"
run
assert_exit "no enumeration -> exit 1" 1 "$RC"
assert_contains "TOTALS refuses to imply a total" "1 binaries of an unknown total" "$OUT"
assert_contains "says coverage is unknown" "COVERAGE UNKNOWN" "$OUT"
assert_contains "quotes why the enumeration failed" "could not compile" "$OUT"

begin "Test 6: a binary that starts and produces no result is distinguished from one never reached"
fixture started-no-result
enumerate fiddle_core-1111 crasher-6666
doctest_packages fiddle_core
lane "unittests src/lib.rs" fiddle_core-1111; result_ok 40
lane "tests/crasher.rs" crasher-6666
printf 'error: test failed, to rerun pass `-p fiddle-core --test crasher`\n' >> "$DIR/test.log"
doc_lane fiddle_core; result_ok 2
run
assert_exit "started but no result -> exit 1" 1 "$RC"
assert_contains "says the run is incomplete" "INCOMPLETE: 2 of 3" "$OUT"
assert_contains "names the shortfall as a crash, not a skipped lane" "no test result line at all" "$OUT"
assert_absent "does not claim the lane was never reached" "NOT REACHED" "$OUT"

begin "Test 7: shell-hook noise before cargo output creates no phantom lane"
fixture devenv-noise
enumerate fiddle_core-1111
doctest_packages fiddle_core
{
  printf 'Running tasks     devenv:enterShell\n'
  printf 'Running           devenv:files:cleanup\n'
  printf 'Running           devenv:enterTest\n'
} > "$DIR/test.log"
lane "unittests src/lib.rs" fiddle_core-1111; result_ok 40
doc_lane fiddle_core; result_ok 2
run
assert_exit "devenv noise -> exit 0" 0 "$RC"
assert_contains "counts only the real lanes" "2 of 2 binaries" "$OUT"
assert_absent "no devenv lane in the table" "devenv" "$OUT"

begin "Test 8: a missing test log measures nothing and says so"
fixture missing-log
rm -f "$DIR/test.log"
run
assert_exit "missing test log -> exit 3" 3 "$RC"
assert_contains "says it measured nothing" "measured nothing" "$OUT"

begin "Test 9: a log directory that does not exist is an input error"
DIR="$WORK/does-not-exist"
run
assert_exit "missing log dir -> exit 2" 2 "$RC"

begin "Test 10: a coloured log reports exactly what the same log without colour reports"
fixture plain-lanes
enumerate fiddle_core-1111 binary_repair-2222
doctest_packages fiddle_core
lane "unittests src/lib.rs" fiddle_core-1111; result_ok 40
lane "tests/binary_repair.rs" binary_repair-2222; result_ok 12
doc_lane fiddle_core; result_ok 2
run
PLAIN_OUT="$OUT"; PLAIN_RC="$RC"

fixture coloured-lanes
enumerate fiddle_core-1111 binary_repair-2222
doctest_packages fiddle_core
printf '\033[1m\033[92m     Running\033[0m unittests src/lib.rs (target/debug/deps/fiddle_core-1111)\n' >> "$DIR/test.log"
result_ok 40
printf '\033[1m\033[92m     Running\033[0m tests/binary_repair.rs (target/debug/deps/binary_repair-2222)\n' >> "$DIR/test.log"
result_ok 12
printf '\033[1m\033[92m   Doc-tests\033[0m fiddle_core\n' >> "$DIR/test.log"
result_ok 2
run

assert_exit "coloured lanes -> exit 0" 0 "$RC"
assert_exit "the plain control also passes" 0 "$PLAIN_RC"
assert_contains "TOTALS counts every lane" "TOTALS: 54 passed, 0 failed, 0 ignored, 3 of 3 binaries" "$OUT"
assert_contains "names the unit lane, not a question mark" "  unit:src/lib" "$OUT"
assert_contains "names the integration lane" "  binary_repair" "$OUT"
assert_absent "no orphan row survives" "?" "$OUT"
assert_absent "the report is not refused" "REPORT UNRELIABLE" "$OUT"
if [ "$OUT" = "$PLAIN_OUT" ]; then
  PASS=$((PASS+1)); echo "  PASS: colour changes nothing in the report"
else
  FAIL=$((FAIL+1)); echo "  FAIL: colour changes the report"
  printf 'coloured:\n%s\nplain:\n%s\n' "$OUT" "$PLAIN_OUT" | sed 's/^/    /'
fi

GREEN_LIST=("fiddle-core a_lease_is_held" "fiddle-core a_lease_expires" "fiddle-runtime::factory_lease only_the_owner_renews" "fiddle-cli::smoke reaches_a_real_site ignored" "fiddle-macros")
GREEN_JUNIT=("fiddle-core a_lease_is_held pass" "fiddle-core a_lease_expires pass" "fiddle-runtime::factory_lease only_the_owner_renews pass")

begin "Test 11: a nextest run where every listed test ran and passed"
nx_fixture nx-green
nx_list "${GREEN_LIST[@]}"
nx_junit "${GREEN_JUNIT[@]}"
nx_doc fiddle_core fiddle_macros
run
assert_exit "nextest green -> exit 0" 0 "$RC"
assert_contains "TOTALS keeps its form and adds the doc-tests" "TOTALS: 5 passed, 0 failed, 1 ignored, 4 of 4 binaries" "$OUT"
assert_contains "the doc-tests are stated on their own" "of which doc-tests: 2 passed, 0 failed, 0 ignored, 2 of 2 crates" "$OUT"
assert_contains "the nextest denominator is the listing" "3 of 3 listed tests ran, 1 listed ignored; 4 listed binaries, 2 hold no test to run" "$OUT"
assert_contains "a binary with only ignored tests is named, not counted as reported" "no test to run: fiddle-cli::smoke" "$OUT"
assert_contains "a binary with no test at all is named" "no test to run: fiddle-macros" "$OUT"
assert_absent "no refusal on a complete run" "REPORT" "$OUT"
assert_absent "no INCOMPLETE banner" "INCOMPLETE" "$OUT"

begin "Test 12: a missing JUnit result is refused, never read as a pass"
nx_fixture nx-no-junit
nx_list "${GREEN_LIST[@]}"
nx_doc fiddle_core fiddle_macros
run
assert_exit "missing JUnit -> exit 3" 3 "$RC"
assert_contains "says the run measured nothing" "no JUnit result" "$OUT"
assert_absent "prints no TOTALS" "TOTALS" "$OUT"

begin "Test 13: an empty JUnit result is refused"
nx_fixture nx-empty-junit
nx_list "${GREEN_LIST[@]}"
: > "$DIR/junit.xml"
nx_doc fiddle_core fiddle_macros
run
assert_exit "empty JUnit -> exit 3" 3 "$RC"
assert_absent "prints no TOTALS" "TOTALS" "$OUT"

begin "Test 14: a JUnit result cut off before its end is refused"
nx_fixture nx-truncated-junit
nx_list "${GREEN_LIST[@]}"
nx_junit "${GREEN_JUNIT[@]}"
head -n 5 "$DIR/junit.xml" > "$DIR/junit.cut" && mv "$DIR/junit.cut" "$DIR/junit.xml"
nx_doc fiddle_core fiddle_macros
run
assert_exit "truncated JUnit -> exit 3" 3 "$RC"
assert_contains "says the result is not complete" "not one complete result" "$OUT"

begin "Test 15: a listed binary that never reported is refused and named"
nx_fixture nx-binary-absent
nx_list "${GREEN_LIST[@]}"
nx_junit "fiddle-core a_lease_is_held pass" "fiddle-core a_lease_expires pass"
nx_doc fiddle_core fiddle_macros
run
assert_exit "absent binary -> exit 3" 3 "$RC"
assert_contains "TOTALS carries the shortfall" "3 of 4 binaries" "$OUT"
assert_contains "names the binary that never reported" "  fiddle-runtime::factory_lease" "${OUT#*BINARIES NOT REPORTED}"
assert_absent "does not name a binary that reported" "fiddle-core" "${OUT#*BINARIES NOT REPORTED}"
assert_contains "refuses the run" "REPORT REFUSED" "$OUT"

begin "Test 16: a listed test that did not run is refused even when its binary reported"
nx_fixture nx-test-absent
nx_list "${GREEN_LIST[@]}"
nx_junit "fiddle-core a_lease_is_held pass" "fiddle-runtime::factory_lease only_the_owner_renews pass"
nx_doc fiddle_core fiddle_macros
run
assert_exit "absent test -> exit 3" 3 "$RC"
assert_contains "every binary still reported" "4 of 4 binaries" "$OUT"
assert_contains "counts the test shortfall" "2 of 3 listed tests appear in the result" "$OUT"
assert_contains "names the test that did not run" "fiddle-core a_lease_expires" "${OUT#*LISTED TESTS NOT RUN}"
assert_absent "does not name a test that ran" "a_lease_is_held" "${OUT#*LISTED TESTS NOT RUN}"

begin "Test 17: a test the JUnit marks skipped did not run"
nx_fixture nx-skipped
nx_list "${GREEN_LIST[@]}"
nx_junit "fiddle-core a_lease_is_held pass" "fiddle-core a_lease_expires skipped" "fiddle-runtime::factory_lease only_the_owner_renews pass"
nx_doc fiddle_core fiddle_macros
run
assert_exit "skipped test -> exit 3" 3 "$RC"
assert_contains "names the skipped test" "fiddle-core a_lease_expires" "${OUT#*LISTED TESTS SKIPPED}"

begin "Test 18: a failing test fails the gate and is named under its binary"
nx_fixture nx-red
nx_list "${GREEN_LIST[@]}"
nx_junit "fiddle-core a_lease_is_held pass" "fiddle-core a_lease_expires fail" "fiddle-runtime::factory_lease only_the_owner_renews pass"
nx_doc fiddle_core fiddle_macros
run
assert_exit "failing test -> exit 1" 1 "$RC"
assert_contains "TOTALS counts the failure over a complete run" "TOTALS: 4 passed, 1 failed, 1 ignored, 4 of 4 binaries" "$OUT"
assert_contains "names the failing binary" "!! fiddle-core" "$OUT"
assert_contains "names the failing test" "       a_lease_expires" "$OUT"
assert_absent "a complete red run is not refused" "REPORT" "$OUT"

begin "Test 19: a failing doc-test fails the gate"
nx_fixture nx-doc-red
nx_list "${GREEN_LIST[@]}"
nx_junit "${GREEN_JUNIT[@]}"
doctest_packages fiddle_core fiddle_macros
printf '   Doc-tests fiddle_core\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n' >> "$DIR/doc.log"
printf '   Doc-tests fiddle_macros\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n' >> "$DIR/doc.log"
run
assert_exit "failing doc-test -> exit 1" 1 "$RC"
assert_contains "names the failing doc lane" "!! doc:fiddle_core" "$OUT"
assert_contains "TOTALS counts it" "TOTALS: 3 passed, 1 failed, 1 ignored, 4 of 4 binaries" "$OUT"

begin "Test 20: a doc-test crate that never reported is refused"
nx_fixture nx-doc-absent
nx_list "${GREEN_LIST[@]}"
nx_junit "${GREEN_JUNIT[@]}"
nx_doc fiddle_core
doctest_packages fiddle_core fiddle_macros
run
assert_exit "absent doc crate -> exit 3" 3 "$RC"
assert_contains "names the doc crate" "doc:fiddle_macros" "${OUT#*DOC-TEST CRATES NOT REPORTED}"

begin "Test 21: a result the listing never named is refused as over-counted"
nx_fixture nx-unlisted
nx_list "${GREEN_LIST[@]}"
nx_junit "${GREEN_JUNIT[@]}" "fiddle-core a_test_nobody_listed pass"
nx_doc fiddle_core fiddle_macros
run
assert_exit "unlisted test -> exit 3" 3 "$RC"
assert_contains "says the listing is not the denominator" "OVER-COUNTED" "$OUT"
assert_contains "names the unlisted test" "a_test_nobody_listed" "$OUT"

begin "Test 22: a JUnit header that disagrees with its cases is refused"
nx_fixture nx-header-lies
nx_list "${GREEN_LIST[@]}"
nx_junit "${GREEN_JUNIT[@]}"
sed 's/<testsuites name="nextest-run" tests="3" failures="0"/<testsuites name="nextest-run" tests="3" failures="1"/' "$DIR/junit.xml" > "$DIR/junit.lie" && mv "$DIR/junit.lie" "$DIR/junit.xml"
nx_doc fiddle_core fiddle_macros
run
assert_exit "header disagreement -> exit 3" 3 "$RC"
assert_contains "says which counts disagree" "header counts 1 failures" "$OUT"

begin "Test 23: a test reported twice is refused, so a pass cannot hide a failure"
nx_fixture nx-duplicate
nx_list "${GREEN_LIST[@]}"
nx_junit "${GREEN_JUNIT[@]}" "fiddle-core a_lease_expires fail"
nx_doc fiddle_core fiddle_macros
run
assert_exit "duplicate case -> exit 3" 3 "$RC"
assert_contains "names the duplication" "more than once" "$OUT"

begin "Test 24: with no listing nothing can be checked, so the report refuses"
nx_fixture nx-no-listing
nx_junit "${GREEN_JUNIT[@]}"
nx_doc fiddle_core fiddle_macros
printf 'error: could not compile `fiddle-core` (lib test)\n' > "$DIR/list.log"
run
assert_exit "no listing -> exit 3" 3 "$RC"
assert_contains "quotes why the listing failed" "could not compile" "$OUT"
assert_absent "prints no TOTALS" "TOTALS" "$OUT"

begin "Test 25: a listing with nothing to run cannot pass, even with a matching empty result"
nx_fixture nx-nothing-to-run
nx_list "fiddle-cli::smoke reaches_a_real_site ignored" "fiddle-macros"
printf '<?xml version="1.0" encoding="UTF-8"?>\n<testsuites name="nextest-run" tests="0" failures="0" errors="0" time="0.0">\n</testsuites>\n' > "$DIR/junit.xml"
nx_doc fiddle_macros
run
assert_exit "nothing to run -> exit 3" 3 "$RC"
assert_contains "says coverage is unknown" "COVERAGE UNKNOWN" "$OUT"

begin "Test 26: a runner the report does not know is an input error"
nx_fixture nx-unknown-runner
echo cargo-test-v2 > "$DIR/runner"
run
assert_exit "unknown runner -> exit 2" 2 "$RC"

begin "Test 27: a setup script nextest reports as a suite is not counted as a test"
nx_fixture nx-setup-pass
nx_list "${GREEN_LIST[@]}"
nx_junit "@setup-script:acceptance-fixtures acceptance-fixtures pass" "${GREEN_JUNIT[@]}"
nx_doc fiddle_core fiddle_macros
run
assert_exit "passing setup script -> exit 0" 0 "$RC"
assert_contains "TOTALS counts only tests" "TOTALS: 5 passed, 0 failed, 1 ignored, 4 of 4 binaries" "$OUT"
assert_contains "the setup script is stated on its own" "setup scripts: 1 passed, 0 failed of 1" "$OUT"
assert_absent "the setup script is not over-counted" "OVER-COUNTED" "$OUT"

begin "Test 28: a failed setup script is named, and the tests it kept from running are refused"
nx_fixture nx-setup-fail
nx_list "${GREEN_LIST[@]}"
nx_junit "@setup-script:acceptance-fixtures acceptance-fixtures fail"
nx_doc fiddle_core fiddle_macros
run
assert_exit "failed setup script -> exit 3" 3 "$RC"
assert_contains "names the failed setup script" "!! @setup-script:acceptance-fixtures" "$OUT"
assert_contains "states it" "setup scripts: 0 passed, 1 failed of 1" "$OUT"
assert_contains "refuses the run" "REPORT REFUSED" "$OUT"

EXPECTED_CASES=28
echo ""
echo "Results: $PASS passed, $FAIL failed, $((PASS + FAIL)) assertions in $CASES of $EXPECTED_CASES cases"
[ "$CASES" -eq "$EXPECTED_CASES" ] || { echo "INCOMPLETE: $CASES of $EXPECTED_CASES cases ran"; exit 2; }
[ "$FAIL" -eq 0 ] || exit 1
