#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
self="scripts/tests/factory-doc-contracts.sh"

runtime_doc="docs/technical/factory-observed-runtime.md"
operations_doc="docs/factory/observed-operations.md"
records_adr="docs/technical/decisions/096-observed-capability-records-and-extension-boundaries.md"
profiles_adr="docs/technical/decisions/097-agent-profiles-and-independent-acceptance.md"
system_doc="docs/technical/SYSTEM.md"
exit_source="crates/fiddle-cli/src/exit.rs"
factory_source="crates/fiddle-cli/src/factory.rs"
cli_source="crates/fiddle-cli/src/cli.rs"

for tool in git grep awk perl sed sort comm mktemp cmp; do
  command -v "$tool" >/dev/null 2>&1 || { echo "CANNOT RUN: $tool is not on the PATH" >&2; exit 2; }
done
for source in "$exit_source" "$factory_source" "$cli_source" scripts/check-adr-cites.sh; do
  [ -s "$root/$source" ] || { echo "CANNOT RUN: $source is absent, so nothing can be derived from it" >&2; exit 2; }
done

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

corpus="$scratch/corpus"
words="$scratch/words"
files="$scratch/files"
(cd "$root" && git ls-files -co --exclude-standard -- Cargo.toml crates scripts tests workflows .config \
  | grep -vxF "$self" | grep -v '/target/' | grep -E '\.(rs|toml|sh)$' ) > "$scratch/code-files"
[ -s "$scratch/code-files" ] || { echo "CANNOT RUN: no code file to resolve a citation against" >&2; exit 2; }
(cd "$root" && while IFS= read -r file; do cat -- "$file" 2>/dev/null; printf '\n'; done < "$scratch/code-files") > "$corpus"
grep -aoE '[A-Za-z_][A-Za-z0-9_]*' "$corpus" | sort -u > "$words"
declare -A known=() dotted=() existing=() spelled=()
while IFS= read -r word; do known[$word]=1; done < "$words"
[ "${#known[@]}" -gt 1000 ] || { echo "CANNOT RUN: the code gave ${#known[@]} identifiers, too few to resolve a citation" >&2; exit 2; }
(cd "$root" && git ls-files) > "$files"
(cd "$root" && git ls-files | sed -n 's|/[^/]*$||p' | sort -u) > "$scratch/dirs"
while IFS= read -r path; do existing[$path]=1; done < <(cat "$files" "$scratch/dirs")
code_files=$(wc -l < "$scratch/code-files" | tr -d ' ')
perl -0ne 'while (/#\[arg\(((?:[^()]|\((?:[^()]|\([^()]*\))*\))*)\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub\s+)?(\w+)\s*:/g) { my ($a, $n) = ($1, $2); if ($a =~ /\blong\s*=\s*"([^"]+)"/) { print "--$1\n" } elsif ($a =~ /\blong\b/) { (my $f = $n) =~ s/_/-/g; print "--$f\n" } }' \
  "$root/$cli_source" | sort -u > "$scratch/flags"
[ "$(wc -l < "$scratch/flags")" -ge 10 ] || { echo "CANNOT RUN: $cli_source gave fewer than 10 clap arguments" >&2; exit 2; }
awk '/^const SCHEMA_KEYS: &\[&str\] = &\[/ { inside = 1; next } inside && /^\];/ { inside = 0 } inside' "$root/crates/fiddle-cli/src/config.rs" \
  | grep -oE '"[a-z_]+"' | tr -d '"' | sort -u > "$scratch/schema-keys"
[ "$(wc -l < "$scratch/schema-keys")" -ge 50 ] || { echo "CANNOT RUN: SCHEMA_KEYS in crates/fiddle-cli/src/config.rs gave fewer than 50 keys" >&2; exit 2; }

awk '/^pub const [A-Z_]*: u8 = [0-9]+;/ { gsub(/;/, "", $NF); print $NF } /=> [0-9]+,?$/ { gsub(/,/, "", $NF); print $NF }' \
  "$root/$exit_source" > "$scratch/exits-written"
grep -oE '^const EXIT_INTERRUPTED: i32 = [0-9]+;' "$root/crates/fiddle-cli/src/main.rs" | sed -E 's/.*= ([0-9]+);/\1/' > "$scratch/exit-interrupted"
[ -s "$scratch/exit-interrupted" ] || { echo "CANNOT RUN: crates/fiddle-cli/src/main.rs defines no EXIT_INTERRUPTED" >&2; exit 2; }
sort -un "$scratch/exits-written" "$scratch/exit-interrupted" > "$scratch/exits"
grep -oE 'code\(fiddle::factory::[a-z_]+\)' "$root/$factory_source" \
  | sed -e 's/^code(//' -e 's/)$//' | sort -u > "$scratch/diagnostics"
