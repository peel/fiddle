#!/usr/bin/env bash
set -uo pipefail

MODE="${1:-default}"
cd "$(dirname "$0")/.." || exit 2

for TOOL in nix git jq beans; do
  command -v "$TOOL" >/dev/null 2>&1 || { echo "GATE: CANNOT RUN  ($TOOL is not on the PATH, so the gate cannot answer)"; exit 2; }
done

scripts/check-free-space.sh . target || { echo "GATE: CANNOT RUN  (too little free disk for a build, as the line above says)"; exit 2; }

LOG_DIR=$(mktemp -d "${TMPDIR:-/tmp}/fiddle-gate-XXXXXX") || exit 2
trap 'rm -rf "$LOG_DIR"' EXIT INT TERM
echo "logs: $LOG_DIR"

FAILED=0
INNER=0

nix develop -c bash -uo pipefail -c '
  LOG_DIR="$1"
  fail=0
  t0=$(date +%s); cargo fmt --all --check                                              > "$LOG_DIR/fmt.log"    2>&1 || fail=1
  t1=$(date +%s); cargo clippy --workspace --all-targets --all-features -- -D warnings > "$LOG_DIR/clippy.log" 2>&1 || fail=1
  t2=$(date +%s)
  unset NEXTEST_PROFILE NEXTEST_RETRIES NEXTEST_RUN_IGNORED NEXTEST_FAIL_FAST
  echo nextest > "$LOG_DIR/runner"
  if cargo metadata --no-deps --format-version 1 > "$LOG_DIR/metadata.json" 2> "$LOG_DIR/metadata.log"; then
    : > "$LOG_DIR/doc-enumerated"
  else
    fail=1
  fi
  TARGET_DIR=$(jq -r .target_directory "$LOG_DIR/metadata.json" 2>/dev/null)
  [ -n "$TARGET_DIR" ] && [ "$TARGET_DIR" != null ] || TARGET_DIR=target
  JUNIT_SRC="$TARGET_DIR/nextest/gate/junit.xml"
  rm -f "$JUNIT_SRC"
  if cargo nextest list --workspace --all-features --message-format json > "$LOG_DIR/nextest-list.json" 2> "$LOG_DIR/list.log"; then
    : > "$LOG_DIR/listed"
  else
    fail=1
  fi
  cargo nextest run --workspace --all-features --no-fail-fast --profile gate > "$LOG_DIR/test.log" 2>&1 || fail=1
  [ -f "$JUNIT_SRC" ] && cp "$JUNIT_SRC" "$LOG_DIR/junit.xml"
  t3=$(date +%s)
  cargo test --workspace --all-features --doc > "$LOG_DIR/doc.log" 2>&1 || fail=1
  t4=$(date +%s)
  printf "fmt %ds  clippy %ds  test %ds  doc-tests %ds\n" $((t1-t0)) $((t2-t1)) $((t3-t2)) $((t4-t3))
  exit $fail
' _ "$LOG_DIR" || INNER=1
[ "$INNER" -ne 0 ] && FAILED=1

TEST_LOG="$LOG_DIR/test.log"

REPORT=0
scripts/gate-report.sh "$LOG_DIR" || REPORT=$?
if [ "$REPORT" -eq 3 ] || [ "$REPORT" -eq 2 ]; then trap - EXIT; exit 3; fi
[ "$REPORT" -ne 0 ] && FAILED=1

for L in fmt clippy; do
  if [ -s "$LOG_DIR/$L.log" ] && [ "$INNER" -ne 0 ]; then echo "--- $L ---"; tail -20 "$LOG_DIR/$L.log"; fi
done
if [ "$FAILED" -ne 0 ]; then
  echo "--- last failing test output ---"
  sed -n '/^ *Summary \[/,$p' "$TEST_LOG" 2>/dev/null | head -40
  grep -B 2 -A 12 '^failures:' "$LOG_DIR/doc.log" 2>/dev/null | head -40
fi

