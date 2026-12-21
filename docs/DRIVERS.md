# Writing a driver

A driver is a TOML descriptor in `drivers/<vendor>/<family>.toml`. It tells the server how to recognise
an instrument and maps its functions to typed, documented commands. No Rust is needed for SCPI
instruments. The existing descriptors are the best reference: `drivers/sim/scope.toml` is small and uses
every feature.

The goal is a driver that maps the instrument's **whole** function set. Work from the manufacturer's
programming guide, section by section, and say in `notes` what you left out.

## 1. Identify the instrument

```toml
[driver]
id       = "acme.dmm6000"                 # vendor.family, lowercase
name     = "ACME DMM6000 series multimeter"
class    = ["multimeter"]                 # multimeter, oscilloscope, power_supply, ...
protocol = "scpi"
status   = "untested"                     # verified | untested | simulated
coverage = "partial"                      # full | partial
notes    = "Not mapped: data logging, math functions."
idn_examples = ["ACME,DMM6010,AC123456,1.02"]   # real *IDN? replies, one per model you know

[[match]]
idn = { manufacturer = "ACME", model = "DMM60[1-4]0" }
```

`match` patterns are regular expressions, anchored and case-insensitive. Every `idn_examples` entry must
be claimed by the driver's own match rules, and no two drivers may claim the same example; the loader and
the tests check both. Keep `status = "untested"` until the driver has run on the real instrument.

Instruments with channels declare them once:

```toml
[topology]
channel = { count = 4, scpi = "CHANnel{n}" }
```

## 2. Portable capabilities

These back the tools that work the same on every instrument of a class.

```toml
[[capability.measure]]                    # the `measure` tool
quantity = "voltage_dc"
unit     = "V"
query    = "MEASure:VOLTage:DC?"          # may use {channel}
doc      = "DC voltage."

[capability.waveform]                     # the `capture` tool
setup    = [":WAVeform:SOURce {channel}", ":WAVeform:MODE NORMal", ":WAVeform:FORMat BYTE"]
preamble = ":WAVeform:PREamble?"
data     = ":WAVeform:DATA?"
decoder  = "rigol"                        # how preamble and data combine into volts
unit     = "V"

[capability.screenshot]                   # the `screenshot` tool
query = ":DISPlay:DATA? ON,OFF,PNG"
```

### Values for the virtual bench: `dashboard`

The daemon's virtual bench is a canvas where the operator places values and watches them: a supply's
output voltage, a meter's reading, a scope's frequency. It offers only what a driver marks with the
`dashboard` key, so deciding what a device shows there is part of writing its driver.

```toml
[[capability.measure]]
quantity  = "voltage_dc"
dashboard = "Output voltage"              # the name on the tile; `true` makes one from the quantity
unit      = "V"
query     = "MEASure:VOLTage? {channel}"  # per channel: the bench offers one tile per channel
doc       = "Voltage at the output terminals."

[[command]]
id        = "output.enabled"
dashboard = "Output on"                   # the value `get` returns is shown; the bench never sets
doc       = "Output on or off."
safety    = "actuate"
args      = [{ name = "state", type = "bool" }]
set       = "OUTP {state}"
get       = "OUTP?"
```

A tile is read again and again, every 0.5 to 10 seconds, for as long as the page is open. So mark a
value only when that is harmless:

- **Yes:** output voltage, current and power, setpoints, on/off states, a scope's automatic
  measurements, temperatures, battery level.
- **No:** a reading that drives the device under test (diode test, continuity), one that takes seconds,
  and anything that clears a status when read. On a multimeter each quantity switches the measuring
  function, so two tiles of different quantities make its relays click on every read; that is the
  operator's choice, but worth a word in the `doc`.

The descriptor is refused when `dashboard` is on a command without `get`, on a `get` that acts on the
hardware (a query-only command classed `actuate` or `dangerous`), or on a `get` that needs an argument
other than one channel. The name is at most 40 characters. `driver lint` warns when a driver has
measurements and marks none of them.

Use the same quantity names as the other drivers of the class (`voltage_dc`, `resistance`, `frequency`,
`voltage_pp`, ...), so a model's request works across instruments. `rigol` is the only waveform decoder
so far; another data format needs a small addition in `crates/hwmcp-driver`.

## 3. Commands

