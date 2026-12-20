#!/usr/bin/env bash
# Build a release binary for one target and pack it for distribution.
#
#   scripts/package.sh                               # this machine
#   scripts/package.sh aarch64-unknown-linux-musl    # Raspberry Pi, 64-bit
#
# Writes dist/hardware-mcp-<version>-<target>.tar.gz and its .sha256.
# Linux targets are built against musl, so the binary is static and runs on
# any distribution of that architecture, whatever its C library version.
# The project has no C dependencies, so Rust's own linker can cross-link them;
# the only thing to install is the target: rustup target add <target>
set -euo pipefail
cd "$(dirname "$0")/.."

host=$(rustc -vV | sed -n 's/^host: //p')
target=${1:-$host}
version=$(cargo metadata --no-deps --format-version 1 --locked |
  sed -n 's/.*"name":"hwmcp-server","version":"\([^"]*\)".*/\1/p')
[[ -n "$version" ]] || { echo "cannot read the version from cargo metadata" >&2; exit 1; }

case "$target" in
  *-linux-musl*)
    # Static, and linked with the linker that ships with Rust: no cross toolchain needed.
    export RUSTFLAGS="${RUSTFLAGS:-} -C linker=rust-lld -C target-feature=+crt-static"
    ;;
esac

# Debug symbols triple the download and nobody debugs a release archive.
CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release --locked --target "$target" -p hwmcp-server

name="hardware-mcp-$version-$target"
stage="dist/$name"
rm -rf "$stage" "dist/$name.tar.gz" "dist/$name.tar.gz.sha256"
mkdir -p "$stage"
cp "target/$target/release/hardware-mcp" README.md LICENSE-MIT LICENSE-APACHE "$stage/"
tar -C dist -czf "dist/$name.tar.gz" "$name"
rm -rf "$stage"

# sha256sum on Linux, shasum on macOS.
if command -v sha256sum >/dev/null; then sum=(sha256sum); else sum=(shasum -a 256); fi
(cd dist && "${sum[@]}" "$name.tar.gz" >"$name.tar.gz.sha256")

echo "packaged dist/$name.tar.gz"