cat > "$scratch/exits.pl" <<'PERL'
my ($exit_rs, $factory_rs) = @ARGV;
open my $e, '<', $exit_rs or die; my %const; my %num;
while (<$e>) {
  $const{$1} = $2 if /pub const ([A-Z_]+): u8 = (\d+);/;
  if (/=>\s*([A-Z_0-9]+),?\s*$/) { my $v = $1; $v = $const{$v} if exists $const{$v}; $num{$_} = $v for /Exit::([A-Za-z]+)\b(?!\()/g; }
}
open my $f, '<', $factory_rs or die; my $src = do { local $/; <$f> };
my ($enum) = $src =~ /pub enum FactoryError \{(.*?)\n\}/s or die "no FactoryError\n";
my %code; my $pending;
for (split /\n/, $enum) {
  $pending = $1 if /code\(fiddle::factory::(\w+)\)/;
  if (/^    ([A-Z]\w*)\b/ && defined $pending) { $code{$1} = $pending; undef $pending; }
}
my ($body) = $src =~ /pub fn exit\(&self\) -> Exit<'static> \{(.*?)\n    \}\n/s or die "no exit fn\n";
my @seen;
for (split /\n/, $body) {
  push @seen, $1 while /FactoryError::(\w+)/g;
  if (/=> Exit::(\w+)/) { my $n = $num{$1}; die "Exit::$1 has no number\n" unless defined $n;
    for my $v (@seen) { print "fiddle::factory::$code{$v} $n\n" if exists $code{$v}; } @seen = (); }
}
PERL
perl "$scratch/exits.pl" "$root/$exit_source" "$root/$factory_source" | sort -u > "$scratch/diagnostic-exits" \
  || { echo "CANNOT RUN: FactoryError::exit in $factory_source cannot be read" >&2; exit 2; }
[ "$(wc -l < "$scratch/diagnostic-exits")" -eq "$(wc -l < "$scratch/diagnostics")" ] \
  || { echo "CANNOT RUN: FactoryError::exit assigns $(wc -l < "$scratch/diagnostic-exits") of $(wc -l < "$scratch/diagnostics") diagnostic codes an exit" >&2; exit 2; }
[ "$(wc -l < "$scratch/exits")" -ge 7 ] || { echo "CANNOT RUN: $exit_source and EXIT_INTERRUPTED gave fewer than 7 exit codes, so the exit table cannot be compared" >&2; exit 2; }
[ "$(wc -l < "$scratch/diagnostics")" -ge 30 ] || { echo "CANNOT RUN: $factory_source gave fewer than 30 diagnostic codes" >&2; exit 2; }

failures=()
checked=0
skipped=0

fail() {
  failures+=("$1")
}

prose() {
  awk '/^[ \t]*(```|~~~)/ { fenced = !fenced; next } !fenced' "$1"
}

fenced() {
  block "" "$1"
}

block() {
  awk -v want="$1" '
    /^[ \t]*(```|~~~)/ {
      if (!inside) { inside = 1; lang = $0; sub(/^[ \t]*(```|~~~)[ \t]*/, "", lang); sub(/[ \t].*$/, "", lang) } else { inside = 0 }
      next
    }
    inside && (want == "" || lang == want)' "$2"
}

cites_of() {
  grep -m1 '^Cites:' "$1" | sed 's/^Cites:[[:blank:]]*//' | tr ',' '\n' \
    | sed -e 's/^[[:blank:]]*//' -e 's/[[:blank:]]*$//' | grep -v '^$' || true
}

verbatim() {
  local token=$1
  if [ -z "${spelled[$token]:-}" ]; then
    if grep -aqwF -- "$token" "$corpus"; then
      spelled[$token]=yes
    else
      spelled[$token]=no
    fi
  fi
  [ "${spelled[$token]}" = yes ]
}

resolves_as_code() {
  local token=$1 leaf=${1##*::}
  if [[ "$token" == *::* ]]; then
    verbatim "$token"
    return
  fi
  case "$leaf" in
    *.*|*-*)
      if [ -z "${dotted[$leaf]:-}" ]; then
        if grep -aqE -- "(^|[^A-Za-z0-9_.-])${leaf//./\\.}(\$|[^A-Za-z0-9_.-])" "$corpus"; then dotted[$leaf]=yes; else dotted[$leaf]=no; fi
      fi
      [ "${dotted[$leaf]}" = yes ] ;;
    *) [ -n "${known[$leaf]:-}" ] ;;
  esac
}

