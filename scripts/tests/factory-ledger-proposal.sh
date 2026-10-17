#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
proposal="$root/docs/factory/identities-declaration-proposal.md"

for tool in rg mktemp perl awk cmp dirname; do
  command -v "$tool" >/dev/null 2>&1 || { echo "CANNOT RUN: $tool is not on the PATH" >&2; exit 2; }
done

failures=()

require() {
  local file=$1 pattern=$2 reason=$3
  rg -q -e "$pattern" "$file" || failures+=("$reason")
}

ledger_tables() {
  awk '
    function close_table() {
      if (intable && actor == 0) noactor++
      if (intable && trigger == 0) notrigger++
      intable = 0; actor = 0; trigger = 0
    }
    /^```/ || /^\[/ { close_table() }
    /^\[ledger\]$/ { intable = 1; tables++; next }
    intable && $0 == "actor = \"identities\"" { actor = 1 }
    intable && $0 == "trigger = \"manual\"" { trigger = 1 }
    END { close_table(); printf "%d %d %d\n", tables, noactor, notrigger }
  ' "$1"
}

check() {
  local file=$1 tables noactor notrigger
  failures=()
  if [ ! -s "$file" ]; then
    failures+=("the proposal is absent or empty")
    return
  fi
  require "$file" '^name: identities$' "the declaration does not name the factory identities"
  require "$file" '^## Proposed declaration' "the proposal has no Proposed declaration section"
  require "$file" '^## Mapping' "the proposal has no Mapping section"
  require "$file" '^## Proposed home' "the proposal has no Proposed home section"
  require "$file" 'Owner decision required' "the proposal does not mark the owner decision as required"
  require "$file" '^## Operator approval' "the proposal has no Operator approval section"
  require "$file" '^## Operator prerequisites' "the proposal has no Operator prerequisites section"
  require "$file" 'FACTORY_LEDGER_TOKEN' "the proposal does not name FACTORY_LEDGER_TOKEN"
  require "$file" 'APPROVER-TO-BE-NAMED' "the approver placeholder APPROVER-TO-BE-NAMED is absent"
  require "$file" '^  kind: manual$' "the agent trigger is not kind: manual"
  read -r tables noactor notrigger < <(ledger_tables "$file")
  if [ "$tables" -eq 0 ]; then
    failures+=("the proposal has no [ledger] table")
  fi
  if [ "$noactor" -ne 0 ]; then
    failures+=("a [ledger] table does not write actor = \"identities\"")
  fi
  if [ "$notrigger" -ne 0 ]; then
    failures+=("a [ledger] table does not write trigger = \"manual\"")
  fi
}

report() {
  local label=$1
  if [ "${#failures[@]}" -eq 0 ]; then
    echo "$label: holds"
  else
    echo "$label: fails"
    printf '  - %s\n' "${failures[@]}"
  fi
}

check "$proposal"
report "proposal $proposal"
if [ "${#failures[@]}" -ne 0 ]; then
  echo "PROPOSAL CHECK: FAIL"
  exit 1
fi

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

control() {
  local name=$1 expected=$2 reason=$3 expr=$4
  local copy="$scratch/$name.md"
  if ! perl -0pe "$expr" "$proposal" > "$copy"; then
    echo "control $name: the mutation did not run"
    return 1
  fi
  if cmp -s "$copy" "$proposal" && [ "$name" != unchanged ]; then
    echo "control $name: the mutation changed nothing, so it tests nothing"
    return 1
  fi
  check "$copy"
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

steer='\[ledger\]\nactor = "identities"\nqueue = "steer"\ntrigger = "manual"\n'

controls=(
  "unchanged|holds||s/\\A//"
  "other-factory|fails|does not name the factory identities|s/^name: identities\$/name: other/m"
  "no-declaration-section|fails|has no Proposed declaration section|s/^## Proposed declaration/## Declaration/m"
  "no-mapping-section|fails|has no Mapping section|s/^## Mapping/## Map/m"
  "no-home-section|fails|has no Proposed home section|s/^## Proposed home/## Home/m"
  "no-owner-decision|fails|does not mark the owner decision as required|s/Owner decision required/Owner chosen/g"
  "no-approval-section|fails|has no Operator approval section|s/^## Operator approval/## Approval/m"
  "no-prerequisites-section|fails|has no Operator prerequisites section|s/^## Operator prerequisites/## Prerequisites/m"
  "no-token-name|fails|does not name FACTORY_LEDGER_TOKEN|s/FACTORY_LEDGER_TOKEN/FACTORY_LEDGER_KEY/g"
  "no-placeholder|fails|placeholder APPROVER-TO-BE-NAMED is absent|s/APPROVER-TO-BE-NAMED/approver-pending/g"
  "no-manual-kind|fails|the agent trigger is not kind: manual|s/^  kind: manual\$/  kind: schedule/m"
  "no-ledger-table|fails|has no [ledger] table|s/^\\[ledger\\]\$/[export]/mg"
  "steer-actor-absent|fails|does not write actor = \"identities\"|s/^(\$steer)/my \$t = \$1; \$t =~ s{actor = \"identities\"\\n}{}; \$t/me"
  "steer-trigger-absent|fails|does not write trigger = \"manual\"|s/^(\$steer)/my \$t = \$1; \$t =~ s{trigger = \"manual\"\\n}{}; \$t/me"
)

passed=0
total=${#controls[@]}
for entry in "${controls[@]}"; do
  IFS='|' read -r name expected reason expr <<<"$entry"
  expr=${expr//\$steer/$steer}
  if control "$name" "$expected" "$reason" "$expr"; then
    passed=$((passed + 1))
  fi
done

echo "controls: $passed of $total as expected"
if [ "$passed" -ne "$total" ]; then
  echo "PROPOSAL CHECK: FAIL"
  exit 1
fi
echo "PROPOSAL CHECK: PASS"
