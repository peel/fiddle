#!/usr/bin/env bash
set -uo pipefail
exec bash "$(cd "$(dirname "$0")" && pwd)/tests/factory-profile-pilot.sh" "$@"