Everything else the instrument can do becomes a `[[command]]`.

```toml
[[command]]
id     = "channel.coupling"               # dotted lowercase words; the first is the search group
doc    = "Input coupling of a channel."
safety = "configure"                      # read | configure | actuate | dangerous
args   = [
  { name = "channel", type = "channel" },
  { name = "value", type = "enum", values = ["AC", "DC", "GND"] },
]
set    = ":{channel}:COUPling {value}"
get    = ":{channel}:COUPling?"

[[command]]
id        = "acquisition.autoscale"
doc       = "Let the instrument choose scales and trigger for the present signal."
action    = ":AUToscale"
settle_ms = 2000                          # how long the instrument is busy afterwards
```

- **Forms.** `set` writes, `get` reads back, `action` runs something. `set` must take the arguments of
  `get` plus at least one more; which arguments a call supplies selects the form. `action` stands alone.
- **Argument types.** `quantity` (with `unit`, optional `min` / `max`, accepts `0.2` or `"200mV"`), `int`,
  `bool` (sent as `ON` / `OFF`), `enum` (with `values`), `string`, `channel`.
- **Enum values** are written in SCPI notation: `"POSitive"` is offered to the model as `positive`, sent
  as `POS`, and both `POS` and `POSITIVE` are recognised in replies.
- **Reading back.** A value reads back with the type it is written with. For a query-only command, or a
  reply of a different type, add `returns = { type = "enum", values = [...] }`.
- **Ranges** are enforced before anything is sent. Declare the instrument's real limits.
- **Documentation** is what the model searches and reads. Say what the setting does and name its unit.

### Safety classes

Choose honestly; the operator's policy is built on them.

| Class | Use for |
|---|---|
| `read` | Query-only commands |
| `configure` | Settings that change how the instrument measures: ranges, timebase, trigger. The default, except on sourcing instruments (below) |
| `actuate` | Anything that energizes or switches something outside the instrument, or changes what protects it: output enable, source voltage, current or power level, generator waveform, amplitude and offset, protection levels and their on/off switches, preset recall, reset, relays, loads |
| `dangerous` | Calibration, firmware, anything that can damage the instrument or cannot be undone. Never runs |

Reading a setting back with `get` is always treated as `read`. The exception is a query-only command
(no `set`) classed `actuate` or `dangerous`, such as a bus read that drives the lines: its `get` is
checked against the policy like an action.

A driver of class `power_supply`, `signal_generator` or `electronic_load` must state `safety` on every
command that has a `set` or an `action`; the descriptor does not load otherwise. Such an instrument
drives whatever is wired to it, and a forgotten key would make the command `configure`, which no policy
holds back. Write `safety = "configure"` only for what cannot change the outputs: a display, a key lock.

Mark a command that loads settings stored in the instrument (a preset, a saved state) with
`recalls_settings = true`. Its values are not in its arguments, so an operator's limits cannot check
them, and the command is refused on a device that has limits.

## 4. Check it

Lint it first; this needs no rebuild and no test run:

```sh
hardware-mcp driver lint path/to/driver.toml
```

It reports why a descriptor does not load, templates that do not fit the protocol, and habits that make a
driver unsafe: an output switch or source level classed `configure`, an energizing command whose numeric
argument has no `min` and `max`, missing `notes`. Warnings fail CI for descriptors in `drivers/`.

Then add the file to the `BUILTIN` list in `crates/hwmcp-driver/src/lib.rs`, and:

```sh
scripts/test.sh -p hwmcp-driver      # the descriptor loads; ids, types and templates are consistent
scripts/test.sh -p hwmcp-session     # every measurement and command renders and runs against a scripted instrument
hardware-mcp drivers                 # it is in the library
```

To try a descriptor without rebuilding, keep it in a folder of its own and pass `--drivers <dir>`.

To see how much of the instrument you have mapped, put the command list from its programming manual in a
text file, one command per line in the manual's notation, and compare:

```sh
hardware-mcp driver coverage --driver vendor.model --reference commands.txt
```

Commands are compared by header in short form, so `:SOURce[<n>]:VOLTage[:LEVel] {<v>|MIN|MAX}` in the list
matches `:SOURce{channel}:VOLTage {value}` in the descriptor. The same command with `--sessions <dir>`
lists the commands no recorded session has exercised.

