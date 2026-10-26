#!/usr/bin/env bash
set -uo pipefail
export LC_ALL=C

LOG_DIR="${1:-}"
if [ -z "$LOG_DIR" ] || [ ! -d "$LOG_DIR" ]; then
  echo "usage: gate-report-nextest.sh <log-dir>" >&2
  exit 2
fi

refuse() {
  echo
  printf '%s\n' "$@"
  echo "Do not quote any count from this run. Logs kept at: $LOG_DIR"
  exit 3
}

LIST="$LOG_DIR/nextest-list.json"
JUNIT="$LOG_DIR/junit.xml"
DOC_LOG="$LOG_DIR/doc.log"
META="$LOG_DIR/metadata.json"

[ -f "$LOG_DIR/listed" ] && [ -s "$LIST" ] \
  || refuse "REPORT UNRELIABLE: nextest listed no tests, so no binary or test can be checked against a complete run." \
            "$(tail -5 "$LOG_DIR/list.log" 2>/dev/null)"
jq -e '(."rust-suites" | type == "object" and length > 0) and (."test-count" | type == "number")' "$LIST" >/dev/null 2>&1 \
  || refuse "REPORT UNRELIABLE: $LIST is not a nextest listing with at least one binary."

[ -f "$LOG_DIR/doc-enumerated" ] && jq -e '.packages | type == "array"' "$META" >/dev/null 2>&1 \
  || refuse "REPORT UNRELIABLE: cargo metadata did not enumerate the doc-test crates, so their total is unknown."

[ -s "$JUNIT" ] || refuse "REPORT UNRELIABLE: no JUnit result at $JUNIT, so this run measured nothing."
[ -f "$DOC_LOG" ] || refuse "REPORT UNRELIABLE: no doc-test log at $DOC_LOG, so the doc-tests measured nothing."

EXPECTED_TESTS="$LOG_DIR/expected-tests"
EXPECTED_BINS="$LOG_DIR/expected-binaries"
EMPTY_BINS="$LOG_DIR/binaries-with-no-test"
OBSERVED="$LOG_DIR/observed-tests"
OBSERVED_TESTS="$LOG_DIR/observed-test-names"
OBSERVED_BINS="$LOG_DIR/observed-binaries"
EXPECTED_DOCS="$LOG_DIR/expected-doc-lanes"
OBSERVED_DOCS="$LOG_DIR/observed-doc-lanes"

jq -r '."rust-suites"[] | ."binary-id" as $b | .testcases | to_entries[] | select(.value.ignored | not) | "\($b)\t\(.key)"' "$LIST" \
  | LC_ALL=C sort > "$EXPECTED_TESTS"
cut -f1 "$EXPECTED_TESTS" | LC_ALL=C sort -u > "$EXPECTED_BINS"
jq -r '."rust-suites"[] | select([.testcases[] | select(.ignored | not)] | length == 0) | ."binary-id"' "$LIST" \
  | LC_ALL=C sort > "$EMPTY_BINS"
LISTED_BINS=$(jq -r '."rust-suites" | length' "$LIST")
LISTED_TESTS=$(jq -r '[."rust-suites"[] | .testcases[]] | length' "$LIST")
LIST_IGNORED=$(jq -r '[."rust-suites"[] | .testcases[] | select(.ignored)] | length' "$LIST")
TEST_COUNT=$(jq -r '."test-count"' "$LIST")
EXPECTED_N=$(wc -l < "$EXPECTED_TESTS" | tr -d ' ')
EXPECTED_BIN_N=$(wc -l < "$EXPECTED_BINS" | tr -d ' ')
EMPTY_N=$(wc -l < "$EMPTY_BINS" | tr -d ' ')

[ "$LISTED_TESTS" = "$TEST_COUNT" ] \
  || refuse "REPORT UNRELIABLE: the listing names $LISTED_TESTS tests but says it holds $TEST_COUNT."
[ $((EXPECTED_BIN_N + EMPTY_N)) -eq "$LISTED_BINS" ] \
  || refuse "REPORT UNRELIABLE: $EXPECTED_BIN_N binaries with tests and $EMPTY_N without do not add up to the $LISTED_BINS listed."

