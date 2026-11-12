#!/bin/sh
set -eu
here=$(pwd)
grep -qx 'require golang.org/x/crypto v0.35.0' go.mod || { echo "go.mod does not require golang.org/x/crypto v0.35.0"; exit 1; }
if grep -q 'golang.org/x/crypto v0.31.0' go.mod go.sum; then echo "golang.org/x/crypto v0.31.0 is still required"; exit 1; fi
scratch=$(mktemp -d)
trap 'chmod -R u+w "$scratch"; rm -rf "$scratch"' EXIT
env -i PATH="$PATH" HOME="$scratch" GOPROXY="file://$here/fiddle/acceptance/proxy" GOFLAGS=-mod=readonly \
  GOSUMDB=off GOTOOLCHAIN=local GOENV=off GOWORK=off CGO_ENABLED=0 GOMODCACHE="$scratch/modcache" \
  GOCACHE="$scratch/buildcache" GOPATH="$scratch/gopath" GOTMPDIR="$scratch" go test ./...
