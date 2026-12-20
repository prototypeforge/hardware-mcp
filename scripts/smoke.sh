#!/usr/bin/env bash
# End-to-end smoke test of the release binary: start the MCP server with a
# simulated multimeter and oscilloscope, talk JSON-RPC to it over stdio like a
# client would, and check that a voltage reading and a waveform come back.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release --locked -p hwmcp-server
bin="${CARGO_TARGET_DIR:-target}/release/hardware-mcp"

data_dir=$(mktemp -d)
trap 'rm -rf "$data_dir"' EXIT

requests=(
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}'
  '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"devices","arguments":{}}}'
  '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"measure","arguments":{"device":"sim-dmm","quantity":"voltage_dc"}}}'
  '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"invoke","arguments":{"device":"sim-scope","command":"trigger.status"}}}'
  '{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"capture","arguments":{"device":"sim-scope","channel":1}}}'
)

# Keep stdin open briefly after the last request so the server can answer.
output=$( { printf '%s\n' "${requests[@]}"; sleep 1; } | "$bin" serve --sim dmm,scope --data-dir "$data_dir" 2>/dev/null )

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

expect "scope command did not run"        '"command":"trigger.status","operation":"get"'
expect "no waveform statistics came back" '"frequency_estimate_hz":1000\.0'

[[ $(wc -l <<<"$output") -eq 6 ]] || fail "expected exactly 6 responses on stdout"

csv=$(find "$data_dir" -name '*-sim-scope-ch1.csv')
[[ -n "$csv" && $(wc -l <"$csv") -eq 1201 ]] || fail "the captured waveform was not saved as a 1200-sample CSV"

echo "smoke test passed: $("$bin" --version) read a voltage and captured a waveform from simulated instruments"