awk '
  function attr(line, key,    m) {
    if (match(line, " " key "=\"[^\"]*\"") == 0) return "\001"
    m = substr(line, RSTART + length(key) + 3, RLENGTH - length(key) - 4)
    gsub(/&lt;/, "<", m); gsub(/&gt;/, ">", m); gsub(/&quot;/, "\"", m); gsub(/&apos;/, "\047", m); gsub(/&amp;/, "\\&", m)
    return m
  }
  function close_case() {
    if (incase) { print "T\t" suite "\t" cname "\t" status; incase = 0 }
  }
  /<testsuites[ >]/ {
    head++
    print "H\t" attr($0, "tests") "\t" attr($0, "failures") "\t" attr($0, "errors")
  }
  /<testsuite[ >]/ {
    close_case()
    suite = attr($0, "name")
    print "S\t" suite "\t" attr($0, "tests") "\t" attr($0, "failures") "\t" attr($0, "errors")
  }
  /<testcase[ >]/ {
    close_case()
    if (suite == "" || attr($0, "classname") != suite) bad++
    cname = attr($0, "name"); status = "pass"; incase = 1
    if ($0 ~ /<testcase[^>]*\/>/) close_case()
  }
  incase && /<(failure|error|flakyFailure|rerunFailure|rerunError|flakyError)[ >\/]/ { status = "fail" }
  incase && /<skipped[ >\/]/ && status != "fail" { status = "skipped" }
  /<\/testcase>/ { close_case() }
  /<\/testsuites>/ { closed++ }
  END {
    close_case()
    print "E\t" head + 0 "\t" closed + 0 "\t" bad + 0
  }
' "$JUNIT" > "$OBSERVED.raw" 2>/dev/null \
  || refuse "REPORT UNRELIABLE: the JUnit result at $JUNIT could not be read."

read -r _ HEADS CLOSED MISFILED < <(grep '^E' "$OBSERVED.raw")
[ "${HEADS:-0}" = "1" ] && [ "${CLOSED:-0}" = "1" ] \
  || refuse "REPORT UNRELIABLE: $JUNIT has ${HEADS:-0} <testsuites> openings and ${CLOSED:-0} closings, so it is not one complete result."
[ "${MISFILED:-0}" = "0" ] \
  || refuse "REPORT UNRELIABLE: $MISFILED test cases in $JUNIT sit outside the suite they name."

read -r _ H_TESTS H_FAIL H_ERR < <(grep '^H' "$OBSERVED.raw")
case "$H_TESTS$H_FAIL$H_ERR" in *[!0-9]*|"") refuse "REPORT UNRELIABLE: the <testsuites> header in $JUNIT carries no tests, failures or errors count." ;; esac

SETUP="$LOG_DIR/setup-scripts"
awk -F'\t' '$1 == "T" { print $2 "\t" $3 "\t" $4 }' "$OBSERVED.raw" | LC_ALL=C sort > "$OBSERVED.all"
ALL_CASES=$(wc -l < "$OBSERVED.all" | tr -d ' ')
ALL_FAIL=$(awk -F'\t' '$3 == "fail"' "$OBSERVED.all" | wc -l | tr -d ' ')
SUITE_SUM=$(awk -F'\t' '$1 == "S" { n += $3 } END { print n + 0 }' "$OBSERVED.raw")

[ "$ALL_CASES" = "$H_TESTS" ] && [ "$ALL_CASES" = "$SUITE_SUM" ] \
  || refuse "REPORT UNRELIABLE: $JUNIT holds $ALL_CASES test cases, its suites declare $SUITE_SUM and its header $H_TESTS."
[ "$ALL_FAIL" = "$((H_FAIL + H_ERR))" ] \
  || refuse "REPORT UNRELIABLE: $JUNIT marks $ALL_FAIL test cases failed but its header counts $H_FAIL failures and $H_ERR errors."

awk -F'\t' 'index($1, "@setup-script:") == 1' "$OBSERVED.all" > "$SETUP"
awk -F'\t' 'index($1, "@setup-script:") != 1' "$OBSERVED.all" > "$OBSERVED"
cut -f1,2 "$OBSERVED" > "$OBSERVED_TESTS"
cut -f1 "$OBSERVED" | LC_ALL=C sort -u > "$OBSERVED_BINS"
CASES=$(wc -l < "$OBSERVED" | tr -d ' ')
CASE_FAIL=$(awk -F'\t' '$3 == "fail"' "$OBSERVED" | wc -l | tr -d ' ')
SETUP_N=$(wc -l < "$SETUP" | tr -d ' ')
SETUP_FAIL=$(awk -F'\t' '$3 != "pass"' "$SETUP" | wc -l | tr -d ' ')
DUPLICATES=$(uniq -d "$OBSERVED_TESTS" | wc -l | tr -d ' ')

