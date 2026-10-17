#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
proposal="$root/docs/factory/identities-declaration-proposal.md"

command -v rg >/dev/null 2>&1 || { echo "CANNOT RUN: rg is not on the PATH" >&2; exit 2; }
command -v mktemp >/dev/null 2>&1 || { echo "CANNOT RUN: mktemp is not on the PATH" >&2; exit 2; }

failures=()

require() {
  local file=$1 pattern=$2 reason=$3
  rg -q -e "$pattern" "$file" || failures+=("$reason")
}

forbid() {
  local file=$1 pattern=$2 reason=$3
  if rg -q -e "$pattern" "$file"; then
    failures+=("$reason")
  fi
}

only() {
  local file=$1 prefix=$2 allowed=$3 reason=$4
  if rg -e "^$prefix" "$file" | rg -q -v -x -F -e "$prefix$allowed"; then
    failures+=("$reason")
  fi
}

layout() {
  awk -v placeholder=APPROVER-TO-BE-NAMED '
    function refuse(reason) { if (!(reason in seen)) { seen[reason] = 1; print reason } }
    function close_ledger() {
      if (inledger && manual != 1) refuse("a [ledger] table does not write trigger = \"manual\" exactly once")
      inledger = 0; manual = 0
    }
    !fence && /^```/ {
      lang = substr($0, 4)
      if (lang != "yaml" && lang != "toml" && lang != "sh") refuse("a fenced block has a language this check does not read: " lang)
      fence = 1; block = ""; next
    }
    fence && /^```$/ { if (lang == "toml") close_ledger(); fence = 0; next }
    !fence { next }
    lang == "yaml" {
      if ($0 ~ /^[A-Za-z]/) { block = $0; sub(/:.*/, "", block) }
      if ($0 ~ /(^|[^A-Za-z0-9_])["\047]?id["\047]?[ \t]*:/) {
        if ($0 ~ /^id: [a-z][a-z0-9-]*$/) {
        } else if (block == "sources" && $0 ~ /^  - id: [a-z][a-z0-9-]*$/) {
        } else if (block == "people" && $0 == "  - id: " placeholder) {
          people++
        } else refuse("a YAML line names an id outside the canonical layout: " $0)
      }
      if ($0 ~ /(^|[^A-Za-z0-9_])["\047]?(approvers?|multiApprover)["\047]?[ \t]*:/ && $0 != "approver: " placeholder)
        refuse("a YAML line names an approver outside the canonical layout: " $0)
      if ($0 ~ /(^|[^A-Za-z0-9_])["\047]?automation["\047]?[ \t]*:/ && $0 != "automation: none")
        refuse("a YAML line declares automation other than none: " $0)
      if ($0 ~ /kind[ \t]*:[ \t]*["\047]?(schedule|event)/)
        refuse("a YAML line declares a trigger that is not manual: " $0)
      next
    }
    lang == "toml" {
      if ($0 ~ /^[ \t]*\[/) {
        close_ledger()
        if ($0 == "[ledger]") { inledger = 1; tables++ }
        else if ($0 != "[ledger.outcomes]" && $0 ~ /[Ll][Ee][Dd][Gg][Ee][Rr]/)
          refuse("a TOML header names ledger outside the exact [ledger] layout: " $0)
        next
      }
      if ($0 ~ /[Ll][Ee][Dd][Gg][Ee][Rr][^=]*=/)
        refuse("a TOML key names ledger outside the exact [ledger] layout: " $0)
      if ($0 ~ /[Tt][Rr][Ii][Gg][Gg][Ee][Rr]/) {
        if (inledger && $0 == "trigger = \"manual\"") manual++
        else refuse("a TOML line writes a trigger outside the exact layout: " $0)
      }
    }
    END {
      if (fence) refuse("a fenced block is not closed")
      if (people == 0) refuse("the declaration declares no person")
      if (tables == 0) refuse("the proposal has no [ledger] table")
    }
  ' "$1"
}

structure() {
  local file=$1 reason
  while IFS= read -r reason; do
    failures+=("$reason")
  done < <(layout "$file")
}

check() {
  local file=$1
  failures=()
  if [ ! -s "$file" ]; then
    failures+=("the proposal is absent or empty")
    return
  fi
  require "$file" "identities" "the proposal does not name identities"
  require "$file" '^name: identities$' "the declaration does not name the factory identities"
  require "$file" '^id: identities$' "the declaration does not declare the agent identities"
  require "$file" 'actor = "identities"' "the ledger table does not write the actor identities"
  require "$file" '^## Operator approval' "the proposal has no Operator approval section"
  require "$file" '^## Operator prerequisites' "the proposal has no Operator prerequisites section"
  require "$file" '^## Proposed home' "the proposal has no Proposed home section"
  require "$file" '^## Mapping' "the proposal has no source, queue, agent and gate mapping"
  require "$file" '^## Proposed declaration' "the proposal has no proposed declaration"
  require "$file" '(?i)owner decision required' "the proposal does not mark the owner decision as required"
  require "$file" 'FACTORY_LEDGER_TOKEN' "the proposal does not name FACTORY_LEDGER_TOKEN"
  require "$file" 'FACTORY_LEDGER_SPOOL' "the proposal does not name the host spool"
  require "$file" 'factory validate' "the proposal has no validation step"
  require "$file" 'manual' "the proposal does not keep the manual trigger"
  require "$file" '^  kind: manual$' "the agent trigger is not manual"
  require "$file" '^automation: none$' "the agent declares automation"
  require "$file" '^kind: release$' "the declaration has no release gate"
  require "$file" 'APPROVER-TO-BE-NAMED' "the approver is not left for the operator to name"
  forbid "$file" '^  kind: (schedule|event)$' "the agent trigger is not manual"
  only "$file" 'automation: ' 'none' "the agent declares automation"
  forbid "$file" 'FACTORY_LEDGER_TOKEN *[=:] *[^ $<{]' "the proposal writes a FACTORY_LEDGER_TOKEN value"
  forbid "$file" '(ghp_|gho_|ghs_|github_pat_|xox[abp]-|sk-ant-|sk-[A-Za-z0-9]{20})' "the proposal holds a credential"
  only "$file" 'approver: ' 'APPROVER-TO-BE-NAMED' "the proposal names an approver the operator did not name"
  structure "$file"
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
  local name=$1 expected=$2 expr=$3
  local copy="$scratch/$name.md"
  perl -0pe "$expr" "$proposal" > "$copy"
  if cmp -s "$copy" "$proposal" && [ "$expected" = fails ]; then
    echo "control $name: the mutation changed nothing"
    return 1
  fi
  check "$copy"
  local got=holds
  [ "${#failures[@]}" -eq 0 ] || got=fails
  if [ "$got" != "$expected" ]; then
    echo "control $name: expected $expected, got $got"
    [ "${#failures[@]}" -eq 0 ] || printf '  - %s\n' "${failures[@]}"
    return 1
  fi
  if [ "$got" = fails ]; then
    echo "control $name: fails as expected (${failures[0]})"
  else
    echo "control $name: holds as expected"
  fi
}

controls=(
  "unchanged|holds|s/\\A//"
  "empty|fails|s/.*//s"
  "other-factory|fails|s/^name: identities\$/name: other/m"
  "other-actor|fails|s/actor = \"identities\"/actor = \"other\"/g"
  "no-approval-section|fails|s/^## Operator approval/## Approval/m"
  "no-prerequisites-section|fails|s/^## Operator prerequisites/## Prerequisites/m"
  "no-home|fails|s/^## Proposed home/## Home/m"
  "no-owner-decision|fails|s/owner decision required/owner chosen/gi"
  "no-token-name|fails|s/FACTORY_LEDGER_TOKEN/LEDGER_SECRET/g"
  "no-spool|fails|s/FACTORY_LEDGER_SPOOL/LEDGER_FILE/g"
  "scheduled-trigger|fails|s/^  kind: manual\$/  kind: schedule/m"
  "event-trigger-beside-manual|fails|s/^  kind: manual\$/  kind: manual\\n  kind: event/m"
  "granted-automation|fails|s/^automation: none\$/automation: full/m"
  "guessed-approver|fails|s/^approver: APPROVER-TO-BE-NAMED\$/approver: jane/m"
  "written-token|fails|s/\\z/\\nFACTORY_LEDGER_TOKEN=abc123\\n/"
  "pasted-credential|fails|s/\\z/\\nghp_0123456789abcdefghijklmnopqrstuvwxyz\\n/"
  "no-release-gate|fails|s/^kind: release\$/kind: work/m"
  "guessed-person|fails|s/^  - id: APPROVER-TO-BE-NAMED\$/  - id: jane-doe/m"
  "second-person|fails|s/^people:\$/people:\n  - id: jane-doe\n    role: Guessed.\n    reads: [review]/m"
  "ledger-schedule-trigger|fails|s/^trigger = \"manual\"\$/trigger = \"schedule\"/m"
  "ledger-event-trigger-last|fails|s/(.*)^trigger = \"manual\"\$/\$1trigger = \"event\"/ms"
  "ledger-trigger-absent|fails|s/^trigger = \"manual\"\n//m"
  "p-flow|fails|s/^(people:\n)/\$1  - {id: jane-doe, role: Guessed., reads: [review]}\n/m"
  "p-keyorder|fails|s/^(people:\n)/\$1  - role: Guessed.\n    id: jane-doe\n    reads: [review]\n/m"
  "p-wideindent|fails|s/^(people:\n)/\$1  -   id: jane-doe\n      role: Guessed.\n      reads: [review]\n/m"
  "p-multi|fails|s/^(approver: APPROVER-TO-BE-NAMED\n)/\$1multiApprover:\n  approvers: [jane-doe, APPROVER-TO-BE-NAMED]\n  coverage: all\n/m"
  "l-inline|fails|s/^\[ledger\]\nactor = \"identities\"\nqueue = \"cve\"\ntrigger = \"manual\"\n/ledger = { actor = \"identities\", queue = \"cve\", trigger = \"schedule\" }\n/m"
  "l-spaced-header|fails|s/^\[ledger\]\n(actor = \"identities\"\nqueue = \"cve\"\n)trigger = \"manual\"/[ ledger ]\n\$1trigger = \"schedule\"/m"
  "l-trailing-ws|fails|s/^\[ledger\]\n(actor = \"identities\"\nqueue = \"cve\"\n)trigger = \"manual\"/[ledger] \n\$1trigger = \"schedule\"/m"
  "l-indented|fails|s/^trigger = \"manual\"\$/  trigger = \"schedule\"/m"
  "l-all-schedule|fails|s/^trigger = \"manual\"\$/trigger = \"schedule\"/mg"
  "unknown-fence|fails|s/^\`\`\`toml\$/\`\`\`ini/m"
)

passed=0
total=${#controls[@]}
for entry in "${controls[@]}"; do
  IFS='|' read -r name expected expr <<<"$entry"
  if control "$name" "$expected" "$expr"; then
    passed=$((passed + 1))
  fi
done

echo "controls: $passed of $total as expected"
if [ "$passed" -ne "$total" ]; then
  echo "PROPOSAL CHECK: FAIL"
  exit 1
fi
echo "PROPOSAL CHECK: PASS"
