#!/usr/bin/env bash
# Format all Rust code, or check it with --check. `cargo fmt` alone misses the
# device adapters, because a build script adds them to the crate.
#
#   scripts/fmt.sh [--check]
set -euo pipefail
cd "$(dirname "$0")/.."
cargo fmt --all -- "$@"
# rustfmt follows the modules each of these declares.
rustfmt --edition 2021 "$@" crates/hwmcp-devices/src/devices/*/mod.rs
