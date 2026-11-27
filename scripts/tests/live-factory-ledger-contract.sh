#!/usr/bin/env bash
set -uo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
script="$root/scripts/live-factory-ledger.sh"

for tool in bash env git jq curl awk sed grep tr mktemp cmp find cat date dirname basename rm mkdir ln chmod wc head tail sort cut openssl python3 perl kill; do
  command -v "$tool" >/dev/null 2>&1 || { echo "CANNOT RUN: $tool is not on the PATH" >&2; exit 2; }
done
[ -f "$script" ] || { echo "LEDGER CONTRACT: FAIL: $script is absent, so no prerequisite diagnostic exists" >&2; exit 1; }

revision=$(git -C "$root" rev-parse HEAD 2>/dev/null) || { echo "CANNOT RUN: the repository has no HEAD revision" >&2; exit 2; }
git -C "$root" cat-file -e "$revision:crates/fiddle-runtime/src/ledger/client.rs" 2>/dev/null \
  || { echo "CANNOT RUN: HEAD $revision holds no ledger client, so no stub build can claim the export" >&2; exit 2; }

scratch=$(mktemp -d "${TMPDIR:-/tmp}/live-factory-ledger-contract-XXXXXX") || { echo "CANNOT RUN: no scratch directory" >&2; exit 2; }
listener_pid=""
trap '[ -n "$listener_pid" ] && kill "$listener_pid" 2>/dev/null; rm -rf "$scratch"' EXIT

closed="https://127.0.0.1:9"
curl --silent --max-time 5 --output /dev/null "$closed" 2>/dev/null
probe=$?
[ "$probe" -eq 7 ] || { echo "CANNOT RUN: $closed did not refuse the connection (curl exit $probe), so the live refusal case would reach a listener" >&2; exit 2; }

sentinel="LEDGER-SENTINEL-$$-7f3a9c2e1b6d"

old_bash=${FIDDLE_CONTRACT_OLD_BASH:-/bin/bash}
old_major=""
old_minor=""
old_version=$("$old_bash" -c 'echo "${BASH_VERSINFO[0]} ${BASH_VERSINFO[1]}"' 2>/dev/null) && read -r old_major old_minor <<<"$old_version"
old_bash_runs=no
if [ -n "$old_major" ] && { [ "$old_major" -lt 4 ] || { [ "$old_major" -eq 4 ] && [ "$old_minor" -lt 4 ]; }; }; then
  old_bash_runs=yes
fi

tools=(bash env awk sed grep tr mktemp date cat dirname basename rm mkdir wc head tail sort cut find git jq curl python3)

toolbox() {
  local dir=$1; shift
  mkdir -p "$dir"
  local tool skip
  for tool in "${tools[@]}"; do
    for skip in "$@"; do [ "$tool" = "$skip" ] && continue 2; done
    ln -s "$(command -v "$tool")" "$dir/$tool"
  done
  [ -L "$dir/git" ] || return 0
  rm "$dir/git"
  cat > "$dir/git" <<WRAP
#!/bin/sh
if [ "\$1" = -C ] && [ "\$3" = ls-remote ] && [ "\$4" = origin ]; then
  exec "$(command -v git)" ls-remote "\$("$(command -v git)" -C "\$2" config --get contract.bare)" "\$5"
fi
exec "$(command -v git)" "\$@"
WRAP
  chmod +x "$dir/git"
}

stub_fiddle() {
  local dir=$1 shown=$2 delivers=${3:-no}
  cat > "$dir/fiddle" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$scratch/fiddle-calls"
if [ "\${1:-}" = "--version" ]; then echo "fiddle 0.1.0 ($shown)"; exit 0; fi
[ "$delivers" = no ] && exit 97
case "\${3:-}" in
  config)
    [ "$delivers" = config-leak ] && printf 'a leaking build prints %s\n' "\$FACTORY_LEDGER_TOKEN" >&2
    echo '{"schema":"fiddle.config.v0","ledger":{"identity":{"kind":"factory","factory":"identities"},"actor":"identities","queue":"toil"}}' ;;
  run)
    if [ "$delivers" = reason-leak ]; then
      printf '{"schema":"fiddle.run.v0","export":{"status":"refused","refusal":"unusable","reason":"a leaking build says %s"},"activation":{"run_id":"00000000-0000-4000-8000-000000000002"}}\n' "\$FACTORY_LEDGER_TOKEN"
      exit 0
    fi
    [ "$delivers" = run-leak ] && printf 'a leaking build prints %s\n' "\$FACTORY_LEDGER_TOKEN" >&2
    echo '{"schema":"fiddle.run.v0","export":{"status":"delivered","records":["00000000-0000-4000-8000-000000000001"]},"activation":{"run_id":"00000000-0000-4000-8000-000000000002"}}' ;;
  *) exit 97 ;;
esac
STUB
  chmod +x "$dir/fiddle"
}

