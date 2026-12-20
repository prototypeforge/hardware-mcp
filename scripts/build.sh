#!/usr/bin/env bash
# Build the workspace.
#
#   scripts/build.sh            debug build   -> target/debug/hardware-mcp
#   scripts/build.sh --release  release build -> target/release/hardware-mcp
set -euo pipefail
cd "$(dirname "$0")/.."

profile=debug
args=(--workspace --locked)
if [[ "${1:-}" == "--release" ]]; then
  profile=release
  args+=(--release)
elif [[ $# -gt 0 ]]; then
  echo "usage: scripts/build.sh [--release]" >&2
  exit 2
fi

cargo build "${args[@]}"
echo "built ${CARGO_TARGET_DIR:-target}/$profile/hardware-mcp"
