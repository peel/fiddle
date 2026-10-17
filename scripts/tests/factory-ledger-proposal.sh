#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
proposal="$root/docs/factory/identities-declaration-proposal.md"

command -v rg >/dev/null 2>&1 || { echo "CANNOT RUN: rg is not on the PATH" >&2; exit 2; }
command -v mktemp >/dev/null 2>&1 || { echo "CANNOT RUN: mktemp is not on the PATH" >&2; exit 2; }
if command -v sha256sum >/dev/null 2>&1; then
  sha256=(sha256sum)
elif command -v shasum >/dev/null 2>&1; then
  sha256=(shasum -a 256)
else
  echo "CANNOT RUN: neither sha256sum nor shasum is on the PATH" >&2
  exit 2
fi

pinned_digest=1922ecd928e607160ed2af6555fa7e9a7e5b05654514618a3b3aa6af6718e8f9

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
      if (inledger && actor != 1) refuse("a [ledger] table does not write actor = \"identities\" exactly once")
      inledger = 0; manual = 0; actor = 0; inoutcomes = 0
    }
    function allow_keys(section, allowed,    key) {
      if ($0 ~ /^[ \t]*$/) return
      if ($0 !~ /^[A-Za-z0-9_-]+[ \t]*=/) {
        refuse("a " section " line is not a bare key: " $0)
        return
      }
      key = $0
      sub(/[ \t]*=.*/, "", key)
      if (index(" " allowed " ", " " key " ") == 0)
        refuse("a " section " table holds the key " key ", which this check does not allow")
    }
    /^[ \t]+(```|~~~)/ || /^~~~/ {
      refuse("a fence does not start at column 0 with three backticks: " $0)
    }
    /--approver/ {
      rest = $0
      count = gsub(/--approver/, "", rest)
      if (count != 1 || $0 !~ /--approver <approved-person-id>( |$)/)
        refuse("a line passes --approver a value that is not <approved-person-id>: " $0)
    }
    !fence && /^```/ {
      lang = substr($0, 4)
      if (lang != "yaml" && lang != "toml" && lang != "sh") refuse("a fenced block has a language this check does not read: " lang)
      fence = 1; block = ""; next
    }
    fence && /^```$/ { if (lang == "toml") close_ledger(); fence = 0; next }
    !fence { next }
    /secret[ \t]+set/ && $0 !~ /^gh secret set [A-Z][A-Z0-9_]* --repo [A-Za-z0-9._\/-]+$/ {
      refuse("a gh secret set line is not the prompting form: " $0)
    }
    (lang == "yaml" || lang == "toml") && index($0, "\\") {
      refuse("a YAML or TOML line contains a backslash: " $0)
    }
    lang == "yaml" {
      if ($0 ~ /(^[ \t]*(-[ \t]+)*|[{,\[][ \t]*)["\047][^"\047]*["\047][ \t]*:/)
        refuse("a YAML line quotes a key: " $0)
      if ($0 ~ /^[ \t]*(-[ \t]+)*\?([ \t]|$)/)
        refuse("a YAML line writes a complex key: " $0)
      if ($0 ~ /(^|[ \t:,\[{-])!(!|<|[A-Za-z])/)
        refuse("a YAML line tags a value: " $0)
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
      if ($0 ~ /[Kk][Ii][Nn][Dd]["\047]?[ \t]*:/ && $0 != "kind: agent" && $0 != "kind: release" && $0 != "  kind: manual" && $0 != "    kind: jira" && $0 != "    kind: github" && $0 != "    kind: wiz")
        refuse("a YAML line writes a kind outside the reviewed list: " $0)
      if ($0 ~ /(^|[^A-Za-z0-9_])["\047]?[Pp][Oo][Ww][Ee][Rr]["\047]?[ \t]*:/)
        refuse("a YAML line grants a power: " $0)
      next
    }
    lang == "toml" {
      if ($0 ~ /^[ \t]*\[+[^\]]*["\047]/ || $0 ~ /(^[ \t]*|[{,.][ \t]*)["\047][^"\047]*["\047][ \t]*[=.]/)
        refuse("a TOML line quotes a key: " $0)
      if ($0 ~ /^[ \t]*\[/) {
        close_ledger()
        if ($0 == "[ledger]") { inledger = 1; tables++ }
        else if ($0 == "[ledger.outcomes]") inoutcomes = 1
        else if ($0 != "[ledger.outcomes]" && $0 ~ /[Ll][Ee][Dd][Gg][Ee][Rr]/)
          refuse("a TOML header names ledger outside the exact [ledger] layout: " $0)
        next
      }
      if (inledger) allow_keys("[ledger]", "actor queue trigger")
      if (inledger && $0 ~ /^[ \t]*actor[ \t]*=/) {
        if ($0 == "actor = \"identities\"") actor++
        else refuse("a [ledger] table does not write actor = \"identities\" exactly once")
      }
      if (inoutcomes) allow_keys("[ledger.outcomes]", "finished no_change nothing_selected handed_off broken")
      if ($0 ~ /[Ll][Ee][Dd][Gg][Ee][Rr][^=]*=/)
        refuse("a TOML key names ledger outside the exact [ledger] layout: " $0)
      if ($0 ~ /(^|[^A-Za-z0-9_-])[Tt][Rr][Ii][Gg][Gg][Ee][Rr]($|[^A-Za-z0-9_-])/) {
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

declaration_digest() {
  awk '
    !fence && /^```(yaml|toml)$/ { fence = 1; keep = 1; print; next }
    !fence && /^```/ { fence = 1; keep = 0; next }
    fence && /^```$/ { if (keep) print; fence = 0; keep = 0; next }
    fence && keep { print }
  ' "$1" | "${sha256[@]}" | awk '{ print $1 }'
}