These tests prove the driver is consistent with itself. They cannot tell whether the command strings are
right for the instrument. Only the next step can.

## 5. Record a session on the real instrument

```sh
hardware-mcp serve --record ./sessions --allow-raw queries
```

Connect the instrument and exercise the driver: every measurement, a setting from each command group set
and read back, a capture, a screenshot. Check the readings against the instrument's display. The server
writes one transcript per session to `./sessions`.

1. Replay it: `hardware-mcp replay ./sessions` must print `ok`.
2. Read it. An outcome line starting `= {"error":` means the instrument rejected something; fix the
   descriptor and record again.
3. Replace the serial number if you would rather not publish it (in the `*IDN?` reply near the top, or
   in the `# identity:` header line for instruments without `*IDN?`).
4. Save it as `drivers/<vendor>/sessions/<what-it-covers>.session`.
5. Set `status = "verified"` and put a real `*IDN?` reply in `idn_examples`.

From then on the test suite replays the transcript on every change: if an edit to the descriptor or to the
server would send the instrument anything different, or read a reply differently, the build fails.

A transcript is a regression test for what it exercised, nothing more. Commands you did not run while
recording are still unverified, so record generously.

## Instruments that do not speak SCPI

Everything above applies; three things differ.

### Identification

There is no `*IDN?`, so the descriptor says how to recognize the instrument. `manufacturer` is fixed
text. `model`, `serial` and `firmware` are each either fixed text or a query (first word ending in `?`):

```toml
[driver]
protocol = "modbus"
idn_examples = ["Riden,RD6006,23456,1.41"]   # manufacturer,model,serial,firmware as identified

[identify]
manufacturer = "Riden"
model        = "REG? 0 map=RD6006:60062,RD6006:60061"
serial       = "REG? 1 u32"
firmware     = "REG? 3 x100"

[[match]]
idn = { manufacturer = "Riden", model = "RD6006" }
```

The driver is attached when the answers satisfy its own `[[match]]` rules, so make the model query
specific: with `map=`, a model number the driver does not list stays a number and does not match.

### Modbus: the register dialect

`protocol = "modbus"`. Connect with `modbus:///dev/ttyUSB0?baud=115200&unit=1` or `modbus-tcp://host`.

| Template | Meaning |
|---|---|
| `REG? 10` | Read holding register 10 as an unsigned 16-bit number |
| `REG? 10 x100` | ... and divide by 100: a register holding 330 reads as `3.3` |
| `REG? 1 u32` | Registers 1 and 2 as one 32-bit number, high word first. Also `i16`, `i32` |
| `REG? 17 map=CV:0,CC:1` | Name the values, for `returns = { type = "enum", ... }` |
| `IREG? 4` | An input register (function 4) instead of a holding register |
| `REG 8 x100 {value}` | Write: the value times 100, rounded. A value that does not fit is an error |
| `REG 18 {state}` | A `bool` argument: `ON` writes 1, `OFF` writes 0 |

Options go between the address and the value. A Modbus exception from the device becomes an instrument
error with the exception code. Coils and discrete inputs are not supported yet.

### Bus Pirate 5 BPIO2

A contributor tested all four read-only commands on 2026-12-20 using one
USB-only Bus Pirate 5 REV10 on Windows x64, firmware `2deb6a4`, BPIO2 2.0.
The board stayed in HiZ with the PSU and pull-ups off. The descriptor keeps
`status = "untested"` pending maintainer verification and `coverage = "partial"`
because only status and I2C scans and reads are mapped.

| Physical test | Result | Evidence |
| --- | --- | --- |
| MCP over stdio | 11 consecutive `status.device` calls and one after reconnect passed | [Two replayable sessions](../drivers/buspirate/sessions/) with COM1 as a placeholder |
| MCP over HTTP | All five calls passed in order: `status.device`, `status.protocol`, `status.pins`, `status.power`, `status.device` | [Sanitized HTTP results](../drivers/buspirate/evidence/bp5-rev10-2deb6a4-http.jsonl) |

The protocol query returned 2.0. The pins query returned eight ADC readings
(66–74 mV), zero direction and value masks, and pull-ups off. The power query
reported the PSU off, no error, 41 mV and 4 mA. The two full snapshots agreed
on the logical state. Electrical accuracy was not independently checked.

