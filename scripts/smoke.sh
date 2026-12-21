#!/usr/bin/env bash
# End-to-end smoke test of the release binary: start the MCP server with the
# simulated instruments (multimeter, oscilloscope, Modbus power supply, shell
# network analyzer) and a bridge plugin, talk JSON-RPC to it over stdio like a
# client would, and check that readings, a waveform and a sweep come back, that
# the operator's policy is enforced, that the recorded sessions replay, and
# that the driver library passes its lint.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release --locked -p hwmcp-server
bin="${CARGO_TARGET_DIR:-target}/release/hardware-mcp"

data_dir=$(mktemp -d)
trap 'rm -rf "$data_dir"' EXIT
# The smoke test keeps its own list of saved devices, away from the user's.
export HARDWARE_MCP_BENCH="$data_dir/bench.toml"
# A bridge program: presents some instrument as line-based SCPI on stdin/stdout.
cat >"$data_dir/bridge.sh" <<'SH'
while IFS= read -r line; do
  case "$line" in
    "*IDN?") echo "ACME,BRIDGE-1,B007,2.0" ;;
    "SYSTem:ERRor?") echo '0,"No error"' ;;
    "MEASure:VOLTage:DC?") echo "1.25" ;;
  esac
done
SH
# The descriptor that tells hardware-mcp what the bridged instrument can do.
mkdir -p "$data_dir/drivers"
cat >"$data_dir/drivers/bridge.toml" <<'TOML'
[driver]
id       = "acme.bridge"
name     = "ACME instrument behind a bridge program"
class    = ["multimeter"]
protocol = "scpi"
status   = "untested"
notes    = "Used by the smoke test."
idn_examples = ["ACME,BRIDGE-1,B007,2.0"]

[[match]]
idn = { manufacturer = "ACME", model = "BRIDGE-1" }

[[capability.measure]]
quantity = "voltage_dc"
dashboard = "DC voltage"
unit     = "V"
query    = "MEASure:VOLTage:DC?"
doc      = "DC voltage."
TOML
cat >"$data_dir/config.toml" <<TOML
[policy.limits]
"timebase.scale" = { max = "10ms" }
"output.voltage" = { max = "5.5V" }

[[plugin]]
name = "bridge"
command = ["sh", "$data_dir/bridge.sh"]
TOML

requests=(
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}'
  '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"devices","arguments":{}}}'
  '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"measure","arguments":{"device":"sim-dmm","quantity":"voltage_dc"}}}'
  '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"invoke","arguments":{"device":"sim-scope","command":"trigger.status"}}}'
  '{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"capture","arguments":{"device":"sim-scope","channel":1}}}'
  '{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"invoke","arguments":{"device":"sim-scope","command":"timebase.scale","args":{"value":"50ms"}}}}'
  '{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"raw","arguments":{"device":"sim-dmm","command":"*RST"}}}'
  '{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"snapshot","arguments":{"device":"sim-scope"}}}'
  '{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"measure","arguments":{"device":"sim-psu","quantity":"input_voltage"}}}'
  '{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"invoke","arguments":{"device":"sim-psu","command":"output.voltage","args":{"value":12}}}}'
  '{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"invoke","arguments":{"device":"sim-psu","command":"output.enabled","args":{"state":true}}}}'
  '{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"sweep","arguments":{"device":"sim-vna","start_hz":80e6,"stop_hz":120e6,"points":41}}}'
  '{"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"connect","arguments":{"address":"plugin://bridge"}}}'
  '{"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"measure","arguments":{"device":"bridge-1","quantity":"voltage_dc"}}}'
  '{"jsonrpc":"2.0","id":16,"method":"tools/call","params":{"name":"spectrum","arguments":{"device":"spectrum analyzer","passes":6}}}'
  '{"jsonrpc":"2.0","id":17,"method":"resources/list","params":{}}'
)

