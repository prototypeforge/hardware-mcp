#!/usr/bin/env bash
# Everything CI runs, in the same order. Run this before pushing.
#
#   scripts/check.sh
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n==> %s\n' "$*"; }

step "format"
scripts/fmt.sh --check

step "lint"
cargo clippy --workspace --all-targets --locked -- -D warnings

step "tests"
scripts/test.sh

step "smoke test (release binary)"
scripts/smoke.sh

step "changelog"
# The version in Cargo.toml must have its notes: the release workflow publishes them.
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
scripts/release-notes.sh "$version" >/dev/null
scripts/changelog.sh --check
echo "CHANGELOG.md has notes for $version; the entries in changelog.d/ are well formed"

printf '\nAll checks passed.\n'
