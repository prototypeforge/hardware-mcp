#!/usr/bin/env bash
# Everything CI runs, in the same order. Run this before pushing.
#
#   scripts/check.sh
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n==> %s\n' "$*"; }

step "format"
cargo fmt --all --check

step "lint"
cargo clippy --workspace --all-targets --locked -- -D warnings

step "tests"
scripts/test.sh

step "smoke test (release binary)"
scripts/smoke.sh

printf '\nAll checks passed.\n'
