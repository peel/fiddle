#!/usr/bin/env bash
set -uo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
script="$root/scripts/live-factory-ledger.sh"

for tool in bash env git jq curl awk sed grep tr mktemp cmp find cat date dirname basename rm mkdir ln chmod wc head tail sort cut; do
  command -v "$tool" >/dev/null 2>&1 || { echo "CANNOT RUN: $tool is not on the PATH" >&2; exit 2; }
done
[ -f "$script" ] || { echo "LEDGER CONTRACT: FAIL: $script is absent, so no prerequisite diagnostic exists" >&2; exit 1; }

revision=$(git -C "$root" rev-parse HEAD 2>/dev/null) || { echo "CANNOT RUN: the repository has no HEAD revision" >&2; exit 2; }
git -C "$root" cat-file -e "$revision:crates/fiddle-runtime/src/ledger/client.rs" 2>/dev/null \
  || { echo "CANNOT RUN: HEAD $revision holds no ledger client, so no stub build can claim the export" >&2; exit 2; }

scratch=$(mktemp -d "${TMPDIR:-/tmp}/live-factory-ledger-contract-XXXXXX") || { echo "CANNOT RUN: no scratch directory" >&2; exit 2; }
trap 'rm -rf "$scratch"' EXIT

closed="https://127.0.0.1:9"
curl --silent --max-time 5 --output /dev/null "$closed" 2>/dev/null
probe=$?
[ "$probe" -eq 7 ] || { echo "CANNOT RUN: $closed did not refuse the connection (curl exit $probe), so the live refusal case would reach a listener" >&2; exit 2; }

sentinel="LEDGER-SENTINEL-$$-7f3a9c2e1b6d"

tools=(bash env awk sed grep tr mktemp date cat dirname basename rm mkdir wc head tail sort cut git jq curl)

toolbox() {
  local dir=$1; shift
  mkdir -p "$dir"
  local tool skip
  for tool in "${tools[@]}"; do
    for skip in "$@"; do [ "$tool" = "$skip" ] && continue 2; done
    ln -s "$(command -v "$tool")" "$dir/$tool"
  done
}

stub_fiddle() {
  local dir=$1 shown=$2
  cat > "$dir/fiddle" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$scratch/fiddle-calls"
if [ "\${1:-}" = "--version" ]; then echo "fiddle 0.1.0 ($shown)"; exit 0; fi
exit 97
STUB
  chmod +x "$dir/fiddle"
}

toolbox "$scratch/bin/full"
stub_fiddle "$scratch/bin/full" "$revision"
toolbox "$scratch/bin/no-curl" curl
stub_fiddle "$scratch/bin/no-curl" "$revision"
toolbox "$scratch/bin/old-fiddle"
stub_fiddle "$scratch/bin/old-fiddle" "0000000000000000000000000000000000000000"

fixture_git() {
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -c user.name=contract -c user.email=contract@example.invalid \
    -c commit.gpgsign=false -c core.hooksPath=/dev/null -c init.defaultBranch=main "$@"
}

declaration() {
  local name=$1 approver=$2
  local bare="$scratch/remote/$name/snowplow-incubator/snowplow-identities.git"
  local clone="$scratch/declaration/$name"
  mkdir -p "$(dirname "$bare")" "$clone/.factory/agents" "$clone/.factory/gates"
  fixture_git init --quiet --bare "$bare"
  fixture_git init --quiet "$clone"
  printf 'name: identities\npeople:\n  - id: %s\n' "$approver" > "$clone/.factory/factory.yaml"
  printf 'id: identities\nkind: agent\n' > "$clone/.factory/agents/identities.yaml"
  printf 'id: merge\napprover: %s\n' "$approver" > "$clone/.factory/gates/merge.yaml"
  fixture_git -C "$clone" add .factory
  fixture_git -C "$clone" commit --quiet -m declaration
  fixture_git -C "$clone" remote add origin "$bare"
  fixture_git -C "$clone" push --quiet origin main
  fixture_git -C "$clone" fetch --quiet origin
  fixture_git -C "$clone" remote set-head origin main
  printf '%s\n' "$clone"
}

applied=$(declaration applied peel)
placeholder=$(declaration placeholder APPROVER-TO-BE-NAMED)

mkdir -p "$scratch/doc" "$scratch/spool"
document() {
  local path=$1 queue=$2 extra=${3:-}
  cat > "$path" <<TOML
[project]
name = "identities"
$extra
[ledger]
actor = "identities"
queue = "$queue"
trigger = "manual"

[ledger.outcomes]
finished = { outcome = "done", leaves = "toil", enters = "review" }
broken = { outcome = "failed" }
TOML
}
document "$scratch/doc/toil.toml" toil
document "$scratch/doc/observed.toml" toil $'[factory]\nrecord_prefix = "fiddle"\n'

