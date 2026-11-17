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
(cd "$root" && git ls-files -co --exclude-standard -- crates scripts tests workflows .config \
  | grep -vxF "$self" | grep -v '/target/' ) > "$scratch/code-files"
[ -s "$scratch/code-files" ] || { echo "CANNOT RUN: no code file to resolve a citation against" >&2; exit 2; }
(cd "$root" && while IFS= read -r file; do cat -- "$file" 2>/dev/null; printf '\n'; done < "$scratch/code-files") > "$corpus"
grep -aoE '[A-Za-z_][A-Za-z0-9_]*' "$corpus" | sort -u > "$words"
declare -A known=() dotted=() existing=() owned=()
while IFS= read -r word; do known[$word]=1; done < "$words"
[ "${#known[@]}" -gt 1000 ] || { echo "CANNOT RUN: the code gave ${#known[@]} identifiers, too few to resolve a citation" >&2; exit 2; }
(cd "$root" && git ls-files -co --exclude-standard) > "$files"
(cd "$root" && git ls-files -co --exclude-standard | sed -n 's|/[^/]*$||p' | sort -u) > "$scratch/dirs"
while IFS= read -r path; do existing[$path]=1; done < <(cat "$files" "$scratch/dirs")
code_files=$(wc -l < "$scratch/code-files" | tr -d ' ')

awk '/^pub const [A-Z_]*: u8 = [0-9]+;/ { gsub(/;/, "", $NF); print $NF } /=> [0-9]+,?$/ { gsub(/,/, "", $NF); print $NF }' \
  "$root/$exit_source" | sort -un > "$scratch/exits"
grep -oE 'code\(fiddle::factory::[a-z_]+\)' "$root/$factory_source" \
  | sed -e 's/^code(//' -e 's/)$//' | sort -u > "$scratch/diagnostics"