The HTTP log contains decoded results and client timings in milliseconds.
Only the 12 stdio calls are covered by `hardware-mcp replay drivers/buspirate/sessions`.

Run `hardware-mcp driver lint` and `hardware-mcp serve --record ./sessions`.
With an MCP client connected over stdio, call these tools in order.

| Tool | Arguments |
|---|---|
| `connect` | `{"address":"sim://bp5","alias":"bp"}` |
| `describe` | `{"device":"bp"}` |
| `search_commands` | `{"device":"bp","query":"status"}` |
| `invoke` | `{"device":"bp","command":"status.device","args":{}}` |
| `disconnect` | `{"device":"bp"}` |

This example uses a **simulated** device with firmware string `SIMULATED`.
Run `hardware-mcp replay ./sessions` to check the facade queries and responses.
A transcript does not contain the binary handshake or establish physical compatibility.
Run `cargo test --workspace --locked bp5` and `cargo test -p hwmcp-protocol --locked bpio`
for the integration and wire tests.

For a physical test, start with USB only, no target or external supply, PSU off
and pins in HiZ. Check the revision and firmware with `i` on the console. Select
[BPIO2](https://docs.buspirate.com/docs/binmode-reference/protocol-bpio2/)
by label in the console's `binmode` menu if necessary. Identify the separate
binary interface by USB metadata and exclude the confirmed console. Never guess
from port order. Close other clients before using the binary port. Example addresses
are `bpio2://COM7`, `bpio2:///dev/ttyACM1` and `bpio2:///dev/cu.usbmodem123`.
The explicit scheme selects BPIO2 since `serial://` expects SCPI. The existing
serial opener uses 115200 8N1 with no flow control, as in the official Rust
example. Opening a port can affect control lines. Do not rely on software to
establish an electrically safe state.

Connect and each invocation send one status request. Hardware major 5 and
protocol major 2 are required. The request asks for minimum minor 0.
`status.device` returns JSON text with model, firmware Git hash, build date,
mode, protocol, pins and power. `status.protocol` returns the protocol version.
`status.pins` reports labels, direction and value bit masks, pull-ups and ADC mV.
`status.power` reports PSU enable and error flags, settings and readings in mV
and mA. Missing optional strings and vectors are null. FlatBuffers scalar defaults
(false and zero) cannot distinguish an omitted field from its default. Treat
readings as firmware reports, never as independent confirmation of safety.

Raw commands are disabled even with `--allow-raw all`. Use an exclusive port.
BPIO2 has no transaction IDs. Unsolicited input, invalid replies and timeouts
invalidate the link. Disconnect, confirm the endpoint is quiet, then reconnect.

#### I2C scan, register reads and VL53L0X ranging

Nine more commands, all classed `actuate`, run only with `--allow-actuate`
(or `--allow-actuate=confirm`). Without it they are refused before anything is sent.

| Command | Sends |
| --- | --- |
| `power.enable` | Supply on at 3.3 V, 50 mA limit. No other voltage or limit can be requested |
| `pullups.set` | On-board pull-ups on or off |
| `i2c.begin` | I2C mode, 10 to 100 kHz, clock stretching off |
| `i2c.scan` | START, address byte, STOP for each 7-bit address 0x08 to 0x77 |
| `i2c.read` | START, address, one register index, repeated START, 1 to 32 bytes, STOP |
| `ranging.start` | The fixed VL53L0X start-up sequence to 0x29, then continuous ranging |
| `ranging.distance` | Waits for a sample, reads it and clears the sensor's interrupt |
| `ranging.stop` | Stops continuous ranging |
| `system.safe_state` | HiZ mode, supply off, pull-ups off |

**The supply stays on until `system.safe_state` runs.** Disconnecting, closing the
client or stopping the server does not switch it off. If a session ends early,
reconnect and run `system.safe_state`, or unplug the board.

SDA is IO0 and SCL is IO1, fixed by the firmware. Scan and read check that the
board is in I2C mode first. Firmware `2deb6a4` reports a NACK, a timeout and a
bus fault with the same error and returns without a STOP, so the adapter sends a
STOP after every failed transfer. A read of a missing device is reported as an
instrument error and the link stays open. A malformed reply, or one with the
wrong number of bytes, still drops the link.

The only data writes are the VL53L0X sequences, always to address 0x29. Their
register values follow ST's VL53L0X API (data init, static init, default tuning
and reference calibration) as documented by Pololu's `vl53l0x-arduino` port; the
measurement timing budget stays at the sensor's default. `ranging.distance`
returns `distance_mm`, the `range_status` (11 means valid) and `valid`. An I2C
address register write is never part of the sequence. No other writes, modes,
pin direction or level changes, voltages other than 3.3 V, LEDs, reset,
bootloader or self-test can be requested: the adapter builds each
ConfigurationRequest and DataRequest itself, and tests decode the frames.
`sim://bp5` has a VL53L0X at 0x29 (model ID 0xEE at
register 0xC0) that answers only while the supply is on and reports 123 mm while ranging.

