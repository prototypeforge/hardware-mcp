#!/usr/bin/env bash
# Run the test battery. No hardware needed: everything runs against simulated
# and scripted instruments.
#
#   scripts/test.sh                  all tests in the workspace
#   scripts/test.sh -p hwmcp-driver  one crate
#   scripts/test.sh overload         tests whose name contains "overload"
#
# Arguments are passed straight to `cargo test`.
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ $# -eq 0 ]]; then
  set -- --workspace
fi
cargo test --locked "$@"