base=(
  "FACTORY_LEDGER_TOKEN=$sentinel"
  "FACTORY_LEDGER_URL=https://ledger.example"
  "FIDDLE_LEDGER_LIVE_INVOCATION=jira:ISP-263"
  "FIDDLE_LEDGER_CONFIG=$scratch/doc/toil.toml"
  "FACTORY_LEDGER_SPOOL=$scratch/spool/spool.ndjson"
  "FIDDLE_LEDGER_DECLARATION=$applied"
)

checks=0
held=0
controls=0
failures=()

verdict() {
  local name=$1 ok=$2 why=$3
  checks=$((checks + 1))
  if [ "$ok" = yes ]; then
    held=$((held + 1))
    echo "check $name: holds"
  else
    echo "check $name: fails ($why)"
    failures+=("$name")
  fi
}

run_case() {
  local name=$1 bin=$2 mode=$3; shift 3
  local dir="$scratch/case/$name"
  mkdir -p "$dir/tmp" "$dir/home"
  : > "$scratch/fiddle-calls"
  local -a args=()
  [ "$mode" = check ] && args=(--check-prerequisites)
  env -i "HOME=$dir/home" "PATH=$scratch/bin/$bin" "TMPDIR=$dir/tmp" "$@" \
    bash "$script" "${args[@]}" > "$dir/stdout" 2> "$dir/stderr"
  echo $? > "$dir/exit"
  cp "$scratch/fiddle-calls" "$dir/fiddle-calls"
}

with() {
  local replace=$1 value
  local key=${replace%%=*}
  for value in "${base[@]}"; do
    [ "${value%%=*}" = "$key" ] && continue
    printf '%s\0' "$value"
  done
  [ "$replace" = "$key" ] || printf '%s\0' "$replace"
}

vars=()
case_env() {
  local item
  vars=()
  while IFS= read -r -d '' item; do vars+=("$item"); done
}

said() { grep -qF -- "$2" "$scratch/case/$1/stdout" "$scratch/case/$1/stderr"; }
exited() { [ "$(cat "$scratch/case/$1/exit")" = "$2" ]; }

refusal() {
  local name=$1 bin=$2 replace=$3 line=$4 missing=$5
  case_env < <(with "$replace")
  run_case "$name" "$bin" check "${vars[@]}"
  controls=$((controls + 1))
  local ok=yes why=""
  exited "$name" 2 || { ok=no; why="exit $(cat "$scratch/case/$name/exit"), not 2"; }
  said "$name" "$line" || { ok=no; why="$why; no line \"$line\""; }
  said "$name" "missing: $missing" || { ok=no; why="$why; the summary does not name $missing"; }
  said "$name" "10 of 10 prerequisites present" && { ok=no; why="$why; it also claims every prerequisite"; }
  verdict "control $name" "$ok" "${why#; }"
}

case_env < <(with "")
run_case all-present full check "${vars[@]}"
ok=yes; why=""
exited all-present 0 || { ok=no; why="exit $(cat "$scratch/case/all-present/exit"), not 0"; }
said all-present "10 of 10 prerequisites present" || { ok=no; why="$why; no \"10 of 10 prerequisites present\""; }
said all-present "prerequisite FACTORY_LEDGER_TOKEN: present: set" || { ok=no; why="$why; the token line does not say set"; }
said all-present "route: legacy" || { ok=no; why="$why; the route the lane uses is not named"; }
verdict "all prerequisites present" "$ok" "${why#; }"

refusal token-unset full "FACTORY_LEDGER_TOKEN" "prerequisite FACTORY_LEDGER_TOKEN: missing: unset" FACTORY_LEDGER_TOKEN
refusal token-blank full "FACTORY_LEDGER_TOKEN=   " "prerequisite FACTORY_LEDGER_TOKEN: missing: unset" FACTORY_LEDGER_TOKEN
refusal invocation-unset full "FIDDLE_LEDGER_LIVE_INVOCATION" "prerequisite FIDDLE_LEDGER_LIVE_INVOCATION: missing: unset" FIDDLE_LEDGER_LIVE_INVOCATION
said invocation-unset "prerequisite FACTORY_LEDGER_TOKEN: present: set" && ok=yes || ok=no
verdict "the invocation control holds a set token" "$ok" "the token line does not say set, so the case is not token set and invocation unset"
refusal invocation-malformed full "FIDDLE_LEDGER_LIVE_INVOCATION=beans:fiddle-5waa" "prerequisite FIDDLE_LEDGER_LIVE_INVOCATION: missing: not jira:<KEY>, cve or pr:" FIDDLE_LEDGER_LIVE_INVOCATION
refusal url-http full "FACTORY_LEDGER_URL=http://ledger.example" "prerequisite FACTORY_LEDGER_URL: missing: not https" FACTORY_LEDGER_URL
refusal url-userinfo full "FACTORY_LEDGER_URL=https://user-$sentinel:pass-word-sentinel@ledger.example" "prerequisite FACTORY_LEDGER_URL: missing: names a user name or a password" FACTORY_LEDGER_URL
said url-userinfo "pass-word-sentinel" && ok=no || ok=yes
verdict "the userinfo control echoes no password" "$ok" "the password in the URL is in the output"
refusal url-unset full "FACTORY_LEDGER_URL" "prerequisite FACTORY_LEDGER_URL: missing: unset" FACTORY_LEDGER_URL
refusal config-observed full "FIDDLE_LEDGER_CONFIG=$scratch/doc/observed.toml" "prerequisite FIDDLE_LEDGER_CONFIG: missing: the document has a [factory] table" FIDDLE_LEDGER_CONFIG
refusal queue-mismatch full "FIDDLE_LEDGER_LIVE_INVOCATION=cve" "prerequisite FIDDLE_LEDGER_CONFIG: missing: [ledger] queue is toil, and cve runs on the queue cve" FIDDLE_LEDGER_CONFIG
refusal spool-unset full "FACTORY_LEDGER_SPOOL" "prerequisite spool: missing:" spool
refusal declaration-unset full "FIDDLE_LEDGER_DECLARATION" "prerequisite declaration: missing: FIDDLE_LEDGER_DECLARATION is unset" declaration
refusal declaration-placeholder full "FIDDLE_LEDGER_DECLARATION=$placeholder" "prerequisite declaration: missing: origin/main:.factory still holds APPROVER-TO-BE-NAMED" declaration
refusal fiddle-without-export old-fiddle "" "prerequisite fiddle: missing: revision 0000000000000000000000000000000000000000 is not in this repository" fiddle
refusal curl-absent no-curl "" "prerequisite curl: missing: not on the PATH" curl

