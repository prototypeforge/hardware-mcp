#!/usr/bin/env bash
# Write the device support table of the README from the device pages.
#
#   scripts/support-table.sh           update README.md
#   scripts/support-table.sh --check   fail if it is out of date
#
# Part of preparing a release. Pull requests that add a device leave the README
# alone, so that two of them never touch the same lines.
set -euo pipefail
cd "$(dirname "$0")/.."

updated=$(mktemp)
table=$(mktemp)
trap 'rm -f "$updated" "$table"' EXIT
{
  echo '| Driver | Instruments | Status | Coverage |'
  echo '|---|---|---|---|'
  # The row of each page is the first line that starts with a driver id.
  for page in docs/devices/*.md; do
    grep -m1 '^| `[a-z0-9_.]*` |' "$page" || { echo "$page has no row for the support table" >&2; exit 1; }
  done
  echo '| `generic.scpi` | anything that answers `*IDN?` | n/a | identification and policy-gated `raw` only |'
  echo '| `sim.*` | built-in simulators | simulated | everything their descriptors declare |'
} >"$table"

awk -v table="$table" '
  /^<!-- end of support table/ { inside = 0; ends++ }
  !inside { print }
  /^<!-- support table/ { inside = 1; starts++; while ((getline line < table) > 0) print line }
  END { if (starts != 1 || ends != 1) exit 1 }
' README.md >"$updated" || { echo "README.md has lost the marks around its support table" >&2; exit 1; }

if [[ "${1:-}" == --check ]]; then
  diff -u README.md "$updated" || { echo "run scripts/support-table.sh" >&2; exit 1; }
else
  cat "$updated" >README.md
fi