is_path() {
  case "$1" in
    crates/*|scripts/*|docs/*|tests/*|workflows/*|skills/*|hooks/*|.config/*) return 0 ;;
    *) return 1 ;;
  esac
}

path_exists() {
  local path=$1
  [[ "$path" == *::* ]] && return 1
  path=${path%/}
  [ -n "${existing[$path]:-}" ]
}

check_cites() {
  local label=$1 file=$2 entry count=0
  while IFS= read -r entry; do
    count=$((count + 1))
    checked=$((checked + 1))
    if is_path "$entry" && [[ "$entry" == *::* ]]; then
      fail "$label: Cites: $entry: a path cannot carry a symbol"
    elif is_path "$entry"; then
      path_exists "$entry" || fail "$label: Cites: $entry names no file or directory that git tracks"
    elif ! resolves_as_code "$entry"; then
      fail "$label: Cites: $entry resolves to nothing in the code"
    fi
  done < <(cites_of "$file")
  [ "$count" -gt 0 ] || fail "$label: has no Cites: line"
}

check_body() {
  local label=$1 file=$2 origin=$3 token target
  while IFS= read -r token; do
    if is_path "$token" && [[ "$token" == *::* ]]; then
      checked=$((checked + 1))
      fail "$label: the body names $token: a path cannot carry a symbol"
    elif is_path "$token"; then
      checked=$((checked + 1))
      path_exists "$token" || fail "$label: the body names $token, and git tracks no such file or directory"
    elif [[ "$token" =~ ^(--[a-z][a-z0-9-]*)( [^ ]+)?$ ]]; then
      checked=$((checked + 1))
      is_flag "${BASH_REMATCH[1]}" || fail "$label: the body names the flag ${BASH_REMATCH[1]}, which is neither a clap argument of $cli_source nor a quoted argument in the code"
    elif [[ "$token" =~ ^\[([a-z_]+(\.[a-z_]+)*)\]( ([a-z_]+))?$ ]]; then
      checked=$((checked + 1))
      is_table "${BASH_REMATCH[1]}" "${BASH_REMATCH[4]}" || fail "$label: the body names the table $token, and SCHEMA_KEYS in crates/fiddle-cli/src/config.rs does not hold each of its keys"
    elif [[ "$token" =~ ^[A-Za-z_][A-Za-z0-9_-]*((::|\.)[A-Za-z_][A-Za-z0-9_-]*)*$ ]]; then
      checked=$((checked + 1))
      resolves_as_code "$token" || fail "$label: the body names \`$token\`, which resolves to nothing in the code"
    else
      skipped=$((skipped + 1))
    fi
  done < <(prose "$file" | grep -oE '`[^`]+`' | tr -d '`' | sort -u)
  while IFS= read -r target; do
    checked=$((checked + 1))
    target=${target%%#*}
    [ -n "$target" ] || continue
    [ -e "$origin/$target" ] || fail "$label: the link $target resolves to no file"
  done < <(prose "$file" | grep -oE '\]\([^)]+\)' | sed -e 's/^](//' -e 's/)$//' | grep -vE '^(https?:|mailto:|#)' || true)
}

uses_of() {
  perl -0ne 'while (/^[ \t]*(use\s[^;]*;)/gms) { my $u = $1; $u =~ s/\s+/ /g; $u =~ s/\{ /{/g; $u =~ s/,? \}/}/g; print "$u\n"; }'
}

check_imports() {
  local file=$1 statement count=0
  while IFS= read -r statement; do
    count=$((count + 1))
    checked=$((checked + 1))
    grep -qxF -- "$statement" "$scratch/fixture-uses" \
      || fail "runtime: the recipe imports \"$statement\", and no use statement of the fixture is that text"
  done < <(block rust "$file" | uses_of)
  [ "$count" -gt 0 ] || fail "runtime: the recipe shows no use statement to compare with the fixture"
}

is_flag() {
  grep -qxF -- "$1" "$scratch/flags" || grep -aqF -- "\"$1\"" "$corpus"
}

is_table() {
  local path=$1 key=$2 segment
  for segment in ${path//./ } $key; do
    grep -qxF -- "$segment" "$scratch/schema-keys" || return 1
  done
}

commands() {
  perl -0pe 's/\\\n[ \t]*/ /g' | sed -E -e 's/^[[:blank:]]*\$ //' -e 's/^[[:blank:]]*([A-Za-z_][A-Za-z0-9_]*=[^[:blank:]]*[[:blank:]]+)+//' \
    | grep -E '^[[:blank:]]*(nix develop -c )?fiddle( |$)' || true
}