case_env < <(with "FACTORY_LEDGER_TOKEN")
run_case live-token-unset full live "${vars[@]}"
controls=$((controls + 1))
ok=yes; why=""
exited live-token-unset 2 || { ok=no; why="exit $(cat "$scratch/case/live-token-unset/exit"), not 2"; }
said live-token-unset "CANNOT RUN" || { ok=no; why="$why; no CANNOT RUN line"; }
said live-token-unset "PASS" && { ok=no; why="$why; it printed PASS"; }
said live-token-unset "baseline written" && { ok=no; why="$why; it printed a baseline success line"; }
grep -q ' run ' "$scratch/case/live-token-unset/fiddle-calls" && { ok=no; why="$why; it started fiddle"; }
verdict "control live-token-unset" "$ok" "${why#; }"

case_env < <(with "FACTORY_LEDGER_URL=$closed")
run_case live-ledger-closed full live "${vars[@]}"
controls=$((controls + 1))
ok=yes; why=""
exited live-ledger-closed 2 || { ok=no; why="exit $(cat "$scratch/case/live-ledger-closed/exit"), not 2"; }
said live-ledger-closed "10 of 10 prerequisites present" || { ok=no; why="$why; the prerequisites did not all hold, so the case does not reach the ledger"; }
said live-ledger-closed "CANNOT RUN: the ledger did not answer GET /v1/whoami" || { ok=no; why="$why; the refusal does not name whoami"; }
said live-ledger-closed "PASS" && { ok=no; why="$why; it printed PASS"; }
said live-ledger-closed "baseline written" && { ok=no; why="$why; it printed a baseline success line"; }
grep -q ' run ' "$scratch/case/live-ledger-closed/fiddle-calls" && { ok=no; why="$why; it ran fiddle"; }
verdict "control live-ledger-closed" "$ok" "${why#; }"

scanned=0
leaked=()
scan() {
  local file
  scanned=0
  leaked=()
  while IFS= read -r -d '' file; do
    scanned=$((scanned + 1))
    grep -qF -- "$sentinel" "$file" && leaked+=("$file")
  done < <(find "$@" -type f -print0)
}

mkdir -p "$scratch/planted"
printf 'Authorization: Bearer %s\n' "$sentinel" > "$scratch/planted/header"
scan "$scratch/planted"
[ "${#leaked[@]}" -eq 1 ] && ok=yes || ok=no
verdict "the token scan finds a planted token" "$ok" "the scan found ${#leaked[@]} of 1 planted files"

cases=$(find "$scratch/case" -mindepth 1 -maxdepth 1 -type d | wc -l | tr -d ' ')
written=$(find "$scratch"/case/*/tmp -type f | wc -l | tr -d ' ')
scan "$scratch"/case/*/stdout "$scratch"/case/*/stderr "$scratch"/case/*/fiddle-calls "$scratch"/case/*/tmp
[ "${#leaked[@]}" -eq 0 ] && ok=yes || ok=no
verdict "the token is in no output and no written file ($scanned files over $cases cases, $written written by the script)" "$ok" "the token is in ${leaked[*]:-}"

echo "controls: $controls"
echo "$held of $checks checks hold"
if [ "$held" -ne "$checks" ]; then
  printf 'failed: %s\n' "${failures[@]}"
  echo "LEDGER CONTRACT: FAIL"
  exit 1
fi
echo "LEDGER CONTRACT: PASS"