# The server handles requests concurrently, so pace them: later ones depend on
# earlier ones. Keep stdin open briefly after the last so the server can answer.
output=$( { for request in "${requests[@]}"; do printf '%s\n' "$request"; sleep 0.15; done; sleep 1; } | "$bin" --drivers "$data_dir/drivers" serve --sim dmm,scope,psu,vna,ubertooth --config "$data_dir/config.toml" --data-dir "$data_dir/data" --record "$data_dir/sessions" 2>/dev/null )

fail() {
  echo "smoke test FAILED: $1" >&2
  echo "--- server output ---" >&2
  # Long lines (the tool list) would bury the one that matters.
  cut -c1-600 <<<"$output" >&2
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

expect "the operator's limit was not enforced" "outside the operator's limit"
expect "raw access was not denied by default"  'raw access is disabled'
expect "no settings snapshot was taken"        '"name":"[0-9]+-[0-9]+-sim-scope-snapshot\.json"'
expect "saved data is not listed as resources" '"uri":"hwmcp://data/[0-9]+-[0-9]+-sim-scope-ch1\.csv"'

expect "the Modbus supply was not read"              '"quantity":"input_voltage","unit":"V","value":36\.0'
expect "a voltage above the operator's limit was set" '"id":11,.*outside the operator'"'"'s limit'
expect "an output was energized under the default policy" '"id":12,.*"isError":true'
expect "no sweep summary came back"                  '"max_db_at_hz":100000000\.0'
expect "the sweep was not saved as a resource"       '"uri":"hwmcp://data/[0-9]+-[0-9]+-sim-vna-sweep\.s2p"'
expect "the bridge plugin did not connect"           '"address":"plugin://bridge"'
expect "no reading came through the bridge plugin"   '"quantity":"voltage_dc","unit":"V","value":1\.25'

expect "no spectrum scan came back"                  '"id":16,.*"bins":84'
expect "the scan did not find the strongest signal"  '"found":\[\{"dbm":-58\.0,"hz":2437000000\.0\}'
expect "uncalibrated levels were not flagged"        '"id":16,.*"calibrated":false,"caution":"UNCALIBRATED'
expect "the scan was not saved as a resource"        '"uri":"hwmcp://data/[0-9]+-[0-9]+-board-83-spectrum\.csv"'

[[ $(wc -l <<<"$output") -eq 17 ]] || fail "expected exactly 17 responses on stdout"

# The session just recorded, and the transcripts kept with the drivers, must replay.
replayed=$("$bin" --drivers "$data_dir/drivers" replay "$data_dir/sessions" drivers 2>/dev/null) || { output=$replayed; fail "recorded sessions did not replay"; }
[[ $(grep -c '^ok ' <<<"$replayed") -ge 11 ]] || { output=$replayed; fail "expected at least 11 transcripts to replay"; }

# Driver tooling: the shipped descriptors pass the lint, and coverage sees the stored sessions.
linted=$("$bin" driver lint --strict drivers "$data_dir/drivers") || { output=$linted; fail "the driver library does not pass its lint"; }
covered=$("$bin" driver coverage --sessions drivers) || { output=$covered; fail "driver coverage failed"; }
grep -Eq '^sim\.psu +simulated' <<<"$covered" || { output=$covered; fail "coverage does not list the simulated supply"; }

touchstone=$(find "$data_dir" -name '*-sim-vna-sweep.s2p')
[[ -n "$touchstone" && $(grep -vc '^[!#]' "$touchstone") -eq 41 ]] || fail "the sweep was not saved as a 41-point Touchstone file"

scan=$(find "$data_dir" -name '*-board-83-spectrum.csv')
[[ -n "$scan" && $(wc -l <"$scan") -eq 85 ]] || fail "the spectrum scan was not saved as an 84-bin CSV"

csv=$(find "$data_dir" -name '*-sim-scope-ch1.csv')
[[ -n "$csv" && $(wc -l <"$csv") -eq 1201 ]] || fail "the captured waveform was not saved as a 1200-sample CSV"

# Saved devices: one saved from the command line is used by name, with no address and no connect call.
"$bin" bench add rail-meter sim://dmm --description "on the 3.3 V rail" >/dev/null || fail "could not save a device"
named=(
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}'
  '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"devices","arguments":{}}}'
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"measure","arguments":{"device":"rail-meter","quantity":"voltage_dc"}}}'
  '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"measure","arguments":{"device":"multimeter","quantity":"voltage_dc"}}}'
)
output=$( { for request in "${named[@]}"; do printf '%s\n' "$request"; sleep 0.15; done; sleep 1; } | "$bin" serve 2>/dev/null )
expect "the saved device was not listed with its description" '"id":2,.*"description":"on the 3.3 V rail".*"name":"rail-meter"'
expect "the saved device was not used by its name"            '"id":3,.*"unit":"V","value":3\.[0-9]+'
expect "the device was not found by its kind"                 '"id":4,.*"unit":"V","value":3\.[0-9]+'
grep -q 'classes = \["multimeter"\]' "$HARDWARE_MCP_BENCH" || fail "what the saved device is was not written back"