```text
connect            {"address":"sim://bp5","alias":"bp"}
invoke i2c.begin   {"speed":100}
invoke power.enable
invoke i2c.scan                                  -> [41]
invoke i2c.read    {"address":41,"register":192,"count":3}  -> hex "EEAA10"
invoke ranging.start
invoke ranging.distance                          -> {"distance_mm":123,"range_status":11,"valid":true}
invoke ranging.stop
invoke system.safe_state
```

A contributor ran these commands on 2026-12-21 on the same REV10 board, firmware
`2deb6a4`, Windows x64, over stdio, with a CJVL53L0XV2 module powered from VOUT.
The module has its own pull-ups, so `pullups.set` was not used on hardware.

| Physical test | Result | Evidence |
| --- | --- | --- |
| Supply on | Set 3299 mV, reported 3378 mV and 2 mA, no error | [I2C session](../drivers/buspirate/sessions/bp5-rev10-2deb6a4-i2c-vl53l0x.session) |
| Scan at 100 kHz | Only 0x29 answered | same session |
| Identification registers | `EEAA10` in 10 of 10 reads | same session |
| Continuous ranging, one read per second | 10 of 10 samples valid, 68 to 100 mm | [Ranging session](../drivers/buspirate/sessions/bp5-rev10-2deb6a4-vl53l0x-ranging.session) |
| `system.safe_state` | HiZ, supply off after both runs | both sessions |

Both sessions use COM1 as a placeholder. The distance was not compared with a
reference, so this shows that ranging works, not that it is accurate. The sensor
ranges faster than it was read, so a sample can be older than the call.

On Windows the driver reads the port with blocking calls, because the
asynchronous port adds about 30 ms to every reply. Medians on the same board
through MCP over stdio, release build, 2026-12-21:

| Operation | Asynchronous port | Blocking port | Official Python client |
| --- | --- | --- | --- |
| `status.device` | 45 ms | 4.4 ms | 5.2 ms |
| `i2c.read`, 3 bytes, with its mode check | 92 ms | 6.4 ms | 8.7 ms |
| `i2c.scan`, one run | 10.2 s | 0.27 s | 0.51 s |

Status and read are 50 runs for the asynchronous port and 100 for the others.
Linux and macOS keep the asynchronous port and were not measured.

