#!/usr/bin/env bash
set -uo pipefail

TEST_NAME="prove_confinement_with_real_container_and_cli_probes"
GUARANTEES=10
LABEL="fiddle.worker"

cannot() { echo "live-factory-confinement: CANNOT RUN: $*" >&2; exit 2; }
fail() { echo "live-factory-confinement: FAIL: $*" >&2; exit 1; }
note() { echo "live-factory-confinement: $*"; }

[ "${1:-}" = "--require-docker" ] || cannot "pass --require-docker. This lane needs a real Docker host and the pinned worker image, and it refuses rather than skips, because a skipped lane prints the same silence as a passing one."

ROOT="$(cd "$(dirname "$0")/.." && pwd)" || cannot "the repository root does not resolve"

command -v docker >/dev/null 2>&1 || cannot "no docker program is on the PATH, so no container can run the probes"
SERVER=$(docker version --format '{{.Server.Version}} {{.Server.Os}}/{{.Server.Arch}}' 2>/dev/null) || cannot "the docker program is on the PATH, but no Docker server answers it"
[ -n "$SERVER" ] || cannot "the Docker server gave no version"

IMAGE="${FIDDLE_CONFINEMENT_IMAGE:-}"
[ -n "$IMAGE" ] || cannot "FIDDLE_CONFINEMENT_IMAGE is unset; name the worker image pinned by digest, as name@sha256:<64 hex digits>, and load it before the lane"
DIGEST="${IMAGE##*@}"
case "$IMAGE" in
  *@sha256:*) ;;
  *) cannot "FIDDLE_CONFINEMENT_IMAGE does not name an image pinned by digest; a tag can move between the lane and the worker" ;;
esac
HEX="${DIGEST#sha256:}"
[ "${#HEX}" -eq 64 ] && [ -z "$(printf '%s' "$HEX" | tr -d '0-9a-f')" ] || cannot "the digest in FIDDLE_CONFINEMENT_IMAGE is not 64 lowercase hex digits"
IMAGE_ID=$(docker image inspect --format '{{.Id}}' "$IMAGE" 2>/dev/null) || cannot "the pinned image is not present on this Docker host, and a confined worker never pulls; load it first with docker pull by digest"
[ -n "$IMAGE_ID" ] || cannot "the Docker server gave no id for the pinned image"
SECURITY=$(docker info --format '{{json .SecurityOptions}}' 2>/dev/null) || cannot "docker info did not answer, so the supported security settings are unknown"

command -v cargo >/dev/null 2>&1 || cannot "cargo is not on the PATH; run the lane inside nix develop"
command -v jq >/dev/null 2>&1 || cannot "jq is not on the PATH, so the evidence line cannot be read"

LEFT_BEFORE=$(docker ps -aq --filter "label=$LABEL" 2>/dev/null) || cannot "docker ps did not answer, so worker containers cannot be counted"
[ -z "$LEFT_BEFORE" ] || cannot "$(printf '%s\n' "$LEFT_BEFORE" | wc -l | tr -d ' ') worker containers from an earlier run are present, so a count after this run could not tell them apart; remove them first"

note "docker server $SERVER"
note "image digest $DIGEST, id $IMAGE_ID"
note "supported security options $SECURITY"
note "scope: this lane proves the Confined DockerWorker of fiddle-runtime and the confined preflight of the public CLI. It does not prove the M6 agent child tools, and a trusted-host run is labelled trusted-host and is not confined."

LOG_DIR=$(mktemp -d "${TMPDIR:-/tmp}/live-factory-confinement-XXXXXX") || cannot "no log directory can be made"
LOG="$LOG_DIR/test.log"
note "log $LOG"

cd "$ROOT" || cannot "the repository root cannot be entered"
FIDDLE_CONFINEMENT_IMAGE="$IMAGE" cargo test --offline -p fiddle-acceptance --test factory_confinement -- \
  --ignored --exact "$TEST_NAME" --nocapture --test-threads=1 > "$LOG" 2>&1
RC=$?

LEFT_AFTER=$(docker ps -aq --filter "label=$LABEL" 2>/dev/null)
LEFT_RC=$?
if [ -n "$LEFT_AFTER" ]; then
  printf '%s\n' "$LEFT_AFTER" | xargs docker rm -f >/dev/null 2>&1
  fail "$(printf '%s\n' "$LEFT_AFTER" | wc -l | tr -d ' ') worker containers were left after the probes; the lane removed them"
fi
[ "$LEFT_RC" -eq 0 ] || fail "docker ps did not answer after the probes, so leftover worker containers are unknown"

EVIDENCE=$(sed -n 's/.*confinement evidence: //p' "$LOG" | tail -1)
if [ -n "$EVIDENCE" ]; then
  printf '%s\n' "$EVIDENCE" | jq -c '{guarantees, mocked_exec_guarantees, host_connections, refusals, cli, containers_left}' 2>/dev/null \
    | sed 's/^/live-factory-confinement: evidence /'
  printf '%s\n' "$EVIDENCE" | jq -c '.evidence | {image_digest, limits, probe_exits, scratch: .environment.scratch, network: .environment.network, user: .environment.user}' 2>/dev/null \
    | sed 's/^/live-factory-confinement: measured /'
  printf '%s\n' "$EVIDENCE" | jq -c '.evidence.presence_raw' 2>/dev/null \
    | sed 's/^/live-factory-confinement: raw docker answers /'
  printf '%s\n' "$EVIDENCE" | jq -c '.evidence.cli_reports' 2>/dev/null \
    | sed 's/^/live-factory-confinement: cli run reports /'
  printf '%s\n' "$EVIDENCE" | jq -r '.evidence.cli_reports | to_entries[] | select(.value.record_ref == null) | "\(.key) wrote no run report: it stopped at the confined preflight"' 2>/dev/null \
    | sed 's/^/live-factory-confinement: /'
fi

RUNNING=$(grep -c '^running 1 test$' "$LOG")
OK_LINE=$(grep -c "^test $TEST_NAME \.\.\. " "$LOG")
RESULT=$(grep -c '^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$LOG")
if [ "$RC" -ne 0 ] || [ "$OK_LINE" -ne 1 ] || [ "$RESULT" -ne 1 ] || [ "$RUNNING" -lt 1 ]; then
  grep -A 20 'panicked at' "$LOG" | head -40 >&2
  fail "cargo test exited $RC, ran the named test $OK_LINE times and printed $RESULT passing summaries of 1 test. The log is $LOG"
fi
HELD=$(printf '%s\n' "$EVIDENCE" | jq '[.guarantees[] | select(. == true)] | length' 2>/dev/null)
[ "$HELD" = "$GUARANTEES" ] || fail "the test passed, but the evidence line shows ${HELD:-no} of $GUARANTEES guarantees held. The log is $LOG"

note "PASS (1 of 1 named test, $HELD of $GUARANTEES guarantees, 0 worker containers left, image $DIGEST)"