toolbox "$scratch/bin/full"
stub_fiddle "$scratch/bin/full" "$revision"
toolbox "$scratch/bin/git-grep-broken"
stub_fiddle "$scratch/bin/git-grep-broken" "$revision"
mv "$scratch/bin/git-grep-broken/git" "$scratch/bin/git-grep-broken/git-wrapped"
printf '#!/bin/sh\nif [ "$1" = -C ] && [ "$3" = grep ]; then echo "git grep: broken for the contract" >&2; exit 2; fi\nexec "%s" "$@"\n' "$scratch/bin/git-grep-broken/git-wrapped" > "$scratch/bin/git-grep-broken/git"
chmod +x "$scratch/bin/git-grep-broken/git"
toolbox "$scratch/bin/banner-fiddle"
stub_fiddle "$scratch/bin/banner-fiddle" "$revision"
sed -i.orig 's/^if \[ "\${1:-}" = "--version" \]; then echo/if [ "${1:-}" = "--version" ]; then echo "a banner line"; echo/' "$scratch/bin/banner-fiddle/fiddle"
rm -f "$scratch/bin/banner-fiddle/fiddle.orig"
grep -q 'a banner line' "$scratch/bin/banner-fiddle/fiddle" || { echo "CANNOT RUN: the banner stub has no banner line" >&2; exit 2; }
toolbox "$scratch/bin/no-python3" python3
stub_fiddle "$scratch/bin/no-python3" "$revision"
toolbox "$scratch/bin/no-curl" curl
stub_fiddle "$scratch/bin/no-curl" "$revision"
toolbox "$scratch/bin/old-fiddle"
stub_fiddle "$scratch/bin/old-fiddle" "0000000000000000000000000000000000000000"
toolbox "$scratch/bin/delivers"
stub_fiddle "$scratch/bin/delivers" "$revision" config-leak
toolbox "$scratch/bin/run-leak"
stub_fiddle "$scratch/bin/run-leak" "$revision" run-leak
toolbox "$scratch/bin/reason-leak"
stub_fiddle "$scratch/bin/reason-leak" "$revision" reason-leak
toolbox "$scratch/bin/exit-grep" grep
stub_fiddle "$scratch/bin/exit-grep" "$revision"
printf '#!/bin/sh\nfor last; do :; done\ncase "$last" in *config-check*) echo "grep: refuses config-check files for the contract" >&2; exit 2 ;; esac\nexec "%s" "$@"\n' "$(command -v grep)" > "$scratch/bin/exit-grep/grep"
chmod +x "$scratch/bin/exit-grep/grep"
toolbox "$scratch/bin/broken-find" find
stub_fiddle "$scratch/bin/broken-find" "$revision" clean
printf '#!/bin/sh\necho "find: a broken find for the contract" >&2\nexit 2\n' > "$scratch/bin/broken-find/find"
chmod +x "$scratch/bin/broken-find/find"
toolbox "$scratch/bin/no-grep" grep
stub_fiddle "$scratch/bin/no-grep" "$revision"
toolbox "$scratch/bin/no-find" find
stub_fiddle "$scratch/bin/no-find" "$revision"
toolbox "$scratch/bin/broken-grep" grep
stub_fiddle "$scratch/bin/broken-grep" "$revision"
printf '#!/bin/sh\necho "grep: a broken grep for the contract" >&2\nexit 2\n' > "$scratch/bin/broken-grep/grep"
chmod +x "$scratch/bin/broken-grep/grep"

mkdir -p "$scratch/listener"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=127.0.0.1 -addext subjectAltName=IP:127.0.0.1 \
  -keyout "$scratch/listener/key.pem" -out "$scratch/listener/cert.pem" >/dev/null 2>&1 \
  || { echo "CANNOT RUN: openssl made no certificate for the local listener" >&2; exit 2; }
cat > "$scratch/listener/listener.py" <<'PY'
import http.server, os, ssl, sys
cert, key, log, portfile = sys.argv[1:5]
class Handler(http.server.BaseHTTPRequestHandler):
    def answer(self):
        with open(log, "a") as out:
            out.write(self.requestline + " " + ",".join(self.headers.keys()) + "\n")
        if self.path.endswith("/v1/whoami") and self.path.startswith("/newline/"):
            body = b'{"kind":"factory\\n","subject":"identities"}'
        elif self.path.endswith("/v1/whoami"):
            body = b'{"kind":"factory","subject":"identities"}'
        elif self.path.startswith("/correct/v1/records") and self.command == "GET":
            body = b'{"records":[{"id":"00000000-0000-4000-8000-000000000001","type":"run.started","run_id":"00000000-0000-4000-8000-000000000002","occurred_at":"2026-11-26T00:00:00Z","actor":"identities","harness":"fiddle","seq":1,"recorded_at":"2026-11-26T00:00:01Z","written_by":"identities"}],"next":1}'
        elif self.path.startswith("/correct/v1/records"):
            body = b'{"accepted":0,"duplicates":1}'
        else:
            body = ('{"records":[],"echo":"%s"}' % self.headers.get("Authorization", "")).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    do_GET = answer
    do_POST = answer
    def log_message(self, *args):
        pass