The [official Rust bindings](https://github.com/DangerousPrototypes/BusPirate-BPIO2-flatbuffer-interface/tree/eb898441a4ed2dd5019e511f2a374ff555f30309/rust/bpio2)
are pinned by Git revision (0.2.1, Apache-2.0). They provide generated tables.
The adapter uses the FlatBuffers verifier and the cobs crate for framing.
No code generator, plugin or interpreter is required.

### NanoVNA V2 binary protocol

`protocol = "nanovna_v2"` is for analyzers of the NanoVNA V2 (S-A-A-2) family, the LiteVNA included.
Connect with `nanovna2:///dev/ttyACM0`. Templates use the adapter's dialect:

| Template | Meaning |
|---|---|
| `MODEL?` | `V2 rev <n>` for the known device variant, otherwise `variant <v> rev <n>` |
| `FW?` | firmware version, `major.minor` |
| `REG? <address> [u8\|u16\|u32\|u64]` | read a register (`u8` unless given); addresses may be hex (`0xF2`) |
| `REG <address> [u8\|u16\|u32\|u64] <value>` | write a register |
| `SWEEP? {start} {stop} {points}` | one sweep; a line `frequency s11re s11im s21re s21im` per point |

The sweep sets start, step and point count, clears the device's FIFO, reads the records in batches of
at most 255, orders them by the point index each record carries, divides the received waves by the
reference wave, and hands the screen back to the device. Declare `calibrated = false` in
`[capability.sweep]`: these devices do not apply their stored calibration to USB data.

### Ubertooth

`protocol = "ubertooth"` is for the Ubertooth One (and Zero). Connect with `ubertooth://`. Templates use
the adapter's dialect:

| Template | Meaning |
|---|---|
| `BOARD?`, `FW?`, `COMPILE?`, `API?`, `SERIAL?`, `PARTNUM?` | what the device is and runs |
| `CHANnel?` / `CHANnel {mhz}` | centre frequency in megahertz, 2268 to 2794 |
| `MODulation?` / `MODulation {mode}` | `BT_BASIC_RATE`, `BT_LOW_ENERGY`, `80211_FHSS`, `NONE` |
| `LED:USR?`, `LED:RX?`, `LED:TX?` / `LED:USR {state}` … | the lights |
| `HGM?` / `HGM {state}` | receive high-gain mode |
| `SQUELCH?` / `SQUELCH {level}` | squelch threshold, -128 to 127 |
| `PAEN?`, `PALEVEL?`, `V18?` | amplifier enable, amplifier level, 1.8 V rail: read only |
| `PING?`, `STOP` | check the device answers; return the radio to idle |
| `SPECAN? {start} {stop} {passes}` | scan between two frequencies in hertz; a line `frequency peak_dbm average_dbm` per megahertz |

There is no template for anything that transmits, rewrites radio registers, resets the device or touches
its firmware, and a message outside this table is answered with an error without anything being sent.
`STOP`, and with it every scan, resets the channel to 2441 MHz and switches the lights and high-gain
mode off: that is the firmware's idle routine, not the adapter's choice.

### Serial shells

`protocol = "shell"`, plus how the shell talks. Connect with `shell:///dev/ttyACM0`.

```toml
[shell]
prompt       = "ch> "    # printed when the device is ready
terminator   = "\r"      # ends a command line (the default)
echo         = true      # the device repeats the command line
error_suffix = "?"       # a one-line answer ending like this means "unknown command"
```

`get = "version?"` sends `version` and returns its output; lines are joined with newlines. `set` and
`action` templates are sent as they are, and anything the device prints in answer is taken as the reason
it failed, so only use them for commands that are silent on success.

### Frequency sweeps

A network analyzer declares one query that runs a sweep and prints, per point, the frequency and a real
and imaginary part for each parameter:

```toml
[capability.sweep]
query          = "scan? {start} {stop} {points} 7"
decoder        = "frequency_pairs"
parameters     = ["S11", "S21"]
min_frequency  = 50e3
max_frequency  = 2.7e9
max_points     = 101
default_points = 101
```

### Spectrum scans

A spectrum analyzer, or a receiver that can step through a band, declares one query that scans and
prints, per frequency bin, the frequency and one level in dBm for each trace:

```toml
[capability.spectrum]
query          = "SPECAN? {start} {stop} {passes}"
decoder        = "frequency_levels"
traces         = ["peak", "average"]
min_frequency  = 2.4e9
max_frequency  = 2.483e9
resolution     = 1e6        # width of one bin, in hertz
default_passes = 10
max_passes     = 200
calibrated     = false      # levels are indications, not measured power
```

The `spectrum` tool saves the bins as CSV and summarizes them. The first trace is the one peaks are
searched in. With `calibrated = false` every result carries a caution for the model.

### When none of this fits: a bridge plugin

If the instrument needs a vendor library, a binary protocol or anything with real logic, write a small
program in any language that reads SCPI-style lines on standard input and answers on standard output. It
must answer `*IDN?` and `SYSTem:ERRor?` (with `0,"No error"` when there is nothing to report), reply to
queries with one line, and stay silent for commands. The operator names it in the config file:

```toml
[[plugin]]
name    = "oven"
command = ["python3", "/opt/bridges/oven.py"]
```

`connect("plugin://oven")` starts it. Write an ordinary SCPI descriptor matching the identity your bridge
reports and load it with `--drivers`; without one, the generic driver attaches and only `raw` is useful.
What the bridge prints on standard error goes to the server's log.
