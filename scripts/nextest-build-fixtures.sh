#!/usr/bin/env bash
set -uo pipefail

if [ -z "${NEXTEST_ENV:-}" ]; then
  echo "nextest-build-fixtures.sh: NEXTEST_ENV is unset, so nextest did not start this script and no test can read its paths" >&2
  exit 2
fi
cd "$(dirname "$0")/.." || exit 2

build() {
  local name="$1"; shift
  local out path variable
  out=$(cargo build "$@" --message-format json-render-diagnostics) || {
    echo "nextest-build-fixtures.sh: cargo build $* failed, so no test may run against $name" >&2
    exit 3
  }
  path=$(printf '%s\n' "$out" | jq -r --arg name "$name" \
    'select(.reason == "compiler-artifact" and .target.name == $name) | .executable // empty' | tail -n 1)
  if [ -z "$path" ] || [ ! -x "$path" ]; then
    echo "nextest-build-fixtures.sh: cargo build $* named no executable for $name" >&2
    exit 3
  fi
  variable="FIDDLE_PREBUILT_$(printf '%s' "$name" | tr 'a-z-' 'A-Z_')"
  printf '%s=%s\n' "$variable" "$path" >> "$NEXTEST_ENV"
  echo "$variable=$path"
}

build fiddle --bin fiddle
build gh_stub -p fiddle-runtime --bin gh_stub --features gh-stub
build git_stub -p fiddle-runtime --bin git_stub --features git-stub
build wiz_stub -p fiddle-runtime --bin wiz_stub --features wiz-stub
build check_stub -p fiddle-runtime --bin check_stub --features check-stub
build confinement_probe -p fiddle-runtime --bin confinement_probe --features confinement-probe
build capability-extension -p capability-extension --bin capability-extension
