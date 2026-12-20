#!/usr/bin/env bash
# End-to-end smoke test of the release binary: start the MCP server with a
# simulated multimeter, talk JSON-RPC to it over stdio like a client would,
# and check that a voltage reading comes back.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release --locked -p hwmcp-server
bin=target/release/hardware-mcp

requests=(
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}'
  '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"devices","arguments":{}}}'
  '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"measure","arguments":{"device":"sim-dmm","quantity":"voltage_dc"}}}'
)

# Keep stdin open briefly after the last request so the server can answer.
output=$( { printf '%s\n' "${requests[@]}"; sleep 1; } | "$bin" serve --sim dmm 2>/dev/null )

fail() {
  echo "smoke test FAILED: $1" >&2
  echo "--- server output ---" >&2
  echo "$output" >&2
  exit 1
}

expect() { # description, pattern
  grep -Eq -- "$2" <<<"$output" || fail "$1"
}

expect "server did not identify itself"   '"serverInfo":\{"name":"hardware-mcp"'
expect "tool list is missing 'measure'"   '"name":"measure"'
expect "simulated DMM is not listed"      '"alias":"sim-dmm"'
expect "no voltage reading came back"     '"structuredContent":\{"overload":false,"quantity":"voltage_dc","unit":"V","value":3\.[0-9]+\}'

[[ $(wc -l <<<"$output") -eq 4 ]] || fail "expected exactly 4 responses on stdout"

echo "smoke test passed: $("$bin" --version) read a voltage from the simulated multimeter"
