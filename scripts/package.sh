#!/usr/bin/env bash
# Build a release binary for one target and pack it for distribution.
#
#   scripts/package.sh                               # this machine
#   scripts/package.sh aarch64-unknown-linux-musl    # Raspberry Pi, 64-bit
#
#   scripts/package.sh x86_64-pc-windows-msvc        # Windows, run from Git Bash
#
# Writes dist/hardware-mcp-<version>-<target>.tar.gz (.zip for Windows) and its .sha256.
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
case "$target" in
  *-windows-*) exe=.exe archive="$name.zip" ;;
  *) exe="" archive="$name.tar.gz" ;;
esac
rm -rf "$stage" "dist/$archive" "dist/$archive.sha256"
mkdir -p "$stage"
cp "target/$target/release/hardware-mcp$exe" README.md LICENSE "$stage/"
# The label font is built into the program; its license travels with it.
cp crates/hwmcp-label/fonts/LICENSE-DejaVu.txt "$stage/"
if [[ "$archive" == *.zip ]]; then
  # Git Bash has no zip; 7-Zip is on GitHub's Windows runners and most Windows machines.
  if command -v 7z >/dev/null; then (cd dist && 7z a -tzip -bso0 -bsp0 "$archive" "$name")
  else (cd dist && zip -qr "$archive" "$name"); fi
else
  tar -C dist -czf "dist/$archive" "$name"
fi
rm -rf "$stage"

# sha256sum on Linux, shasum on macOS.
if command -v sha256sum >/dev/null; then sum=(sha256sum); else sum=(shasum -a 256); fi
(cd dist && "${sum[@]}" "$archive" >"$archive.sha256")

echo "packaged dist/$archive"