server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)
server.socket = context.wrap_socket(server.socket, server_side=True)
with open(portfile + ".part", "w") as out:
    out.write(str(server.server_address[1]))
os.replace(portfile + ".part", portfile)
server.serve_forever()
PY
: > "$scratch/listener/requests"
python3 -I "$scratch/listener/listener.py" "$scratch/listener/cert.pem" "$scratch/listener/key.pem" \
  "$scratch/listener/requests" "$scratch/listener/port" 2>/dev/null &
listener_pid=$!
for _ in $(seq 100); do [ -s "$scratch/listener/port" ] && break; perl -e 'select(undef, undef, undef, 0.1)'; done
[ -s "$scratch/listener/port" ] || { echo "CANNOT RUN: the local listener did not start" >&2; exit 2; }
listener="https://127.0.0.1:$(cat "$scratch/listener/port")"
answer=$(CURL_CA_BUNDLE="$scratch/listener/cert.pem" curl -q --silent --max-time 5 --header 'X-Contract: probe' "$listener/v1/whoami")
[ "$answer" = '{"kind":"factory","subject":"identities"}' ] && grep -q '^GET /v1/whoami .*X-Contract' "$scratch/listener/requests" \
  || { echo "CANNOT RUN: the local listener did not answer and log a trusted request, so a request it never logs proves nothing" >&2; exit 2; }
curl -q --silent --max-time 5 --output /dev/null "$listener/v1/whoami"
untrusted=$?
[ "$untrusted" -eq 60 ] || { echo "CANNOT RUN: curl without the test CA exited $untrusted against the listener, not 60" >&2; exit 2; }
: > "$scratch/listener/requests"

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
  fixture_git -C "$clone" remote set-url origin "https://github.com/snowplow-incubator/snowplow-identities.git"
  fixture_git -C "$clone" config contract.bare "$bare"
  printf '%s\n' "$clone"
}

origin_variant() {
  local name=$1 url=$2 rewrite=${3:-}
  local clone="$scratch/declaration/$name"
  cp -R "$applied" "$clone"
  fixture_git -C "$clone" remote set-url origin "$url"
  [ -z "$rewrite" ] || fixture_git -C "$clone" config "url.$rewrite.insteadOf" "https://github.com/"
  printf '%s\n' "$clone"
}