if [ "$MODE" != "--quick" ]; then
  SHELL_PASS=0; SHELL_FAIL=0; SHELL_TOTAL=0
  : > "$LOG_DIR/shell.log"
  for t in scripts/test-*.sh; do
    [ -f "$t" ] || continue
    SHELL_TOTAL=$((SHELL_TOTAL + 1))
    bash "$t" > "$LOG_DIR/shell-$(basename "$t" .sh).log" 2>&1
    rc=$?
    printf '%s exit=%d\n' "$t" "$rc" >> "$LOG_DIR/shell.log"
    if [ "$rc" -eq 0 ]; then
      SHELL_PASS=$((SHELL_PASS + 1))
    else
      SHELL_FAIL=$((SHELL_FAIL + 1))
      echo "  !! $t exit=$rc"
      if [ -s "$LOG_DIR/shell-$(basename "$t" .sh).log" ]; then
        tail -12 "$LOG_DIR/shell-$(basename "$t" .sh).log"
      else
        echo "     the suite printed nothing, so it stopped before its first line"
      fi
    fi
  done
  if [ "$SHELL_TOTAL" -eq 0 ]; then
    echo "  REPORT UNRELIABLE: no scripts/test-*.sh matched, so this step measured nothing."
    FAILED=1
  fi
  printf "  SHELL SUITES: %d passed, %d failed of %d\n" "$SHELL_PASS" "$SHELL_FAIL" "$SHELL_TOTAL"
  [ "$SHELL_FAIL" -ne 0 ] && FAILED=1
fi

PLUGIN_ROOT=$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")
printf "  RUNNING SKILLS: "
if [ "$PLUGIN_ROOT" = "$(git rev-parse --show-toplevel)" ]; then
  echo "$PLUGIN_ROOT (this checkout)"
elif diff -rq "$PLUGIN_ROOT/skills" skills >/dev/null 2>&1; then
  echo "$PLUGIN_ROOT, identical to this branch"
else
  DIVERGED=$(diff -rq "$PLUGIN_ROOT/skills" skills 2>/dev/null | wc -l | tr -d ' ')
  echo "$PLUGIN_ROOT, DIVERGED from this branch in $DIVERGED files"
  echo "    The plugin serves \`$PLUGIN_ROOT/skills\`, so that is the version a session runs,"
  echo "    whichever worktree it works in. This branch's copy is not what executed."
  if grep -q "^## Step [0-9][0-9]*: Live Acceptance$" "$PLUGIN_ROOT/skills/develop/SKILL.md" 2>/dev/null; then
    echo "    the running copy carries the Live Acceptance step"
  else
    echo "    the running copy has NO Live Acceptance step"
    echo "    A standing acceptance criterion cannot be honoured by a session never given it."
  fi
  echo "    Not gating: during a stacked milestone this divergence is expected. See fiddle-wj6o."
fi

CITES=0
printf "  ADR CITES: "
scripts/check-adr-cites.sh || CITES=$?
[ "$CITES" -ne 0 ] && FAILED=1

ORDER=0
printf "  "
scripts/check-toil-gate-order.sh || ORDER=$?
[ "$ORDER" -ne 0 ] && FAILED=1

if [ "$MODE" != "--quick" ]; then
  if nix develop -c cargo build --release > "$LOG_DIR/build.log" 2>&1; then echo "build --release  ok"; else echo "build --release  FAILED"; tail -20 "$LOG_DIR/build.log"; FAILED=1; fi
fi
if [ "$MODE" = "--full" ]; then
  if nix flake check > "$LOG_DIR/flake.log" 2>&1; then echo "nix flake check  ok"; else echo "nix flake check  FAILED"; tail -20 "$LOG_DIR/flake.log"; FAILED=1; fi
fi

echo
[ "$FAILED" -eq 0 ] && echo "GATE: PASS" || { echo "GATE: FAIL  (logs kept: $LOG_DIR)"; trap - EXIT; }
exit "$FAILED"