cat > "$scratch/members.pl" <<'PERL'
my ($owner, $member) = @ARGV;
chomp(my @files = <STDIN>);
my $head = qr/(?:(?:struct|enum|trait|union)\s+\Q$owner\E\b|impl\b(?:\s*<[^>{]*>)?\s+(?:[A-Za-z_][\w:<>, ]*\s+for\s+)?\Q$owner\E\b)[^;{]*\{/;
for my $file (@files) {
  open my $in, '<', $file or next;
  my $src = do { local $/; <$in> };
  $src =~ s{r(#*)".*?"\1}{""}gs;
  $src =~ s{"(?:\\.|[^"\\])*"}{""}gs;
  $src =~ s{'(?:\\.|[^'\\])'}{''}g;
  $src =~ s{//[^\n]*}{}g;
  while ($src =~ /$head/g) {
    my ($start, $depth, $i) = (pos($src), 1, pos($src));
    while ($depth > 0 && $i < length $src) {
      my $c = substr($src, $i++, 1);
      $depth++ if $c eq '{';
      $depth-- if $c eq '}';
    }
    my $body = substr($src, $start, $i - $start);
    if ($body =~ /(?<![\w])\Q$member\E(?![\w])/) { print "$file\n"; exit 0; }
  }
}
exit 1;
PERL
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
[ "$(wc -l < "$scratch/exits")" -ge 6 ] || { echo "CANNOT RUN: $exit_source gave fewer than 6 exit codes, so the exit table cannot be compared" >&2; exit 2; }
[ "$(wc -l < "$scratch/diagnostics")" -ge 30 ] || { echo "CANNOT RUN: $factory_source gave fewer than 30 diagnostic codes" >&2; exit 2; }

failures=()
checked=0
skipped=0

fail() {
  failures+=("$1")
}

prose() {
  awk '/^```/ { fenced = !fenced; next } !fenced' "$1"
}

fenced() {
  awk '/^```/ { fenced = !fenced; next } fenced' "$1"
}

cites_of() {
  grep -m1 '^Cites:' "$1" | sed 's/^Cites:[[:blank:]]*//' | tr ',' '\n' \
    | sed -e 's/^[[:blank:]]*//' -e 's/[[:blank:]]*$//' | grep -v '^$' || true
}

crate_source() {
  local name=${1//_/-}
  if [ -f "$root/crates/$name/Cargo.toml" ]; then
    echo "crates/$name/src/"
  elif [ -f "$root/crates/fiddle-acceptance/fixtures/$name/Cargo.toml" ]; then
    echo "crates/fiddle-acceptance/fixtures/$name/src/"
  fi
}

under_prefix() {
  local file=$1 segment first=1 base
  shift
  for segment in "$@"; do
    if [ "$first" -eq 1 ]; then
      first=0
      base=$(crate_source "$segment")
      if [ -n "$base" ]; then
        [[ "$file" == "$base"* ]] || return 1
        continue
      fi
    fi
    [[ "/$file" == */"$segment"/* ]] || return 1
  done
}

any_file_holds() {
  local pattern=$1 file
  while IFS= read -r file; do
    [ -n "$file" ] || continue
    if grep -aqE -- "$pattern" "$root/$file"; then
      cat >/dev/null
      return 0
    fi
  done
  return 1
}

qualified() {
  local token=$1 leaf=${1##*::} rest owner base file
  local -a prefix=()
  rest=${token%::*}
  owner=${rest##*::}
  if [[ "$rest" == *::* ]]; then
    local before=${rest%::*}
    read -r -a prefix <<<"${before//::/ }"
  fi
  if [ -n "${owned[$token]:-}" ]; then
    [ "${owned[$token]}" = yes ]
    return
  fi
  owned[$token]=no
  local word="(^|[^A-Za-z0-9_])${leaf}([^A-Za-z0-9_]|\$)"
  local declared="(fn|struct|enum|trait|type|const|static|mod|union|macro_rules!) ${leaf}([^A-Za-z0-9_]|\$)|proc_macro_derive\(${leaf}([^A-Za-z0-9_]|\$)|pub use [^;]*${word}"
  base=$(crate_source "$owner")
  if [[ "$owner" == *.rs ]]; then
    grep -E "(^|/)${owner//./\\.}\$" "$scratch/code-files" | while IFS= read -r file; do
      if under_prefix "$file" "${prefix[@]}"; then echo "$file"; fi
    done | any_file_holds "$word" && owned[$token]=yes
  elif [ "${token%%::*}" = fiddle ] && [ -z "$(crate_source fiddle)" ]; then
    grep -aqF -- "$token" "$corpus" && owned[$token]=yes
  elif [ -n "$base" ]; then
    grep -E "^${base}" "$scratch/code-files" | any_file_holds "$declared" && owned[$token]=yes
  elif [[ "$owner" =~ ^[a-z_]+$ ]] && (cd "$root" && grep -qE "^${owner//_/-}( |\\.| *=)" Cargo.toml crates/*/Cargo.toml); then
    if grep -aqF -- "$owner::$leaf" "$corpus" \
      || grep -aqE -- "use ${owner}::\\{[^}]*${word}" "$corpus"; then
      owned[$token]=yes
    fi
  elif [[ "$owner" =~ ^[A-Z] ]]; then
    if (cd "$root" && perl "$scratch/members.pl" "$owner" "$leaf" < "$scratch/code-files" >/dev/null); then
      owned[$token]=yes
    fi
  else
    grep -E "(^|/)${owner}(\\.rs\$|/)" "$scratch/code-files" | while IFS= read -r file; do
      if under_prefix "$file" "${prefix[@]}"; then echo "$file"; fi
    done | any_file_holds "$word" && owned[$token]=yes
  fi
  [ "${owned[$token]}" = yes ]
}

resolves_as_code() {
  local token=$1 leaf=${1##*::}
  if [[ "$token" == *::* ]] && ! qualified "$token"; then
    return 1
  fi
  case "$leaf" in
    *.*|*-*)
      if [ -z "${dotted[$leaf]:-}" ]; then
        if grep -aqF -- "$leaf" "$corpus"; then dotted[$leaf]=yes; else dotted[$leaf]=no; fi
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
  local path=${1%%::*}
  path=${path%/}
  [ -n "${existing[$path]:-}" ]
}

check_cites() {
  local label=$1 file=$2 entry count=0
  while IFS= read -r entry; do
    count=$((count + 1))
    checked=$((checked + 1))
    if is_path "$entry"; then
      path_exists "$entry" || fail "$label: Cites: $entry names no file in the repository"
    elif ! resolves_as_code "$entry"; then
      fail "$label: Cites: $entry resolves to nothing in the code"
    fi
  done < <(cites_of "$file")
  [ "$count" -gt 0 ] || fail "$label: has no Cites: line"
}

check_body() {
  local label=$1 file=$2 origin=$3 token target
  while IFS= read -r token; do
    if is_path "$token"; then
      checked=$((checked + 1))
      path_exists "$token" || fail "$label: the body names $token, and no such file exists"
    elif [[ "$token" =~ ^[A-Za-z_][A-Za-z0-9_]*((::|\.)[A-Za-z_][A-Za-z0-9_]*)*$ ]]; then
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

check_commands() {
  local label=$1 file=$2 flag field
  while IFS= read -r flag; do
    checked=$((checked + 1))
    field=${flag#--}
    field=${field//-/_}
    grep -qwF -- "$field" "$root/$cli_source" \
      || fail "$label: a fiddle command passes $flag, and $cli_source defines no such argument"
  done < <(fenced "$file" | grep -E '^[[:blank:]]*(nix develop -c )?fiddle ' | grep -oE -- '--[a-z][a-z-]*' | sort -u)
}

check_exits() {
  local file=$1 code
  grep -oE '^\| [0-9]+ \|' "$file" | grep -oE '[0-9]+' | sort -un > "$scratch/documented-exits"
  while IFS= read -r code; do
    checked=$((checked + 1))
    grep -qxF "$code" "$scratch/documented-exits" \
      || fail "operations: $exit_source writes exit $code, and the exit table has no row for it"
  done < "$scratch/exits"
  while IFS= read -r code; do
    checked=$((checked + 1))
    grep -qxF "$code" "$scratch/exits" \
      || fail "operations: the exit table has a row for exit $code, which $exit_source never writes"
  done < "$scratch/documented-exits"
}

check_diagnostics() {
  local file=$1 code exit_code row
  while read -r code exit_code; do
    checked=$((checked + 1))
    row=$(grep -F -- "| \`$code\` |" "$file" | head -1)
    if [ -z "$row" ]; then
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
  require "$runtime" 'decisions/096-observed-capability-records-and-extension-boundaries\.md' \
    "runtime: the architecture does not link ADR 096"
  require "$runtime" 'decisions/097-agent-profiles-and-independent-acceptance\.md' \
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
  done
  check_exits "$operations"
  check_diagnostics "$operations"
}

report() {
  local label=$1
  if [ "${#failures[@]}" -eq 0 ]; then
    echo "$label: holds, $checked checks, $skipped backtick spans skipped as neither a path nor a symbol"
  else
    echo "$label: fails, ${#failures[@]} of $checked checks"
    printf '  - %s\n' "${failures[@]}"
  fi
}

echo "derived: $(wc -l < "$scratch/exits" | tr -d ' ') exit codes from $exit_source, $(wc -l < "$scratch/diagnostics" | tr -d ' ') diagnostic codes from $factory_source, $code_files code files"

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
  "body-path-absent~operations~fails~names crates/fiddle-cli/src/recover.rs, and no such file~s/\\z/\\nSee \`crates\\/fiddle-cli\\/src\\/recover.rs\`.\\n/"
  "link-absent~runtime~fails~the link absent-guide.md resolves to no file~s/\\z/\\nSee [the guide](absent-guide.md).\\n/"
  "flag-absent~operations~fails~passes --max-dollars~s/\\z/\\n\`\`\`bash\\nfiddle budget raise jira:X --max-dollars 5\\n\`\`\`\\n/"
  "exit-row-extra~operations~fails~row for exit 13, which~s/\\z/\\n| 13 | invented |\\n/"
  "exit-row-missing~operations~fails~writes exit 12, and the exit table has no row~s/^\\| 12 \\|/| twelve |/mg"
  "diagnostic-missing~operations~fails~declares fiddle::factory::record_moved, and the operator table~s/fiddle::factory::record_moved/fiddle::factory::record_shifted/g"
  "diagnostic-exit-wrong~operations~fails~gives fiddle::factory::record_moved exit 11, and the operator table gives another~s/(\`fiddle::factory::record_moved\` \\| )11/\${1}2/"
  "qualifier-wrong~runtime~fails~\`ClaimPhase::Exhausted\`, which resolves to nothing~s/\\z/\\nA claim may be \`ClaimPhase::Exhausted\`.\\n/"
  "type-member-wrong~runtime~fails~\`FactoryError::Exhausted\`, which resolves to nothing~s/\\z/\\nA refusal may be \`FactoryError::Exhausted\`.\\n/"
  "crate-qualifier-wrong~runtime~fails~\`fiddle_core::compare_store\`, which resolves to nothing~s/\\z/\\nThe core offers \`fiddle_core::compare_store\`.\\n/"
  "dependency-qualifier-wrong~runtime~fails~\`serde::ClaimPhase\`, which resolves to nothing~s/\\z/\\nA phase is \`serde::ClaimPhase\`.\\n/"
  "module-qualifier-wrong~runtime~fails~\`legacy::compare_store\`, which resolves to nothing~s/\\z/\\nAdoption calls \`legacy::compare_store\`.\\n/"
  "file-qualifier-wrong~runtime~fails~\`exit.rs::compare_store\`, which resolves to nothing~s/\\z/\\nThe exit is \`exit.rs::compare_store\`.\\n/"
  "system-unlinked~system~fails~does not link the operator guide~s/observed-operations\\.md/observed-ops.md/g"
)

passed=0
total=${#controls[@]}
for entry in "${controls[@]}"; do
  IFS='~' read -r name target expected reason expr <<<"$entry"
  if control "$name" "$target" "$expected" "$reason" "$expr"; then
    passed=$((passed + 1))
  fi
done

echo "documents: $documents_checked of $documents_checked checks hold; $documents_skipped backtick spans were not checked"
echo "controls: $passed of $total as expected"
if [ "$passed" -ne "$total" ]; then
  echo "FACTORY DOC CONTRACTS: FAIL"
  exit 1
fi
echo "FACTORY DOC CONTRACTS: PASS"