[ "$DUPLICATES" = "0" ] \
  || refuse "REPORT UNRELIABLE: $DUPLICATES tests appear more than once in $JUNIT, so a pass can hide a failure."

jq -r '.packages[] | .targets[] | select(.doctest == true) | "\(.name)"' "$META" | LC_ALL=C sort -u > "$EXPECTED_DOCS"
sed $'s/\033\[[0-9;]*[A-Za-z]//g' "$DOC_LOG" > "$DOC_LOG.plain"
awk '
  /^ *Doc-tests [A-Za-z0-9_]+$/ { name = $NF; next }
  /^test result:/ {
    p = f = g = 0
    for (i = 1; i <= NF; i++) {
      if ($i == "passed;")  p = $(i-1)
      if ($i == "failed;")  f = $(i-1)
      if ($i == "ignored;") g = $(i-1)
    }
    if (name == "") print "ORPHAN"
    else print name "\t" p "\t" f "\t" g
    name = ""
  }
' "$DOC_LOG.plain" > "$OBSERVED_DOCS.raw"
grep -q '^ORPHAN' "$OBSERVED_DOCS.raw" \
  && refuse "REPORT UNRELIABLE: a doc-test result in $DOC_LOG follows no Doc-tests header, so it cannot be attributed."
cut -f1 "$OBSERVED_DOCS.raw" | LC_ALL=C sort > "$OBSERVED_DOCS"
DOC_EXPECTED=$(wc -l < "$EXPECTED_DOCS" | tr -d ' ')
DOC_SEEN=$(LC_ALL=C sort -u "$OBSERVED_DOCS" | wc -l | tr -d ' ')
DOC_ROWS=$(wc -l < "$OBSERVED_DOCS" | tr -d ' ')
DOC_RESULTS=$(grep -c '^test result:' "$DOC_LOG.plain"); DOC_RESULTS=${DOC_RESULTS:-0}
[ "$DOC_ROWS" = "$DOC_RESULTS" ] && [ "$DOC_ROWS" = "$DOC_SEEN" ] \
  || refuse "REPORT UNRELIABLE: $DOC_LOG has $DOC_RESULTS results, $DOC_ROWS attributed rows and $DOC_SEEN distinct crates."
read -r DOC_P DOC_F DOC_G < <(awk -F'\t' '{ p += $2; f += $3; g += $4 } END { print p + 0, f + 0, g + 0 }' "$OBSERVED_DOCS.raw")

awk -F'\t' -v failing="$LOG_DIR/failing" '
  { n[$1]++; if ($3 == "fail") { f[$1]++; names[$1] = names[$1] sprintf("       %s\n", $2) } }
  END {
    for (b in n) {
      if (f[b] > 0) printf "  !! %-44s %d passed, %d FAILED\n%s", b, n[b] - f[b], f[b], names[b] > failing
      else          printf "  %-47s %d\n", b, n[b]
    }
  }
' "$OBSERVED" | sort
: >> "$LOG_DIR/failing"
awk -F'\t' '{ printf "  %-47s %d\n", "doc:" $1, $2 }' "$OBSERVED_DOCS.raw"
if [ -s "$LOG_DIR/failing" ] || [ "$DOC_F" != "0" ] || [ "$SETUP_FAIL" != "0" ]; then
  echo; echo "FAILING LANES:"
  awk -F'\t' '$3 != "pass" { printf "  !! %-44s setup script FAILED\n", $1 }' "$SETUP"
  cat "$LOG_DIR/failing"
  awk -F'\t' '$3 > 0 { printf "  !! %-44s %d passed, %d FAILED\n", "doc:" $1, $2, $3 }' "$OBSERVED_DOCS.raw"
fi

PASSED=$(( CASES - CASE_FAIL + DOC_P ))
FAILURES=$(( CASE_FAIL + DOC_F ))
IGNORED=$(( LIST_IGNORED + DOC_G ))
REPORTED_BINS=$(comm -12 "$EXPECTED_BINS" "$OBSERVED_BINS" | wc -l | tr -d ' ')
REPORTED_DOCS=$(comm -12 "$EXPECTED_DOCS" "$OBSERVED_DOCS" | wc -l | tr -d ' ')
printf '\n  TOTALS: %d passed, %d failed, %d ignored, %d of %d binaries\n' \
  "$PASSED" "$FAILURES" "$IGNORED" $((REPORTED_BINS + REPORTED_DOCS)) $((EXPECTED_BIN_N + DOC_EXPECTED))