check_toml() {
  local label=$1 file=$2 part
  while IFS= read -r part; do
    checked=$((checked + 1))
    grep -qxF -- "$part" "$scratch/schema-keys" \
      || fail "$label: a fenced TOML block names $part, which SCHEMA_KEYS in crates/fiddle-cli/src/config.rs does not hold"
  done < <(block toml "$file" \
    | perl -ne 's/^((?:[^"\x27#]|"[^"]*"|\x27[^\x27]*\x27)*)#.*$/$1/; if (/^\s*\[\[?\s*([^\]"\x27]+?)\s*\]\]?\s*$/) { print "$_\n" for map { s/^\s+|\s+$//gr } split /\./, $1 } elsif (/^\s*([A-Za-z0-9_-]+(?:\s*\.\s*[A-Za-z0-9_-]+)*)\s*=/) { print "$_\n" for split /\s*\.\s*/, $1 }')
}

check_commands() {
  local label=$1 file=$2 flag field
  while IFS= read -r flag; do
    checked=$((checked + 1))
    grep -qxF -- "$flag" "$scratch/flags" \
      || fail "$label: a fiddle command passes $flag, and $cli_source defines no such argument"
  done < <(fenced "$file" | commands | grep -oE -- '--[A-Za-z0-9][A-Za-z0-9-]*' | sort -u)
}

check_exits() {
  local file=$1 code
  grep -oE '^[[:blank:]]*\|[[:blank:]]*[0-9]+[[:blank:]]*\|' "$file" | grep -oE '[0-9]+' | sort -n > "$scratch/exit-rows"
  sort -un "$scratch/exit-rows" > "$scratch/documented-exits"
  while read -r rows code; do
    checked=$((checked + 1))
    fail "operations: the exit table has $rows rows for exit $code"
  done < <(uniq -c "$scratch/exit-rows" | awk '$1 > 1')
  while IFS= read -r code; do
    checked=$((checked + 1))
    grep -qxF "$code" "$scratch/documented-exits" \
      || fail "operations: $exit_source or EXIT_INTERRUPTED gives exit $code, and the exit table has no row for it"
  done < "$scratch/exits"
  while IFS= read -r code; do
    checked=$((checked + 1))
    grep -qxF "$code" "$scratch/exits" \
      || fail "operations: the exit table has a row for exit $code, which neither $exit_source nor EXIT_INTERRUPTED gives"
  done < "$scratch/documented-exits"
}

check_diagnostics() {
  local file=$1 code exit_code row rows
  while read -r code exit_code; do
    checked=$((checked + 1))
    rows=$(grep -cF -- "| \`$code\` |" "$file" || true)
    row=$(grep -F -- "| \`$code\` |" "$file" | head -1)
    if [ "$rows" -gt 1 ]; then
      fail "operations: the operator table names $code in $rows rows"
    elif [ -z "$row" ]; then
      fail "operations: $factory_source declares $code, and the operator table does not name it"
    elif [[ "$row" != "| \`$code\` | $exit_code |"* ]]; then
      fail "operations: FactoryError::exit gives $code exit $exit_code, and the operator table gives another"
    fi
  done < "$scratch/diagnostic-exits"
}

require() {
  local file=$1 pattern=$2 reason=$3
  checked=$((checked + 1))
  grep -qE -- "$pattern" "$file" || fail "$reason"
}

