# Repairing a Go module advisory

- Move the vulnerable module to the version the advisory names as fixed. Do not move it further.
- Edit `go.mod` and `go.sum` together. A `go.sum` that does not match `go.mod` breaks the build.
- Use the declared commands to update and verify the module, for example `go mod tidy` and `go test ./...`. Keep the build and the tests passing.
- Change only what the move needs. Do not edit files under `fiddle/acceptance`.
- If `go.mod` already requires the fixed version or a later one, change nothing and report no change.
