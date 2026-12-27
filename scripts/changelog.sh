#!/usr/bin/env bash
# Changelog entries are files in changelog.d/ until a release collects them.
#
#   scripts/changelog.sh --check   fail if a file there is misnamed or empty
#   scripts/changelog.sh collect   move them into CHANGELOG.md, under [Unreleased]
#   scripts/changelog.sh --none    fail if any is left (the release workflow)
set -euo pipefail
cd "$(dirname "$0")/.."
kinds=(added changed deprecated removed fixed security)

shopt -s nullglob
entries=()
for file in changelog.d/*; do
  [[ "$file" == changelog.d/README.md ]] || entries+=("$file")
done

check() {
  local file name kind
  for file in ${entries[@]+"${entries[@]}"}; do
    name=${file#changelog.d/}
    kind=${name%.md}
    kind=${kind##*.}
    if [[ "$name" != *.*.md || " ${kinds[*]} " != *" $kind "* ]]; then
      echo "$file: expected changelog.d/<name>.<kind>.md, with a kind of: ${kinds[*]}" >&2
      return 1
    fi
    if [[ "$(head -c 2 "$file")" != "- " ]]; then
      echo "$file: an entry is a list item, starting with \"- \"" >&2
      return 1
    fi
  done
}

collect() {
  local kind heading files work
  work=$(mktemp)
  for kind in "${kinds[@]}"; do
    files=(changelog.d/*."$kind".md)
    [[ ${#files[@]} -gt 0 ]] || continue
    heading="### ${kind^}"
    # Under the kind's heading in [Unreleased], or under a new one at its end.
    awk -v heading="$heading" -v list="${files[*]}" '
      function entries(  n, i, names, line) {
        n = split(list, names, " ")
        for (i = 1; i <= n; i++) while ((getline line < names[i]) > 0) if (line != "") print line
      }
      function add() { print heading; print ""; entries(); print ""; done = 1 }
      inside && !done && $0 == heading { print; getline; print; entries(); done = 1; next }
      inside && !done && (/^## \[/ || /^\[[^]]+\]: /) { add() }
      /^## \[/ { inside = ($0 ~ /^## \[Unreleased\]/); found = found || inside }
      { print }
      END { if (inside && !done) { print ""; add() } if (!found) exit 1 }
    ' CHANGELOG.md >"$work" || { echo "CHANGELOG.md has no [Unreleased] section" >&2; exit 1; }
    cat "$work" >CHANGELOG.md
    rm "${files[@]}"
  done
  rm -f "$work"
}

case "${1:-}" in
  --check) check ;;
  --none)
    if [[ ${#entries[@]} -gt 0 ]]; then
      echo "not in CHANGELOG.md yet: ${entries[*]} (run scripts/changelog.sh collect)" >&2
      exit 1
    fi
    ;;
  collect) check && collect ;;
  *) sed -n '2,7s/^# \{0,1\}//p' "$0" >&2; exit 2 ;;
esac
