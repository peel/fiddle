#!/usr/bin/env bash
set -uo pipefail

SCRIPT="$(cd "$(dirname "$0")" && pwd)/live-factory-confinement.sh"
FAILED=0
CHECKED=0
EXPECTED=12
PINNED="worker@sha256:$(printf 'a%.0s' $(seq 64))"

fail() { echo "test-live-factory-confinement: FAIL: $*" >&2; FAILED=$((FAILED + 1)); }

JQ=$(command -v jq) || { echo "test-live-factory-confinement: CANNOT RUN: jq is not on the PATH" >&2; exit 2; }

DIR=$(mktemp -d "${TMPDIR:-/tmp}/test-live-factory-confinement-XXXXXX") || exit 2
trap 'rm -rf "$DIR"' EXIT

mkdir -p "$DIR/no-docker" "$DIR/docker" "$DIR/docker-cargo"
for bin in no-docker docker docker-cargo; do
  ln -s "$JQ" "$DIR/$bin/jq"
done

cat > "$DIR/docker/docker" <<'EOF'
#!/bin/sh
case "$1" in
  version) [ -z "${FAKE_NO_SERVER:-}" ] || exit 1; echo "29.0.0 linux/arm64" ;;
  image) [ -z "${FAKE_NO_IMAGE:-}" ] || { echo "Error response from daemon: No such image" >&2; exit 1; }; echo "sha256:$(printf 'b%.0s' $(seq 64))" ;;
  info) echo '["name=seccomp,profile=builtin"]' ;;
  ps) [ -z "${FAKE_LEFT:-}" ] || echo "c0ffee" ;;
  rm) ;;
  *) exit 99 ;;
esac
EOF
cp "$DIR/docker/docker" "$DIR/docker-cargo/docker"

cat > "$DIR/docker-cargo/cargo" <<'EOF'
#!/bin/sh
case "${FAKE_CARGO:-}" in
  skipped) printf 'running 1 test\ntest prove_confinement_with_real_container_and_cli_probes ... ignored\n\ntest result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n' ;;
  silent) printf 'running 1 test\ntest prove_confinement_with_real_container_and_cli_probes ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n' ;;
  partial) printf 'running 1 test\ntest prove_confinement_with_real_container_and_cli_probes ... confinement evidence: {"guarantees":{"canary":true,"env":false}}\nok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n' ;;
esac
EOF
chmod 755 "$DIR/docker/docker" "$DIR/docker-cargo/docker" "$DIR/docker-cargo/cargo"

BASE=/usr/bin:/bin

expect() {
  CHECKED=$((CHECKED + 1))
  local what="$1" code="$2" words="$3"; shift 3
  local out rc
  out=$("$@" 2>&1); rc=$?
  [ "$rc" -eq "$code" ] || fail "$what: exited $rc, expected $code: $out"
  case "$out" in *"$words"*) ;; *) fail "$what: expected '$words' in: $out" ;; esac
  case "$out" in *PASS*) fail "$what: printed PASS: $out" ;; esac
}

expect "a lane run without --require-docker refuses" 2 "pass --require-docker" \
  env PATH="$DIR/no-docker:$BASE" FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT"
expect "a host with no docker program refuses" 2 "no docker program is on the PATH" \
  env PATH="$DIR/no-docker:$BASE" FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT" --require-docker
expect "a docker program with no server refuses" 2 "no Docker server answers" \
  env PATH="$DIR/docker:$BASE" FAKE_NO_SERVER=1 FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT" --require-docker
expect "an unset image refuses" 2 "FIDDLE_CONFINEMENT_IMAGE is unset" \
  env -u FIDDLE_CONFINEMENT_IMAGE PATH="$DIR/docker:$BASE" bash "$SCRIPT" --require-docker
expect "an image named by a tag refuses" 2 "not name an image pinned by digest" \
  env PATH="$DIR/docker:$BASE" FIDDLE_CONFINEMENT_IMAGE="worker:latest" bash "$SCRIPT" --require-docker
expect "a digest that is not 64 hex digits refuses" 2 "64 lowercase hex digits" \
  env PATH="$DIR/docker:$BASE" FIDDLE_CONFINEMENT_IMAGE="worker@sha256:abc" bash "$SCRIPT" --require-docker
expect "an image the host does not hold refuses" 2 "not present on this Docker host" \
  env PATH="$DIR/docker:$BASE" FAKE_NO_IMAGE=1 FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT" --require-docker
expect "a host with no cargo refuses" 2 "cargo is not on the PATH" \
  env PATH="$DIR/docker:$BASE" FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT" --require-docker
expect "worker containers from an earlier run refuse" 2 "from an earlier run are present" \
  env PATH="$DIR/docker-cargo:$BASE" FAKE_LEFT=1 FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT" --require-docker
expect "an ignored test is a failure, not a pass" 1 "printed 0 passing summaries" \
  env PATH="$DIR/docker-cargo:$BASE" FAKE_CARGO=skipped FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT" --require-docker
expect "a pass with no evidence line is a failure" 1 "shows no of 10 guarantees held" \
  env PATH="$DIR/docker-cargo:$BASE" FAKE_CARGO=silent FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT" --require-docker
expect "a pass whose evidence holds fewer guarantees is a failure" 1 "shows 1 of 10 guarantees held" \
  env PATH="$DIR/docker-cargo:$BASE" FAKE_CARGO=partial FIDDLE_CONFINEMENT_IMAGE="$PINNED" bash "$SCRIPT" --require-docker

[ "$CHECKED" -eq "$EXPECTED" ] || { echo "test-live-factory-confinement: ran $CHECKED of $EXPECTED checks" >&2; exit 2; }
[ "$FAILED" -eq 0 ] || exit 1
echo "test-live-factory-confinement: $EXPECTED of $EXPECTED checks passed"