check() {
  local runtime=$1 operations=$2 records=$3 profiles=$4 system=$5
  failures=()
  checked=0
  skipped=0
  local label file origin present=1
  for entry in "runtime|$runtime|$runtime_doc" "operations|$operations|$operations_doc" \
    "adr-096|$records|$records_adr" "adr-097|$profiles|$profiles_adr" "system|$system|$system_doc"; do
    IFS='|' read -r label file origin <<<"$entry"
    checked=$((checked + 1))
    if [ ! -s "$file" ]; then
      fail "$label: $origin is absent or empty"
      present=0
    fi
  done
  [ "$present" -eq 1 ] || return 0
  require "$runtime" 'fiddle-macros' "runtime: the architecture does not name fiddle-macros"
  require "$operations" 'unresolved_effect' "operations: the recovery guide does not name unresolved_effect"
  require "$runtime" '\]\([^)]*decisions/096-observed-capability-records-and-extension-boundaries\.md(#[^)]*)?\)' \
    "runtime: the architecture does not link ADR 096"
  require "$runtime" '\]\([^)]*decisions/097-agent-profiles-and-independent-acceptance\.md(#[^)]*)?\)' \
    "runtime: the architecture does not link ADR 097"
  require "$system" 'factory-observed-runtime\.md' "system: SYSTEM.md does not link the observed runtime architecture"
  require "$system" 'observed-operations\.md' "system: SYSTEM.md does not link the operator guide"
  require "$runtime" 'profile-pilot-results\.md' "runtime: the economics are not cited to the measured pilot result"
  for entry in "runtime|$runtime|$runtime_doc" "operations|$operations|$operations_doc" \
    "adr-096|$records|$records_adr" "adr-097|$profiles|$profiles_adr"; do
    IFS='|' read -r label file origin <<<"$entry"
    check_cites "$label" "$file"
    check_body "$label" "$file" "$(dirname "$root/$origin")"
    check_commands "$label" "$file"
    check_toml "$label" "$file"
  done
  check_imports "$runtime"
  check_exits "$operations"
  check_diagnostics "$operations"
}

report() {
  local label=$1
  if [ "${#failures[@]}" -eq 0 ]; then
    echo "$label: holds, $checked checks and $skipped backtick spans skipped by the skip rule"
  else
    echo "$label: fails, ${#failures[@]} of $checked checks"
    printf '  - %s\n' "${failures[@]}"
  fi
}

cat "$root/crates/fiddle-acceptance/fixtures/capability-extension/src/"*.rs | uses_of | sort -u > "$scratch/fixture-uses"
[ -s "$scratch/fixture-uses" ] || { echo "CANNOT RUN: the capability-extension fixture gave no use statement" >&2; exit 2; }