# The daemon: two MCP clients over HTTP share one bench, and the live view's API reports it.
daemon_log="$data_dir/daemon.log"
"$bin" daemon --listen 127.0.0.1:0 --sim dmm --data-dir "$data_dir/data" 2>"$daemon_log" &
daemon_pid=$!
trap 'kill "$daemon_pid" 2>/dev/null || true; rm -rf "$data_dir"' EXIT
base=""
for _ in $(seq 50); do
  base=$(sed -n 's/^hardware-mcp: listening on //p' "$daemon_log")
  [[ -n "$base" ]] && break
  sleep 0.1
done
[[ -n "$base" ]] || { output=$(cat "$daemon_log"); fail "the daemon did not start"; }

web() { curl --silent --show-error --noproxy '*' --max-time 10 "$@"; }
rpc() { # session id (may be empty), JSON-RPC message
  web -D "$data_dir/headers" -X POST "$base/mcp" -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' ${1:+-H "Mcp-Session-Id: $1"} -d "$2"
}
open_session() {
  rpc "" '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}' >/dev/null
  local id
  id=$(tr -d '\r' <"$data_dir/headers" | sed -n 's/^[Mm]cp-[Ss]ession-[Ii]d: //p')
  rpc "$id" '{"jsonrpc":"2.0","method":"notifications/initialized"}' >/dev/null
  printf '%s' "$id"
}

[[ $(web "$base/healthz") == ok ]] || fail "the daemon's health check did not answer"
first=$(open_session)
second=$(open_session)
[[ -n "$first" && -n "$second" && "$first" != "$second" ]] || fail "two HTTP clients did not get separate MCP sessions"
output=$(rpc "$first" '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"connect","arguments":{"address":"sim://scope","alias":"shared"}}}')
expect "the first HTTP client could not connect a device" '"alias":"shared"'
output=$(rpc "$second" '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"measure","arguments":{"device":"shared","quantity":"frequency","channel":1}}}')
expect "the second HTTP client could not use the first one's device" '"quantity":"frequency","unit":"Hz","value":1000\.0'
output=$(web "$base/api/state")
expect "the live view's state does not list the shared device" '"alias":"shared"'
# The event stream never ends; a second is plenty to receive what already happened.
output=$(web --max-time 1 "$base/api/events" 2>/dev/null || true)
expect "the live view's events do not report the measurement" '"kind":"operation","op":"measure"'
output=$(web "$base/")
expect "the live view page is not served" '<title>hardware-mcp'
output=$(web -o /dev/null -w '%{http_code}' -H 'Origin: http://elsewhere.example' "$base/api/state")
[[ "$output" == 403 ]] || fail "a request from another web origin was not refused"
kill "$daemon_pid"

echo "smoke test passed: $("$bin" --version) read a voltage, captured a waveform, drove a Modbus supply, swept a network analyzer, scanned a spectrum, used a bridge plugin, enforced the policy, replayed the recorded sessions, linted the drivers, used a saved device by name and shared the bench between two HTTP clients"