applied=$(declaration applied peel)
placeholder=$(declaration placeholder APPROVER-TO-BE-NAMED)
owner_lookalike=$(origin_variant owner-lookalike "https://github.com/evil-snowplow-incubator/snowplow-identities.git")
host_lookalike=$(origin_variant host-lookalike "https://github.com.evil.example/snowplow-incubator/snowplow-identities.git")
origin_newline=$(origin_variant origin-newline "https://github.com/snowplow-incubator/snowplow-identities.git")
fixture_git -C "$origin_newline" config remote.origin.url "https://github.com/snowplow-incubator/snowplow-identities.git"$'\n'
origin_empty=$(origin_variant origin-empty "https://github.com/snowplow-incubator/snowplow-identities.git")
fixture_git -C "$origin_empty" config remote.origin.url ""
head_missing=$(origin_variant head-missing "https://github.com/snowplow-incubator/snowplow-identities.git")
fixture_git -C "$head_missing" symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/gone
rewritten=$(origin_variant rewritten "https://github.com/snowplow-incubator/snowplow-identities.git" "https://evil.example/")
accepted_forms=(
  "https://github.com/snowplow-incubator/snowplow-identities"
  "git@github.com:snowplow-incubator/snowplow-identities"
  "git@github.com:snowplow-incubator/snowplow-identities.git"
  "ssh://git@github.com/snowplow-incubator/snowplow-identities"
  "ssh://git@github.com/snowplow-incubator/snowplow-identities.git"
)
accepted_clones=()
for form in "${accepted_forms[@]}"; do
  accepted_clones+=("$(origin_variant "form-${#accepted_clones[@]}" "$form")")
done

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
{ cat "$scratch/doc/toil.toml"; printf '\n["factory"]\nrecord_prefix = "fiddle"\n'; } > "$scratch/doc/quoted-factory.toml"
{ cat "$scratch/doc/toil.toml"; printf '\n[ledger.token]\nenv = "OTHER_TOKEN"\n'; } > "$scratch/doc/token-table.toml"
{ cat "$scratch/doc/toil.toml"; printf '\n[ledger.endpoint]\nenv = "OTHER_URL"\n'; } > "$scratch/doc/endpoint-table.toml"
sed 's/^trigger = "manual"$/trigger = "manual"\n"token" = { env = "OTHER_TOKEN" }/' "$scratch/doc/toil.toml" > "$scratch/doc/quoted-token.toml"
printf '[ledger\nactor = "identities"\n' > "$scratch/doc/invalid.toml"
sed 's/^trigger = "manual"$/trigger = ""/' "$scratch/doc/toil.toml" > "$scratch/doc/empty-trigger.toml"
sed 's/^actor = "identities"$/actor = "identities\\n"/' "$scratch/doc/toil.toml" > "$scratch/doc/actor-newline.toml"
sed 's/^queue = "toil"$/queue = "toil\\n"/' "$scratch/doc/toil.toml" > "$scratch/doc/queue-newline.toml"
sed 's/^trigger = "manual"$/trigger = "manual"\nspool = "\/s\\n"/' "$scratch/doc/toil.toml" > "$scratch/doc/spool-newline.toml"
sed 's/^trigger = "manual"$/trigger = "manual"\nspool = ""/' "$scratch/doc/toil.toml" > "$scratch/doc/spool-empty.toml"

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

shell_flags=()
shell=bash
curlrc=no
run_case() {
  local name=$1 bin=$2 mode=$3; shift 3
  local dir="$scratch/case/$name"
  mkdir -p "$dir/tmp" "$dir/home"
  : > "$scratch/fiddle-calls"
  [ "$curlrc" = yes ] && printf 'verbose\ninsecure\ntrace-ascii = "%s"\n' "$dir/home/curl-trace.txt" > "$dir/home/.curlrc"
  local -a args=()
  [ "$mode" = check ] && args=(--check-prerequisites)
  env -i "HOME=$dir/home" "PATH=$scratch/bin/$bin" "TMPDIR=$dir/tmp" "$@" \
    "$shell" ${shell_flags[@]+"${shell_flags[@]}"} "$script" "${args[@]}" > "$dir/stdout" 2> "$dir/stderr"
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
  said "$name" "13 of 13 prerequisites present" && { ok=no; why="$why; it also claims every prerequisite"; }
  verdict "control $name" "$ok" "${why#; }"
}

case_env < <(with "")
run_case all-present full check "${vars[@]}"
ok=yes; why=""
exited all-present 0 || { ok=no; why="exit $(cat "$scratch/case/all-present/exit"), not 0"; }
said all-present "13 of 13 prerequisites present" || { ok=no; why="$why; no \"13 of 13 prerequisites present\""; }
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
refusal url-userinfo full "FACTORY_LEDGER_URL=https://user-$sentinel:pass-word-sentinel@ledger.example" "prerequisite FACTORY_LEDGER_URL: missing: holds an @" FACTORY_LEDGER_URL
said url-userinfo "pass-word-sentinel" && ok=no || ok=yes
verdict "the userinfo control echoes no password" "$ok" "the password in the URL is in the output"
refusal url-at-after-slash full "FACTORY_LEDGER_URL=https://u:pass-path-sentinel/w@ledger.example" "prerequisite FACTORY_LEDGER_URL: missing: holds an @" FACTORY_LEDGER_URL
said url-at-after-slash "pass-path-sentinel" && ok=no || ok=yes
verdict "the @-after-slash control echoes no part of the URL" "$ok" "the URL is in the output"
refusal url-unset full "FACTORY_LEDGER_URL" "prerequisite FACTORY_LEDGER_URL: missing: unset" FACTORY_LEDGER_URL
refusal config-observed full "FIDDLE_LEDGER_CONFIG=$scratch/doc/observed.toml" "prerequisite FIDDLE_LEDGER_CONFIG: missing: the document has a factory table or key" FIDDLE_LEDGER_CONFIG
refusal config-quoted-factory full "FIDDLE_LEDGER_CONFIG=$scratch/doc/quoted-factory.toml" "prerequisite FIDDLE_LEDGER_CONFIG: missing: the document has a factory table or key" FIDDLE_LEDGER_CONFIG
refusal config-token-table full "FIDDLE_LEDGER_CONFIG=$scratch/doc/token-table.toml" "prerequisite FIDDLE_LEDGER_CONFIG: missing: [ledger] has a token key in some form" FIDDLE_LEDGER_CONFIG
refusal config-endpoint-table full "FIDDLE_LEDGER_CONFIG=$scratch/doc/endpoint-table.toml" "prerequisite FIDDLE_LEDGER_CONFIG: missing: [ledger] has an endpoint key in some form" FIDDLE_LEDGER_CONFIG
refusal config-quoted-token full "FIDDLE_LEDGER_CONFIG=$scratch/doc/quoted-token.toml" "prerequisite FIDDLE_LEDGER_CONFIG: missing: [ledger] has a token key in some form" FIDDLE_LEDGER_CONFIG
refusal config-empty-trigger full "FIDDLE_LEDGER_CONFIG=$scratch/doc/empty-trigger.toml" "prerequisite FIDDLE_LEDGER_CONFIG: missing: [ledger] trigger is present and is not manual" FIDDLE_LEDGER_CONFIG
refusal config-actor-newline full "FIDDLE_LEDGER_CONFIG=$scratch/doc/actor-newline.toml" 'prerequisite FIDDLE_LEDGER_CONFIG: missing: [ledger] actor is "identities\n", not "identities"' FIDDLE_LEDGER_CONFIG
refusal config-queue-newline full "FIDDLE_LEDGER_CONFIG=$scratch/doc/queue-newline.toml" 'prerequisite FIDDLE_LEDGER_CONFIG: missing: [ledger] queue is "toil\n", and jira:ISP-263 runs on the queue toil' FIDDLE_LEDGER_CONFIG
refusal origin-newline full "FIDDLE_LEDGER_DECLARATION=$origin_newline" "prerequisite declaration: missing: the origin URL of the clone holds a control character" declaration
refusal config-spool-newline full "FIDDLE_LEDGER_CONFIG=$scratch/doc/spool-newline.toml" "prerequisite FIDDLE_LEDGER_CONFIG: missing: [ledger] spool" FIDDLE_LEDGER_CONFIG
refusal config-spool-empty full "FIDDLE_LEDGER_CONFIG=$scratch/doc/spool-empty.toml" "prerequisite FIDDLE_LEDGER_CONFIG: missing: [ledger] spool" FIDDLE_LEDGER_CONFIG
refusal origin-empty full "FIDDLE_LEDGER_DECLARATION=$origin_empty" "prerequisite declaration: missing: the origin URL of the clone is empty" declaration
refusal origin-head-missing full "FIDDLE_LEDGER_DECLARATION=$head_missing" "prerequisite declaration: missing: origin/gone does not resolve in the clone" declaration
refusal fiddle-banner banner-fiddle "" "prerequisite fiddle: missing: the answer of fiddle --version is not exactly one line" fiddle
refusal config-invalid full "FIDDLE_LEDGER_CONFIG=$scratch/doc/invalid.toml" "prerequisite FIDDLE_LEDGER_CONFIG: missing: the document is not valid TOML" FIDDLE_LEDGER_CONFIG
refusal origin-owner-lookalike full "FIDDLE_LEDGER_DECLARATION=$owner_lookalike" "prerequisite declaration: missing: the origin of the clone is not github.com/snowplow-incubator/snowplow-identities" declaration
refusal origin-host-lookalike full "FIDDLE_LEDGER_DECLARATION=$host_lookalike" "prerequisite declaration: missing: the origin of the clone is not github.com/snowplow-incubator/snowplow-identities" declaration
refusal origin-rewritten full "FIDDLE_LEDGER_DECLARATION=$rewritten" "prerequisite declaration: missing: a url insteadOf rule rewrites the origin" declaration
for index in "${!accepted_clones[@]}"; do
  case_env < <(with "FIDDLE_LEDGER_DECLARATION=${accepted_clones[$index]}")
  run_case "origin-form-$index" full check "${vars[@]}"
  ok=yes; why=""
  exited "origin-form-$index" 0 || { ok=no; why="exit $(cat "$scratch/case/origin-form-$index/exit"), not 0"; }
  said "origin-form-$index" "prerequisite declaration: present:" || { ok=no; why="$why; the declaration is not present"; }
  verdict "the origin form ${accepted_forms[$index]} is present" "$ok" "${why#; }"
done
refusal queue-mismatch full "FIDDLE_LEDGER_LIVE_INVOCATION=cve" 'prerequisite FIDDLE_LEDGER_CONFIG: missing: [ledger] queue is "toil", and cve runs on the queue cve' FIDDLE_LEDGER_CONFIG
refusal spool-unset full "FACTORY_LEDGER_SPOOL" "prerequisite spool: missing:" spool
refusal declaration-unset full "FIDDLE_LEDGER_DECLARATION" "prerequisite declaration: missing: FIDDLE_LEDGER_DECLARATION is unset" declaration
refusal declaration-placeholder full "FIDDLE_LEDGER_DECLARATION=$placeholder" "prerequisite declaration: missing: origin/main:.factory still holds APPROVER-TO-BE-NAMED" declaration
refusal fiddle-without-export old-fiddle "" "prerequisite fiddle: missing: revision 0000000000000000000000000000000000000000 is not in this repository" fiddle
refusal curl-absent no-curl "" "prerequisite curl: missing: not on the PATH" curl
refusal declaration-git-grep-broken git-grep-broken "" "prerequisite declaration: missing: git grep could not read origin/main:.factory" declaration
refusal python3-absent no-python3 "" "prerequisite python3: missing: not on the PATH" python3
refusal url-braces full "FACTORY_LEDGER_URL=https://{a,b}.example" "prerequisite FACTORY_LEDGER_URL: missing: holds a { or a }" FACTORY_LEDGER_URL
refusal url-bracket-in-path full "FACTORY_LEDGER_URL=https://ledger.example/x[1-2]" "prerequisite FACTORY_LEDGER_URL: missing: holds a [ or a ] outside a bracketed host" FACTORY_LEDGER_URL
refusal url-bracket-after-host full "FACTORY_LEDGER_URL=https://[::1]:8443/x[1-2]" "prerequisite FACTORY_LEDGER_URL: missing: holds a [ or a ] outside a bracketed host" FACTORY_LEDGER_URL
refusal grep-absent no-grep "" "prerequisite grep: missing: not on the PATH" grep
refusal find-absent no-find "" "prerequisite find: missing: not on the PATH" find
refusal url-no-host full "FACTORY_LEDGER_URL=https://:443" "prerequisite FACTORY_LEDGER_URL: missing: names no host" FACTORY_LEDGER_URL
refusal url-empty-brackets full "FACTORY_LEDGER_URL=https://[]:443" "prerequisite FACTORY_LEDGER_URL: missing: names no host" FACTORY_LEDGER_URL
refusal url-blank full "FACTORY_LEDGER_URL=https:// " "prerequisite FACTORY_LEDGER_URL: missing: holds a blank or a control character" FACTORY_LEDGER_URL
refusal url-bracket-nonhex full "FACTORY_LEDGER_URL=https://[zz]:443" "prerequisite FACTORY_LEDGER_URL: missing: names no host" FACTORY_LEDGER_URL
refusal url-bracket-nocolon full "FACTORY_LEDGER_URL=https://[abc]" "prerequisite FACTORY_LEDGER_URL: missing: names no host" FACTORY_LEDGER_URL
case_env < <(with "FACTORY_LEDGER_URL=https://[::1]:8443/ledger")
run_case url-bracketed-host full check "${vars[@]}"
ok=yes; why=""
exited url-bracketed-host 0 || { ok=no; why="exit $(cat "$scratch/case/url-bracketed-host/exit"), not 0"; }
said url-bracketed-host "prerequisite FACTORY_LEDGER_URL: present: https://[::1]:8443/ledger" || { ok=no; why="$why; a bracketed host with a port is not present"; }
verdict "a bracketed host with a digit port is present" "$ok" "${why#; }"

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
said live-ledger-closed "13 of 13 prerequisites present" || { ok=no; why="$why; the prerequisites did not all hold, so the case does not reach the ledger"; }
said live-ledger-closed "CANNOT RUN: the ledger did not answer GET /v1/whoami" || { ok=no; why="$why; the refusal does not name whoami"; }
said live-ledger-closed "PASS" && { ok=no; why="$why; it printed PASS"; }
said live-ledger-closed "baseline written" && { ok=no; why="$why; it printed a baseline success line"; }
grep -q ' run ' "$scratch/case/live-ledger-closed/fiddle-calls" && { ok=no; why="$why; it ran fiddle"; }
verdict "control live-ledger-closed" "$ok" "${why#; }"

xtrace() {
  local name=$1 mode=$2; shift 2
  case_env < <(with "")
  run_case "$name" full "$mode" "${vars[@]}" "$@"
  controls=$((controls + 1))
  local ok=yes why=""
  exited "$name" 2 || { ok=no; why="exit $(cat "$scratch/case/$name/exit"), not 2"; }
  said "$name" "CANNOT RUN: xtrace is on" || { ok=no; why="$why; the refusal does not name xtrace"; }
  said "$name" "13 of 13 prerequisites present" && { ok=no; why="$why; it ran the checks under a trace"; }
  grep -qF -- "$sentinel" "$scratch/case/$name/stdout" "$scratch/case/$name/stderr" && { ok=no; why="$why; the token is in the output"; }
  verdict "control $name" "$ok" "${why#; }"
}

shell_flags=(-x)
xtrace xtrace-check check
xtrace xtrace-live live
shell_flags=()
xtrace xtrace-shellopts check "SHELLOPTS=xtrace"

curlrc_case() {
  local name=$1 url=$2
  curlrc=yes
  case_env < <(with "FACTORY_LEDGER_URL=$url")
  run_case "$name" full live "${vars[@]}"
  curlrc=no
  controls=$((controls + 1))
  local ok=yes why=""
  exited "$name" 2 || { ok=no; why="exit $(cat "$scratch/case/$name/exit"), not 2"; }
  said "$name" "CANNOT RUN: the ledger did not answer GET /v1/whoami" || { ok=no; why="$why; the refusal does not name whoami"; }
  [ -e "$scratch/case/$name/home/curl-trace.txt" ] && { ok=no; why="$why; curl read the .curlrc and wrote its trace"; }
  [ -s "$scratch/listener/requests" ] && { ok=no; why="$why; a request reached the listener: $(head -1 "$scratch/listener/requests")"; }
  grep -q ' run ' "$scratch/case/$name/fiddle-calls" && { ok=no; why="$why; it ran fiddle"; }
  verdict "control $name" "$ok" "${why#; }"
}

curlrc_case live-curlrc-closed "$closed"
curlrc_case live-curlrc-listener "$listener"

case_env < <(with "FACTORY_LEDGER_URL=$listener/echo")
run_case live-after-run delivers live "${vars[@]}" "CURL_CA_BUNDLE=$scratch/listener/cert.pem"
controls=$((controls + 1))
ok=yes; why=""
exited live-after-run 1 || { ok=no; why="exit $(cat "$scratch/case/live-after-run/exit"), not 1"; }
grep -q ' run ' "$scratch/case/live-after-run/fiddle-calls" || { ok=no; why="$why; fiddle run did not start, so the case does not test a failure after the run"; }
said live-after-run "FAIL: a file of the request GET /v1/records" || { ok=no; why="$why; no FAIL line for the echoed token"; }
said live-after-run "files the script wrote held the token and were deleted" || { ok=no; why="$why; the exit sweep did not delete the config check stderr that held the token"; }
said live-after-run "CANNOT RUN" && { ok=no; why="$why; it printed CANNOT RUN after the run started"; }
said live-after-run "PASS" && { ok=no; why="$why; it printed PASS"; }
grep -q '^GET /echo/v1/records' "$scratch/listener/requests" || { ok=no; why="$why; the records request did not reach the listener"; }
verdict "control live-after-run" "$ok" "${why#; }"

: > "$scratch/listener/requests"
case_env < <(with "FACTORY_LEDGER_URL=$listener/correct")
run_case live-leak-before-pass run-leak live "${vars[@]}" "CURL_CA_BUNDLE=$scratch/listener/cert.pem"
controls=$((controls + 1))
ok=yes; why=""
exited live-leak-before-pass 1 || { ok=no; why="exit $(cat "$scratch/case/live-leak-before-pass/exit"), not 1"; }
grep -q '^POST /correct/v1/records' "$scratch/listener/requests" || { ok=no; why="$why; the replay did not reach the listener, so the case stops before the PASS line"; }
grep -qF "PASS" "$scratch/case/live-leak-before-pass/stdout" && { ok=no; why="$why; stdout holds a PASS line"; }
said live-leak-before-pass "files the script wrote held the token and were deleted" || { ok=no; why="$why; no FAIL line for the leaked run stderr"; }
verdict "control live-leak-before-pass" "$ok" "${why#; }"

case_env < <(with "FACTORY_LEDGER_URL=$closed")
run_case live-grep-broken broken-grep live "${vars[@]}"
controls=$((controls + 1))
ok=yes; why=""
exited live-grep-broken 2 || { ok=no; why="exit $(cat "$scratch/case/live-grep-broken/exit"), not 2"; }
said live-grep-broken "CANNOT RUN: grep could not read" || { ok=no; why="$why; the refusal does not name grep"; }
said live-grep-broken "PASS" && { ok=no; why="$why; it printed PASS"; }
lines=$(cat "$scratch/case/live-grep-broken/stdout" "$scratch/case/live-grep-broken/stderr" | grep -c 'grep could not read')
[ "$lines" -eq 1 ] || { ok=no; why="$why; the grep refusal is printed $lines times, not once"; }
verdict "control live-grep-broken" "$ok" "${why#; }"

case_env < <(with "FACTORY_LEDGER_URL=$listener/correct")
run_case live-run-report-leak reason-leak live "${vars[@]}" "CURL_CA_BUNDLE=$scratch/listener/cert.pem"
controls=$((controls + 1))
ok=yes; why=""
exited live-run-report-leak 1 || { ok=no; why="exit $(cat "$scratch/case/live-run-report-leak/exit"), not 1"; }
grep -q ' run ' "$scratch/case/live-run-report-leak/fiddle-calls" || { ok=no; why="$why; fiddle run did not start"; }
said live-run-report-leak "FAIL: the run report held the token" || { ok=no; why="$why; no FAIL line for the run report"; }
grep -qF -- "$sentinel" "$scratch/case/live-run-report-leak/stdout" "$scratch/case/live-run-report-leak/stderr" && { ok=no; why="$why; the token is in the output"; }
[ -z "$(find "$scratch/case/live-run-report-leak/tmp" -name run.json)" ] || { ok=no; why="$why; run.json was kept"; }
verdict "control live-run-report-leak" "$ok" "${why#; }"

case_env < <(with "FACTORY_LEDGER_URL=$listener/correct")
run_case live-scan-refused-at-exit exit-grep live "${vars[@]}" "CURL_CA_BUNDLE=$scratch/listener/cert.pem"
controls=$((controls + 1))
ok=yes; why=""
exited live-scan-refused-at-exit 2 || { ok=no; why="exit $(cat "$scratch/case/live-scan-refused-at-exit/exit"), not 2"; }
said live-scan-refused-at-exit "CANNOT RUN: fiddle config check exited 97" || { ok=no; why="$why; the lane did not stop at config check, so the refusal is not inside the exit scan"; }
said live-scan-refused-at-exit "grep could not read" || { ok=no; why="$why; the exit scan did not refuse"; }
left=$(find "$scratch/case/live-scan-refused-at-exit/tmp" -name 'live-factory-ledger-list-*' | wc -l | tr -d ' ')
[ "$left" -eq 0 ] || { ok=no; why="$why; the refusal inside the exit scan left $left scan lists"; }
verdict "control live-scan-refused-at-exit" "$ok" "${why#; }"

: > "$scratch/listener/requests"
case_env < <(with "FACTORY_LEDGER_URL=$listener/correct")
run_case live-find-broken broken-find live "${vars[@]}" "CURL_CA_BUNDLE=$scratch/listener/cert.pem"
controls=$((controls + 1))
ok=yes; why=""
exited live-find-broken 1 || { ok=no; why="exit $(cat "$scratch/case/live-find-broken/exit"), not 1"; }
grep -q '^POST /correct/v1/records' "$scratch/listener/requests" || { ok=no; why="$why; the replay did not reach the listener, so the case stops before the scan before PASS"; }
lines=$(cat "$scratch/case/live-find-broken/stdout" "$scratch/case/live-find-broken/stderr" | grep -c 'find could not list')
[ "$lines" -eq 1 ] || { ok=no; why="$why; the find refusal is printed $lines times, not once"; }
said live-find-broken "PASS" && { ok=no; why="$why; it printed PASS"; }
verdict "control live-find-broken" "$ok" "${why#; }"

case_env < <(with "FACTORY_LEDGER_URL=$listener/newline")
run_case live-whoami-newline full live "${vars[@]}" "CURL_CA_BUNDLE=$scratch/listener/cert.pem"
controls=$((controls + 1))
ok=yes; why=""
exited live-whoami-newline 2 || { ok=no; why="exit $(cat "$scratch/case/live-whoami-newline/exit"), not 2"; }
said live-whoami-newline 'CANNOT RUN: GET /v1/whoami answered a token of kind "factory\n"' || { ok=no; why="$why; the refusal does not quote the kind with its newline"; }
grep -q ' run \| config ' "$scratch/case/live-whoami-newline/fiddle-calls" && { ok=no; why="$why; it ran fiddle"; }
verdict "control live-whoami-newline" "$ok" "${why#; }"

old_bash_note=""
if [ "$old_bash_runs" = yes ]; then
  shell=$old_bash
  case_env < <(with "FACTORY_LEDGER_URL=$closed")
  run_case live-old-bash full live "${vars[@]}"
  shell=bash
  controls=$((controls + 1))
  ok=yes; why=""
  exited live-old-bash 2 || { ok=no; why="exit $(cat "$scratch/case/live-old-bash/exit"), not 2"; }
  said live-old-bash "13 of 13 prerequisites present" || { ok=no; why="$why; the checks did not all hold under bash $old_major.$old_minor"; }
  said live-old-bash "the ledger did not answer GET /v1/whoami (curl: (7)" || { ok=no; why="$why; curl did not try the request under bash $old_major.$old_minor"; }
  said live-old-bash "unbound variable" && { ok=no; why="$why; bash $old_major.$old_minor stopped on an unbound variable"; }
  verdict "control live-old-bash (bash $old_major.$old_minor)" "$ok" "${why#; }"
else
  old_bash_note="live-old-bash cannot run: no bash older than 4.4 (set FIDDLE_CONTRACT_OLD_BASH)"
fi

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
lists=$(find "$scratch"/case/*/tmp -name 'live-factory-ledger-list-*' | wc -l | tr -d ' ')
[ "$lists" -eq 0 ] && ok=yes || ok=no
verdict "no scan list is left in any case" "$ok" "$lists scan lists were left"

scan "$scratch/case" "$scratch/listener"
[ "${#leaked[@]}" -eq 0 ] && ok=yes || ok=no
verdict "the token is in no file under the case directories, their HOME directories and the listener ($scanned files over $cases cases, $written written by the script)" "$ok" "the token is in ${leaked[*]:-}"

echo "controls: $controls"
if [ -n "$old_bash_note" ]; then
  echo "$held of $checks checks hold; $old_bash_note"
else
  echo "$held of $checks checks hold"
fi
if [ "$held" -ne "$checks" ]; then
  printf 'failed: %s\n' "${failures[@]}"
  echo "LEDGER CONTRACT: FAIL"
  exit 1
fi
if [ -n "$old_bash_note" ]; then
  echo "LEDGER CONTRACT: CANNOT RUN: $old_bash_note"
  exit 2
fi
echo "LEDGER CONTRACT: PASS"
