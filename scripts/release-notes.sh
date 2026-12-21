#!/usr/bin/env bash
# Print the CHANGELOG.md section for one version, without its heading:
#   scripts/release-notes.sh 0.1.0-alpha.4
# Fails when the changelog has no section for that version, so a release
# cannot go out without its notes.
set -euo pipefail
cd "$(dirname "$0")/.."

version=${1:?usage: scripts/release-notes.sh <version>}
notes=$(awk -v heading="## [$version]" '
  index($0, heading) == 1 { found = 1; next }
  found && /^## \[/       { exit }
  found && /^\[[^]]+\]: / { exit }
  found                   { print }
' CHANGELOG.md)
# Drop the blank lines around the section.
notes=$(sed -e '/./,$!d' <<<"$notes")
if [[ -z "${notes//[[:space:]]/}" ]]; then
  echo "CHANGELOG.md has no section for version $version" >&2
  exit 1
fi
printf '%s\n' "$notes"