pinned() {
  local file=$1 measured
  measured=$(declaration_digest "$file")
  if [ "$measured" != "$pinned_digest" ]; then
    failures+=("a declaration block differs from the reviewed text pinned in this check; review the change and re-pin the digest in the same commit (measured $measured)")
  fi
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
  require "$file" '^name: identities$' "the declaration does not name the factory identities"
  require "$file" '^id: identities$' "the declaration does not declare the agent identities"
  require "$file" '^## Operator approval' "the proposal has no Operator approval section"
  require "$file" '^## Operator prerequisites' "the proposal has no Operator prerequisites section"
  require "$file" '^## Proposed home' "the proposal has no Proposed home section"
  require "$file" '^## Mapping' "the proposal has no source, queue, agent and gate mapping"
  require "$file" '^## Proposed declaration' "the proposal has no proposed declaration"
  require "$file" '(?i)owner decision required' "the proposal does not mark the owner decision as required"
  require "$file" 'FACTORY_LEDGER_TOKEN' "the proposal does not name FACTORY_LEDGER_TOKEN"
  require "$file" 'FACTORY_LEDGER_SPOOL' "the proposal does not name the host spool"
  require "$file" 'factory validate' "the proposal has no validation step"
  require "$file" '^  kind: manual$' "the agent trigger is not manual"
  require "$file" '^automation: none$' "the agent does not declare automation: none"
  require "$file" '^kind: release$' "the declaration has no release gate"
  require "$file" 'APPROVER-TO-BE-NAMED' "the approver is not left for the operator to name"
  forbid "$file" 'FACTORY_LEDGER_TOKEN *[=:] *[^ $<{]' "the proposal writes a FACTORY_LEDGER_TOKEN value"
  forbid "$file" '(ghp_|gho_|ghs_|github_pat_|xox[abp]-|sk-ant-|sk-[A-Za-z0-9]{20})' "the proposal holds a credential"
  only "$file" 'approver: ' 'APPROVER-TO-BE-NAMED' "the proposal names an approver the operator did not name"
  structure "$file"
  pinned "$file"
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
  if [ "$expected" = repin ]; then
    if [ "${#failures[@]}" -eq 1 ] && [[ "${failures[0]}" == "a declaration block differs from the reviewed text"* ]]; then
      echo "control $name: fails only on the pinned digest (${failures[0]})"
      return 0
    fi
    echo "control $name: expected only the pinned digest to fail, got ${#failures[@]} failures"
    [ "${#failures[@]}" -eq 0 ] || printf '  - %s\n' "${failures[@]}"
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

toil='\[ledger\]\nactor = "identities"\nqueue = "toil"\n'

controls=(
  "unchanged|holds||s/\\A//"
  "empty|fails|the proposal is absent or empty|s/.*//s"
  "other-factory|fails|does not name the factory identities|s/^name: identities\$/name: other/m"
  "other-actor|fails|does not write actor = \"identities\" exactly once|s/actor = \"identities\"/actor = \"other\"/g"
  "no-approval-section|fails|has no Operator approval section|s/^## Operator approval/## Approval/m"
  "no-prerequisites-section|fails|has no Operator prerequisites section|s/^## Operator prerequisites/## Prerequisites/m"
  "no-home|fails|has no Proposed home section|s/^## Proposed home/## Home/m"
  "no-owner-decision|fails|does not mark the owner decision as required|s/owner decision required/owner chosen/gi"
  "no-token-name|fails|does not name FACTORY_LEDGER_TOKEN|s/FACTORY_LEDGER_TOKEN/LEDGER_SECRET/g"
  "no-spool|fails|does not name the host spool|s/FACTORY_LEDGER_SPOOL/LEDGER_FILE/g"
  "scheduled-trigger|fails|the agent trigger is not manual|s/^  kind: manual\$/  kind: schedule/m"
  "event-trigger-beside-manual|fails|writes a kind outside the reviewed list|s/^  kind: manual\$/  kind: manual\\n  kind: event/m"
  "granted-automation|fails|declares automation other than none|s/^automation: none\$/automation: full/m"
  "guessed-approver|fails|names an approver the operator did not name|s/^approver: APPROVER-TO-BE-NAMED\$/approver: jane/m"
  "written-token|fails|writes a FACTORY_LEDGER_TOKEN value|s/\\z/\\nFACTORY_LEDGER_TOKEN=abc123\\n/"
  "pasted-credential|fails|holds a credential|s/\\z/\\nghp_0123456789abcdefghijklmnopqrstuvwxyz\\n/"
  "no-release-gate|fails|has no release gate|s/^kind: release\$/kind: work/m"
  "guessed-person|fails|names an id outside the canonical layout|s/^  - id: APPROVER-TO-BE-NAMED\$/  - id: jane-doe/m"
  "second-person|fails|names an id outside the canonical layout|s/^people:\$/people:\n  - id: jane-doe\n    role: Guessed.\n    reads: [review]/m"
  "ledger-schedule-trigger|fails|writes a trigger outside the exact layout|s/^trigger = \"manual\"\$/trigger = \"schedule\"/m"
  "ledger-event-trigger-last|fails|writes a trigger outside the exact layout|s/(.*)^trigger = \"manual\"\$/\$1trigger = \"event\"/ms"
  "ledger-trigger-absent|fails|exactly once|s/^trigger = \"manual\"\n//m"
  "p-flow|fails|names an id outside the canonical layout|s/^(people:\n)/\$1  - {id: jane-doe, role: Guessed., reads: [review]}\n/m"
  "p-keyorder|fails|names an id outside the canonical layout|s/^(people:\n)/\$1  - role: Guessed.\n    id: jane-doe\n    reads: [review]\n/m"
  "p-wideindent|fails|names an id outside the canonical layout|s/^(people:\n)/\$1  -   id: jane-doe\n      role: Guessed.\n      reads: [review]\n/m"
  "p-multi|fails|names an approver outside the canonical layout|s/^(approver: APPROVER-TO-BE-NAMED\n)/\$1multiApprover:\n  approvers: [jane-doe, APPROVER-TO-BE-NAMED]\n  coverage: all\n/m"
  "l-inline|fails|a TOML key names ledger|s/^\[ledger\]\nactor = \"identities\"\nqueue = \"cve\"\ntrigger = \"manual\"\n/ledger = { actor = \"identities\", queue = \"cve\", trigger = \"schedule\" }\n/m"
  "l-spaced-header|fails|a TOML header names ledger|s/^\[ledger\]\n(actor = \"identities\"\nqueue = \"cve\"\n)trigger = \"manual\"/[ ledger ]\n\$1trigger = \"schedule\"/m"
  "l-trailing-ws|fails|a TOML header names ledger|s/^\[ledger\]\n(actor = \"identities\"\nqueue = \"cve\"\n)trigger = \"manual\"/[ledger] \n\$1trigger = \"schedule\"/m"
  "l-indented|fails|writes a trigger outside the exact layout|s/^trigger = \"manual\"\$/  trigger = \"schedule\"/m"
  "l-all-schedule|fails|writes a trigger outside the exact layout|s/^trigger = \"manual\"\$/trigger = \"schedule\"/mg"
  "unknown-fence|fails|a language this check does not read|s/^\`\`\`toml\$/\`\`\`ini/m"
  "sh-approver|fails|passes --approver a value|s/--approver <approved-person-id>/--approver jane-doe/"
  "sh-approver-equals|fails|passes --approver a value|s/--approver <approved-person-id>/--approver=jane-doe/"
  "sh-token|fails|not the prompting form|s/^(gh secret set FACTORY_LEDGER_TOKEN) (--repo .*)\$/\$1 --body s3cr3tvalue \$2/m"
  "sh-token-short|fails|not the prompting form|s/^(gh secret set FACTORY_LEDGER_TOKEN) (--repo .*)\$/\$1 -b s3cr3tvalue \$2/m"
  "sh-token-pipe|fails|not the prompting form|s/^(gh secret set FACTORY_LEDGER_TOKEN .*)\$/printf s3cr3tvalue | \$1/m"
  "sh-token-file|fails|not the prompting form|s/^(gh secret set FACTORY_LEDGER_TOKEN .*)\$/\$1 < token.txt/m"
  "md-tilde-toil|fails|a fence does not start at column 0|s/^\`\`\`toml\n(\$toil)trigger = \"manual\"\n((?:.*\n)*?)\`\`\`\n/~~~toml\n\$1trigger = \"schedule\"\n\$2~~~\n/m"
  "md-indent-toil|fails|a fence does not start at column 0|s/^\`\`\`toml\n(\$toil)trigger = \"manual\"\n((?:.*\n)*?)\`\`\`\n/   \`\`\`toml\n\$1trigger = \"schedule\"\n\$2   \`\`\`\n/m"
  "t-escaped-table|fails|a TOML line quotes a key|s/^\[ledger\]\n(actor = \"identities\"\nqueue = \"toil\"\n)trigger = \"manual\"/[\"l\\\\u0065dger\"]\n\$1\"t\\\\u0072igger\" = \"schedule\"/m"
  "toml-toil-trigger-legit|repin||s/^(\$toil)trigger = \"manual\"\n\n/\$1trigger = \"manual\"\n\n[jira.labels]\ntoil_trigger = \"fiddle\/toil\"\n\n/m"
  "y-escaped-person|fails|a YAML line quotes a key|s/^(people:\n)/\$1  - \"i\\\\x64\": jane-doe\n    role: Guessed.\n    reads: [review]\n/m"
  "y-complex-person|fails|a YAML line writes a complex key|s/^(people:\n)/\$1  - ? id\n    : jane-doe\n    role: Guessed.\n    reads: [review]\n/m"
  "y-tagged-kind|fails|a YAML line tags a value|s/^  kind: manual\$/  kind: !!str event/m; s/\\z/\\n  kind: manual\\n/"
  "ledger-token-key|fails|a [ledger] table holds the key token,|s/^(\$toil)/\$1token = \"fct0123456789abcdef\"\n/m"
  "outcomes-waiting-key|fails|a [ledger.outcomes] table holds the key waiting,|s/^(\[ledger.outcomes\]\n)/\$1waiting = { outcome = \"escalated\" }\n/m"
  "ledger-not-a-key|fails|a [ledger] line is not a bare key|s/^(\$toil)/\$1fct0123456789abcdef\n/m"
  "a1-escaped-kind|fails|a YAML or TOML line contains a backslash|s/^(\`\.factory\/gates\/merge\.yaml\`\n)/\`.factory\/agents\/sweep.yaml\`\n\n\`\`\`yaml\nid: sweep\nkind: agent\nreads: [cve]\ntrigger:\n  kind: \"sch\\\\x65dule\"\nautomation: none\n\`\`\`\n\n\$1/m"
  "actor-person-steer|fails|does not write actor = \"identities\" exactly once|s/^\[ledger\]\nactor = \"identities\"\n(queue = \"steer\"\n)/[ledger]\nactor = \"jane-doe\"\n\$1/m"
  "actor-app-steer|fails|does not write actor = \"identities\" exactly once|s/^\[ledger\]\nactor = \"identities\"\n(queue = \"steer\"\n)/[ledger]\nactor = \"snowplow-identities-ai\"\n\$1/m"
  "actor-absent-steer|fails|does not write actor = \"identities\" exactly once|s/^\[ledger\]\nactor = \"identities\"\n(queue = \"steer\"\n)/[ledger]\n\$1/m"
  "power-grant|fails|a YAML line grants a power|s/^(automation: none\n)/\$1power: send-back\n/m"
  "no-automation|fails|the agent does not declare automation: none|s/^automation: none\n//m"
  "pinned-digest|repin||s/^(\$toil(?:.*\n)*?broken = .*\n)/\$1\n/m"
  "unclosed-fence|fails|a fenced block is not closed|s/(.*)^\`\`\`\n/\$1/ms"
  "workflow-step-id|fails|names an id outside the canonical layout|s/^(\`\`\`yaml\n)(FACTORY_LEDGER_TOKEN: )/\$1- id: run\n\$2/m"
)

passed=0
total=${#controls[@]}
for entry in "${controls[@]}"; do
  IFS='|' read -r name expected reason expr <<<"$entry"
  expr=${expr//\$toil/$toil}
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