echo "derived: $(wc -l < "$scratch/exits" | tr -d ' ') exit codes from $exit_source and EXIT_INTERRUPTED in crates/fiddle-cli/src/main.rs, $(wc -l < "$scratch/diagnostics" | tr -d ' ') diagnostic codes from $factory_source, $code_files code files"
cat <<'RULES'
rules:
  code: the *.rs, *.toml and *.sh files that git tracks or would track in the root Cargo.toml and under crates/, scripts/, tests/, workflows/ and .config/, without this script and without target/ directories.
  path: a backticked span or Cites entry that starts with crates/, scripts/, docs/, tests/, workflows/, skills/, hooks/ or .config/; it must name a file that git tracks (git ls-files) or a directory that holds one, and it must not carry ::.
  qualified name: a span of segments joined by ::, each segment a letter or _ followed by letters, digits, _ or -, with optional . joins; the whole span must appear in the code bounded by characters other than letters, digits and _.
  bare name without - or .: a letter or _ followed by letters, digits or _; it must be a word of the code.
  bare name with - or .: segments joined by ., each segment a letter or _ followed by letters, digits, _ or -; it must appear in the code bounded by characters other than letters, digits, _, - and .
  flag: a span --x or --x value, with x a lowercase letter followed by lowercase letters, digits or -; --x must be a clap argument of crates/fiddle-cli/src/cli.rs or appear in the code as the quoted argument "--x"; the value is not checked.
  table: a span [a.b] or [a.b] key, of lowercase letters and _ joined by .; each part and the key must be in SCHEMA_KEYS of crates/fiddle-cli/src/config.rs.
  fenced block: a block between two lines that start, after optional blanks, with ``` or ~~~; its language is the first word after the opening fence, with or without a blank before it.
  fenced fiddle command: in a fenced block, after joining \ continuations and removing a $ prompt and VAR=value prefixes, each --token on a fiddle line must be a clap argument.
  fenced toml: in a fenced block of language toml, after removing a # and what follows it, outside quotes, with or without a blank before it, each part of a [table] or [[table]] line and each part of a bare or dotted key before =, with optional blanks around each ., must be in SCHEMA_KEYS, matched exactly; quoted keys and the keys inside an inline table are not read.
  recipe imports: each use statement in a fenced block of language rust of the runtime document must equal, after whitespace is collapsed, a use statement of the capability-extension fixture.
  exit table: a row is a line that starts, after optional blanks, with | and a number between optional blanks and |; each exit that crates/fiddle-cli/src/exit.rs writes, and EXIT_INTERRUPTED in crates/fiddle-cli/src/main.rs, has exactly one row, and no row names another exit.
  diagnostic table: each fiddle::factory code has exactly one row, with the exit that FactoryError::exit gives it.
  presence: each of the four documents and SYSTEM.md exists and is not empty, and each of the four documents carries a Cites: line.
  required text: the runtime document names fiddle-macros, holds a Markdown link ](…) whose target ends in decisions/096-observed-capability-records-and-extension-boundaries.md and one whose target ends in decisions/097-agent-profiles-and-independent-acceptance.md, with an optional #fragment, and names profile-pilot-results.md; the operator guide names unresolved_effect; SYSTEM.md names factory-observed-runtime.md and observed-operations.md.
  link: each Markdown link target outside a fenced block that is not http:, https:, mailto: or # must name an existing file or directory, relative to its document, after # and what follows it are removed.
  skip rule: every other backticked span is skipped, for example 2h (starts with a digit), - (a lone -), and spans that hold a space, a quote, a bracket other than a table, a <placeholder>, a *, a trailing :, or a / outside the path prefixes (fiddle/meta).
RULES

check "$root/$runtime_doc" "$root/$operations_doc" "$root/$records_adr" "$root/$profiles_adr" "$root/$system_doc"
report "documents"
documents_failed=${#failures[@]}
documents_checked=$checked
documents_skipped=$skipped

cites_output=$(cd "$root" && scripts/check-adr-cites.sh 2>&1) && cites_status=0 || cites_status=$?
echo "check-adr-cites: exit $cites_status: $(printf '%s\n' "$cites_output" | tail -1)"

if [ "$documents_failed" -ne 0 ] || [ "$cites_status" -ne 0 ]; then
  [ "$cites_status" -eq 0 ] || printf '%s\n' "$cites_output" | sed 's/^/  - /'
  echo "FACTORY DOC CONTRACTS: FAIL"
  exit 1
fi

mkdir -p "$scratch/copies"
copy_all() {
  cp "$root/$runtime_doc" "$scratch/copies/runtime.md"
  cp "$root/$operations_doc" "$scratch/copies/operations.md"
  cp "$root/$records_adr" "$scratch/copies/records.md"
  cp "$root/$profiles_adr" "$scratch/copies/profiles.md"
  cp "$root/$system_doc" "$scratch/copies/system.md"
}

control() {
  local name=$1 target=$2 expected=$3 reason=$4 expr=$5
  copy_all
  local copy="$scratch/copies/$target.md"
  if ! perl -0pi -e "$expr" "$copy"; then
    echo "control $name: the mutation did not run"
    return 1
  fi
  local original
  case "$target" in
    runtime) original="$root/$runtime_doc" ;;
    operations) original="$root/$operations_doc" ;;
    records) original="$root/$records_adr" ;;
    profiles) original="$root/$profiles_adr" ;;
    system) original="$root/$system_doc" ;;
  esac
  if cmp -s "$copy" "$original" && [ "$name" != unchanged ]; then
    echo "control $name: the mutation changed nothing, so it tests nothing"
    return 1
  fi
  check "$scratch/copies/runtime.md" "$scratch/copies/operations.md" "$scratch/copies/records.md" \
    "$scratch/copies/profiles.md" "$scratch/copies/system.md"
  if [ "$expected" = holds ]; then
    if [ "${#failures[@]}" -eq 0 ]; then
      echo "control $name: holds as expected"
      return 0
    fi
    echo "control $name: expected holds, got fails"
    printf '  - %s\n' "${failures[@]}"
    return 1
  fi
  local failure
  for failure in "${failures[@]}"; do
    if [[ "$failure" == *"$reason"* ]]; then
      echo "control $name: fails for its reason ($failure)"
      return 0
    fi
  done
  echo "control $name: expected the reason \"$reason\", got none of it"
  [ "${#failures[@]}" -eq 0 ] || printf '  - %s\n' "${failures[@]}"
  return 1
}

controls=(
  "unchanged~runtime~holds~~s/\\A//"
  "empty-runtime~runtime~fails~is absent or empty~s/.*//s"
  "no-macros~runtime~fails~does not name fiddle-macros~s/fiddle-macros/fiddle-derive/g"
  "no-unresolved~operations~fails~does not name unresolved_effect~s/unresolved_effect/unknown_effect/g"
  "cited-symbol-absent~records~fails~Cites: NoSuchCapabilityRegistrar resolves to nothing in the code~s/^(Cites:[^\\n]*)/\$1, NoSuchCapabilityRegistrar/m"
  "cited-path-absent~runtime~fails~Cites: crates/fiddle-runtime/src/factory/absent.rs names no file~s/^(Cites:[^\\n]*)/\$1, crates\\/fiddle-runtime\\/src\\/factory\\/absent.rs/m"
  "body-symbol-absent~profiles~fails~\`ProfilePromoter\`, which resolves to nothing~s/\\z/\\nThe runtime calls \`ProfilePromoter\`.\\n/"
  "body-path-absent~operations~fails~names crates/fiddle-cli/src/recover.rs, and git tracks no such file~s/\\z/\\nSee \`crates\\/fiddle-cli\\/src\\/recover.rs\`.\\n/"
  "link-absent~runtime~fails~the link absent-guide.md resolves to no file~s/\\z/\\nSee [the guide](absent-guide.md).\\n/"
  "path-with-symbol~records~fails~a path cannot carry a symbol~s/^(Cites:[^\\n]*)/\$1, crates\\/fiddle-runtime\\/src\\/factory\\/record.rs::NoSuchSym/m"
  "command-flag-word~operations~fails~passes --pub~s/\\z/\\n\`\`\`bash\\nfiddle run jira:X --pub\\n\`\`\`\\n/"
  "diagnostic-duplicate-row~operations~fails~names fiddle::factory::record_moved in 2 rows~s/\\z/\\n| \`fiddle::factory::record_moved\` | 2 | duplicate |\\n/"
  "prose-flag-invented~runtime~fails~the flag --max-dollars, which~s/\\z/\\nPass \`--max-dollars\`.\\n/"
  "prose-table-invented~runtime~fails~the table [factory.limits], and SCHEMA_KEYS~s/\\z/\\nSee \`[factory.limits]\`.\\n/"
  "command-flag-prefix~operations~fails~passes --json2~s/\\z/\\n\`\`\`bash\\nfiddle run jira:X --json2\\n\`\`\`\\n/"
  "command-flag-continued~operations~fails~passes --dry-run~s/\\z/\\n\`\`\`bash\\n\\$ FIDDLE_X=1 fiddle run jira:X \\\\\\n  --dry-run\\n\`\`\`\\n/"
  "exit-row-duplicate~operations~fails~the exit table has 2 rows for exit 12~s/\\z/\\n| 12 | again |\\n/"
  "hyphen-inside-word~runtime~fails~\`new-privileges\`, which resolves to nothing~s/\\z/\\nSee \`new-privileges\`.\\n/"
  "dot-inside-word~runtime~fails~\`fiddle.record\`, which resolves to nothing~s/\\z/\\nSee \`fiddle.record\`.\\n/"
  "fenced-toml-key~operations~fails~a fenced TOML block names max_dollars~s/\\z/\\n\`\`\`toml\\n[factory]\\nmax_dollars = 5\\n\`\`\`\\n/"
  "fenced-toml-table-case~operations~fails~a fenced TOML block names Limits~s/\\z/\\n\`\`\`toml\\n[factory.Limits]\\n\`\`\`\\n/"
  "fenced-toml-table-digit~operations~fails~a fenced TOML block names limits2~s/\\z/\\n\`\`\`toml\\n[factory.limits2]\\n\`\`\`\\n/"
  "fenced-toml-comment~operations~fails~a fenced TOML block names limits,~s/\\z/\\n\`\`\`toml\\n[factory.limits] # bounds\\n\`\`\`\\n/"
  "fenced-toml-dotted-key~operations~fails~a fenced TOML block names max_dollars~s/\\z/\\n\`\`\`toml\\n[factory]\\nbudget.max_dollars = 1\\n\`\`\`\\n/"
  "fenced-toml-spaced-fence~operations~fails~a fenced TOML block names max_dollars~s/\\z/\\n\`\`\` toml\\n[factory]\\nmax_dollars = 1\\n\`\`\`\\n/"
  "exit-row-padded~operations~fails~row for exit 13, which~s/\\z/\\n|  13 | padded |\\n/"
  "exit-row-tight~operations~fails~row for exit 14, which~s/\\z/\\n|14|tight|\\n/"
  "command-indented-fence~operations~fails~passes --json2~s/\\z/\\n  \`\`\`bash\\n  fiddle run jira:X --json2\\n  \`\`\`\\n/"
  "command-tilde-fence~operations~fails~passes --json3~s/\\z/\\n~~~bash\\nfiddle run jira:X --json3\\n~~~\\n/"
  "adr-link-backticked~runtime~fails~does not link ADR 096~s/\[ADR 096\]\(decisions\/096-observed-capability-records-and-extension-boundaries\.md\)/ADR 096 (\`docs\/technical\/decisions\/096-observed-capability-records-and-extension-boundaries.md\`)/"
  "path-untracked~runtime~fails~names scripts/tests/factory-doc-untracked-control.sh, and git tracks no such file~s/\\z/\\nSee \`scripts\/tests\/factory-doc-untracked-control.sh\`.\\n/"
  "fenced-toml-tight-comment~operations~fails~a fenced TOML block names bogus~s/\\z/\\n\`\`\`toml\\n[factory.bogus]#x\\n\`\`\`\\n/"
  "fenced-toml-spaced-dots~operations~fails~a fenced TOML block names dollars~s/\\z/\\n\`\`\`toml\\n[factory]\\nmax . dollars = 1\\n\`\`\`\\n/"
  "exit-row-130-missing~operations~fails~gives exit 130, and the exit table has no row~s/^\\| 130 \\|[^\\n]*\\n//m"
  "flag-absent~operations~fails~passes --max-dollars~s/\\z/\\n\`\`\`bash\\nfiddle budget raise jira:X --max-dollars 5\\n\`\`\`\\n/"
  "exit-row-extra~operations~fails~row for exit 13, which~s/\\z/\\n| 13 | invented |\\n/"
  "exit-row-missing~operations~fails~gives exit 12, and the exit table has no row~s/^\\| 12 \\|/| twelve |/mg"
  "diagnostic-missing~operations~fails~declares fiddle::factory::record_moved, and the operator table~s/fiddle::factory::record_moved/fiddle::factory::record_shifted/g"
  "diagnostic-exit-wrong~operations~fails~gives fiddle::factory::record_moved exit 11, and the operator table gives another~s/(\`fiddle::factory::record_moved\` \\| )11/\${1}2/"
  "dotted-substring~runtime~fails~\`factory.record_update\`, which resolves to nothing~s/\\z/\\nSee \`factory.record_update\`.\\n/"
  "hyphenated-invented~runtime~fails~\`fiddle-corez\`, which resolves to nothing~s/\\z/\\nSee \`fiddle-corez\`.\\n/"
  "invented-module-member~runtime~fails~\`fiddle_runtime::factory::PureStep\`, which resolves to nothing~s/\\z/\\nSee \`fiddle_runtime::factory::PureStep\`.\\n/"
  "invented-crate-path~runtime~fails~\`fiddle_core::FactoryError::exit\`, which resolves to nothing~s/\\z/\\nSee \`fiddle_core::FactoryError::exit\`.\\n/"
  "invented-type-member~runtime~fails~\`FactoryError::String\`, which resolves to nothing~s/\\z/\\nSee \`FactoryError::String\`.\\n/"
  "invented-crate-member~runtime~fails~\`fiddle_runtime::Echo\`, which resolves to nothing~s/\\z/\\nSee \`fiddle_runtime::Echo\`.\\n/"
  "recipe-import-differs~runtime~fails~no use statement of the fixture is that text~s/use fiddle_runtime::effect::EffectDescriptor;/use fiddle_runtime::effect::{EffectDescriptor, Executor};/"
  "system-unlinked~system~fails~does not link the operator guide~s/observed-operations\\.md/observed-ops.md/g"
)

untracked_control="$root/scripts/tests/factory-doc-untracked-control.sh"
[ -e "$untracked_control" ] && { echo "CANNOT RUN: $untracked_control already exists" >&2; exit 2; }
: > "$untracked_control"
trap 'rm -rf "$scratch"; rm -f "$untracked_control"' EXIT

passed=0
total=${#controls[@]}
for entry in "${controls[@]}"; do
  IFS='~' read -r name target expected reason expr <<<"$entry"
  if control "$name" "$target" "$expected" "$reason" "$expr"; then
    passed=$((passed + 1))
  fi
done

echo "documents: $documents_checked of $documents_checked checks hold; $documents_skipped backtick spans were skipped by the skip rule"
echo "controls: $passed of $total as expected"
if [ "$passed" -ne "$total" ]; then
  echo "FACTORY DOC CONTRACTS: FAIL"
  exit 1
fi
echo "FACTORY DOC CONTRACTS: PASS"