printf '  of which doc-tests: %d passed, %d failed, %d ignored, %d of %d crates\n' \
  "$DOC_P" "$DOC_F" "$DOC_G" "$REPORTED_DOCS" "$DOC_EXPECTED"
printf '  setup scripts: %d passed, %d failed of %d\n' $((SETUP_N - SETUP_FAIL)) "$SETUP_FAIL" "$SETUP_N"
printf '  nextest: %d of %d listed tests ran, %d listed ignored; %d listed binaries, %d hold no test to run\n' \
  "$(comm -12 "$EXPECTED_TESTS" "$OBSERVED_TESTS" | wc -l | tr -d ' ')" "$EXPECTED_N" "$LIST_IGNORED" "$LISTED_BINS" "$EMPTY_N"
if [ "$EMPTY_N" -gt 0 ]; then
  sed 's/^/    no test to run: /' "$EMPTY_BINS"
fi

[ "$EXPECTED_N" -gt 0 ] || refuse "COVERAGE UNKNOWN: the listing holds no test to run, so a green result would measure nothing."

MISSING_BINS=$(comm -23 "$EXPECTED_BINS" "$OBSERVED_BINS")
MISSING_TESTS=$(comm -23 "$EXPECTED_TESTS" "$OBSERVED_TESTS")
UNLISTED=$(comm -13 "$EXPECTED_TESTS" "$OBSERVED_TESTS")
SKIPPED=$(awk -F'\t' '$3 == "skipped" { print $1 "\t" $2 }' "$OBSERVED")
MISSING_DOCS=$(comm -23 "$EXPECTED_DOCS" "$OBSERVED_DOCS")
UNLISTED_DOCS=$(comm -13 "$EXPECTED_DOCS" "$OBSERVED_DOCS")

if [ -n "$MISSING_BINS$MISSING_TESTS$SKIPPED$MISSING_DOCS" ]; then
  echo
  echo "INCOMPLETE: $((REPORTED_BINS + REPORTED_DOCS)) of $((EXPECTED_BIN_N + DOC_EXPECTED)) binaries reported, and $(comm -12 "$EXPECTED_TESTS" "$OBSERVED_TESTS" | wc -l | tr -d ' ') of $EXPECTED_N listed tests appear in the result."
  echo "The TOTALS above are where the run stopped, not what this workspace covers."
  if [ -n "$MISSING_BINS" ]; then
    echo "BINARIES NOT REPORTED: $(printf '%s\n' "$MISSING_BINS" | wc -l | tr -d ' ')"
    printf '%s\n' "$MISSING_BINS" | head -40 | sed 's/^/  /'
  fi
  [ -n "$MISSING_DOCS" ] && { echo "DOC-TEST CRATES NOT REPORTED:"; printf '%s\n' "$MISSING_DOCS" | sed 's/^/  doc:/'; }
  if [ -n "$MISSING_TESTS" ]; then
    echo "LISTED TESTS NOT RUN: $(printf '%s\n' "$MISSING_TESTS" | wc -l | tr -d ' ')"
    printf '%s\n' "$MISSING_TESTS" | head -20 | sed 's/\t/ /; s/^/  /'
  fi
  [ -n "$SKIPPED" ] && { echo "LISTED TESTS SKIPPED:"; printf '%s\n' "$SKIPPED" | head -20 | sed 's/\t/ /; s/^/  /'; }
  refuse "REPORT REFUSED: a listed binary or test did not report, so no PASS can be read from this run."
fi
if [ -n "$UNLISTED$UNLISTED_DOCS" ]; then
  echo
  echo "OVER-COUNTED: the result holds tests the listing never named, so the listing is not this run's denominator:"
  printf '%s\n' "$UNLISTED" "$UNLISTED_DOCS" | grep -v '^$' | head -20 | sed 's/\t/ /; s/^/  /'
  refuse "REPORT REFUSED: the enumeration and the result disagree."
fi

[ "$FAILURES" -eq 0 ] && [ "$SETUP_FAIL" -eq 0 ] || exit 1
exit 0
