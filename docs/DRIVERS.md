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
  `bool` (sent as `ON` / `OFF`), `enum` (with `values`), `string`, `channel`,
  `bytes` (given in hex, `"0A FF"`, sent as `0AFF`; `min` / `max` bound how many).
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
because SPI, UART, 1-Wire and the LED modes are not mapped yet.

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

#### Supply, pins and I2C

The commands cover what the board can do, not one target: any I2C device can be
driven with `i2c.write`, `i2c.transfer` and `i2c.receive`. The `ranging` commands
are a ready-made example for one sensor. All of these are classed `actuate` and
run only with `--allow-actuate` (or `--allow-actuate=confirm`). Without it they are
refused before anything is sent.

| Command | Sends |
| --- | --- |
| `power.set` | Supply on at 0.8 to 5 V with a limit of 1 to 500 mA |
| `power.enable` | Supply on at 3.3 V, 50 mA limit |
| `power.off` | Supply off |
| `pins.output` | One IO pin as an output, high or low. The level is set before the direction |
| `pins.input` | One IO pin as an input |
| `pullups.set` | On-board pull-ups on or off |
| `i2c.begin` | I2C mode, 10 to 1000 kHz, clock stretching off |
| `i2c.scan` | START, address byte, STOP for each 7-bit address 0x08 to 0x77 |
| `i2c.read` | START, address, one register index, repeated START, 1 to 512 bytes, STOP |
| `i2c.write` | START, address, 1 to 511 bytes, STOP |
| `i2c.transfer` | START, address, 1 to 511 bytes, repeated START, 1 to 512 bytes, STOP |
| `i2c.receive` | START, read address, 1 to 512 bytes, STOP |
| `ranging.start` | The fixed VL53L0X start-up sequence to 0x29, then continuous ranging |
| `ranging.distance` | Waits for a sample, reads it and clears the sensor's interrupt |
| `ranging.stop` | Stops continuous ranging |
| `system.safe_state` | HiZ mode, every pin an input, supply off, pull-ups off |

Every command has run on hardware, but not every value: a load on the supply, and
transfers of more than 12 bytes that a device answers, have run on the simulator only.

| Value to read | Returns | On the virtual bench |
| --- | --- | --- |
| `measure` `voltage_dc`, `current_dc` | Voltage at VOUT and the current drawn from it | Supply voltage, Supply current |
| `power.enabled` | Whether the supply is on | Supply on |
| `pins.io0_voltage` to `pins.io7_voltage` | Voltage on one IO pin | IO0 voltage to IO7 voltage |

These are plain status reads: they put nothing on the bus and work without
`--allow-actuate`.

**Check the target's rating before `power.set`.** The supply also sets the logic
level of the IO pins. An operator can narrow the range with a policy limit on
`power.set`.

**Disconnecting returns the board to its safe state** if the session changed
anything, and so does a server that exits normally. A session that only read
leaves the board alone. If the board cannot be reached, `disconnect` reports that
the supply may still be on. Killing the server, or losing the USB link while the
board keeps its power, does not switch it off: reconnect and run
`system.safe_state`, or unplug the board.

In I2C mode IO0 and IO1 belong to the bus and the pin commands refuse them.
`i2c.begin` is refused while either is an output.

SDA is IO0 and SCL is IO1, fixed by the firmware. Scans and transfers check
that the board is in I2C mode first, and that SDA and SCL are high. A line that
stays low, for example because the target is unpowered or unplugged, looks like an
acknowledgement from every address and like zeros in every read; the command is
refused with the voltages of both lines instead, before any bus traffic. Firmware `2deb6a4` reports a NACK, a timeout and a
bus fault with the same error and returns without a STOP, so the adapter sends a
STOP after every failed transfer. A read of a missing device is reported as an
instrument error and the link stays open. A malformed reply, or one with the
wrong number of bytes, still drops the link.

The ranging commands write only to address 0x29, and `ranging.start` first checks
that the ID there is a VL53L0X's. Their register values follow
ST's VL53L0X API (data init, static init, default tuning and reference
calibration) as documented by Pololu's `vl53l0x-arduino` port; the measurement
timing budget stays at the sensor's default. `ranging.distance` returns
`distance_mm`, the `range_status` (11 means valid) and `valid`.

The adapter builds each ConfigurationRequest and DataRequest itself, and tests
decode the frames. Caller bytes go only into the data of an I2C transfer, after a
checked address from 0x08 to 0x77. Other modes, an unlimited supply current, LEDs,
reset, bootloader and self-test cannot be requested.
`sim://bp5` has a VL53L0X at 0x29 (model ID 0xEE at
register 0xC0) that answers only while the supply is on and reports 123 mm while ranging.

```text
connect            {"address":"sim://bp5","alias":"bp"}
invoke i2c.begin   {"speed":100}
invoke power.enable
invoke i2c.scan                                  -> [41]
invoke i2c.read    {"address":41,"register":192,"count":3}  -> hex "EEAA10"
invoke i2c.transfer {"address":41,"write":"C0","count":1}      -> hex "EE"
invoke ranging.start
invoke ranging.distance                          -> {"distance_mm":123,"range_status":11,"valid":true}
invoke ranging.stop
invoke system.safe_state
```

A contributor ran these commands on 2026-12-21 on the same REV10 board, firmware
`2deb6a4`, Windows x64, over stdio, with a CJVL53L0XV2 module powered from VOUT.
The module has its own pull-ups. The last rows are from the same board with nothing
connected.

| Physical test | Result | Evidence |
| --- | --- | --- |
| Supply on | Set 3299 mV, reported 3378 mV and 2 mA, no error | [I2C session](../drivers/buspirate/sessions/bp5-rev10-2deb6a4-i2c-vl53l0x.session) |
| Scan at 100 kHz | Only 0x29 answered | same session |
| Identification registers | `EEAA10` in 10 of 10 reads | same session |
| Continuous ranging, one read per second | 10 of 10 samples valid, 68 to 100 mm | [Ranging session](../drivers/buspirate/sessions/bp5-rev10-2deb6a4-vl53l0x-ranging.session) |
| `system.safe_state` | HiZ, supply off after both runs | both sessions |
| `power.set` 3.3 V, 50 mA | Reported 3390 mV and 3 mA, no error | [General session](../drivers/buspirate/sessions/bp5-rev10-2deb6a4-general.session) |
| I2C at 400 kHz | Scan found 0x29; `i2c.read` and `i2c.transfer` returned `EEAA10` 10 of 10 times each; `i2c.receive` read the register selected by `i2c.write` | same session |
| `i2c.write`, 4 data bytes | Read back as written, then restored; a write to an absent address was refused and the bus kept working | same session |
| Ranging at 400 kHz | 5 of 5 samples valid | same session |
| `pins.output` on IO2, unconnected | High 3391 to 3393 mV, low 43 mV by the board's own ADC; 67 mV as an input | same session |
| `power.set` 1.8 V, 5 V and 3.3 V, no load | Reported 1853, 5124 and 3391 mV | [Bare board session](../drivers/buspirate/sessions/bp5-rev10-2deb6a4-bare-board.session) |
| `power.off` | Supply off, VOUT at 40 mV half a second later | same session |
| `pins.output` on IO0 to IO7, one at a time | High 3387 to 3398 mV, low 41 to 43 mV | same session |
| `pullups.set` | On: every pin 3346 to 3369 mV. Off: 40 to 78 mV | same session |
| I2C with nothing connected, pull-ups on | No address found at 100, 400 and 1000 kHz; writes of 2 and 511 bytes and reads were refused | same session |
| Disconnect with the supply on | HiZ, supply off, 49 mV on reconnecting | read in a separate session |
| Server exit with the supply on | HiZ, supply off, 41 mV on reconnecting | read in a separate session |

The sessions use COM1 as a placeholder. The distance was not compared with a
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

### Robotell USB-CAN

`robotell://COM20` opens the USB serial port of a Robotell USB-CAN adapter, or of
one that works with its programs EmbededDebug and EmbededConfig. SLCAN adapters
speak another protocol. The packets are those the
[python-can](https://github.com/hardbyte/python-can) project and the published
[firmware](https://github.com/sanjuruk/usb2can-stm32-mdk-firmware) of a
compatible adapter describe. Connecting reads the serial number, which shows
that it is such an adapter, and sends nothing to the bus. The USB id is that of
a common serial chip, so discovery does not suggest the address.

**On the bus.** The adapter is an active member from power-up and has no
listen-only mode: at a wrong bit rate it disturbs a bus in use. Set the rate
before joining one. It does not tell whether a frame was acknowledged.

**Receiving.** Frames are kept from connecting on, up to 10000, with the time they
reached the computer, and `can.receive` hands them out in order. The serial port
carries about 500 full frames a second.

**Settings** are kept in the adapter's flash. One that is so already is not
written again; a changed one is read back. `filter.all` restores the two filters
that let everything through.

One adapter with a CP2102 passed on Windows through MCP: connect, settings,
filters, one setting changed and put back, and connecting again at once; the
transcript is [`usb-can-settings.session`](../drivers/robotell/sessions/usb-can-settings.session),
with COM1 and a made-up serial number. Its bus was silent and nothing was sent,
so frames in both directions are tested on `sim://robotell` only.

### WCH CH9143

`ch9143://COM21` opens the USB serial port of a CH9143 bridge, such as WeAct
Studio's board. What is sent comes out of its UART and over Bluetooth Low
Energy, and what comes in from either is received. `?baud=` sets the speed,
115200 without it. Nothing identifies the chip, and connecting sends nothing.

**AT commands.** With its AT pin low, switch A of the WeAct board, the chip takes
commands instead of data; they are in the
[datasheet](https://github.com/WeActStudio/WeActStudio.CH9143_BLE2USB2UART/tree/master/Doc).
The adapter cannot see the switch: `at.test` sends the chip's test and tells
from the answer. AT commands are refused until it gives on, data after that, so
neither goes where the other belongs. With the switch off the test itself goes
out as data.

One board was tried on Windows with its switch off: discovery, connect, reading
with nothing connected, `at.test` giving off, the refusal of AT commands, and
connecting again at once. Data over the UART or Bluetooth and the AT commands are
tested on `sim://ch9143` only; whether the chip takes AT commands from USB, or
only from its UART, is not in the datasheet.

### FX2LP logic analyzers

`fx2logic://` opens the small 8-channel, 24 MHz logic analyzers built around a
Cypress FX2LP (CY7C68013A). Most have the USB ID 0925 3881 of the original Saleae
Logic, which has the same chip; Saleae's current software and API do not work with
them. Bare FX2LP boards (04B4 8613) work too, with port B as the inputs.

**Access.** On Windows the analyzer needs the WinUSB driver, which
[Zadig](https://zadig.akeo.ie) installs for USB ID 0925 3881. The one PulseView's
instructions install is the same; another program must not have the analyzer open.
On Linux the user needs access to the USB device. It needs a high-speed port.

**The program in the chip.** The chip comes up without a program. On connecting, one
of about 300 bytes is written into its RAM and read back. It was written for this
project from Cypress' EZ-USB Technical Reference Manual; it is not the
firmware of the sigrok project. The EEPROM is not touched: unplugging the analyzer
brings it back as it was. No pin is ever driven.

**Capturing.** Samples are not stored in the analyzer but sent as they are taken, so
the length of a capture is limited by memory here (67 million samples). When the
computer does not keep up, the analyzer stops instead of leaving a gap, and the
capture is refused. Triggers are looked for on the computer. There is no way to
record in the background: one capture takes up to 60 s after its trigger.

**Decoding** happens here too: I2C with 7-bit addresses, SPI most significant bit
first, and serial data with one stop bit.

`sim://fx2logic` runs the same program on a small simulated 8051 and samples a 1 kHz
signal, a serial line, an I2C write and an SPI transfer. No real analyzer has been
used yet.

### TI CC Debugger

`ccdebugger://` opens the debugger for TI's 8051 radio chips. The debug commands
are those of TI's Debug Interface Specification (SWRA124). TI does not document
how they travel over USB; those facts come from the
[cc-tool](https://github.com/dashesy/cc-tool) project, no code does.

**Access.** On Windows the debugger needs the WinUSB driver, which
[Zadig](https://zadig.akeo.ie) installs for "CC Debugger", USB ID 0451 16A2. It
takes the place of TI's driver, so SmartRF Studio and SmartRF Flash Programmer
do not find the debugger until that is undone in the Device Manager. On Linux
the user needs access to the USB device.

**The chip.** Connecting to the debugger leaves the chip alone.
`target.connect` resets and halts it; disconnecting resets it and lets it run.
Memory is read by having the halted chip run single instructions, which put its
registers back afterwards.

**Flash** (CC253x and CC254x). `flash.write` first reads the place and refuses,
with nothing written, if it is not erased; then it writes through the chip's DMA
and reads the result back. `flash.erase_page` checks that the page is blank.
Both, like `memory.write` and `flash.erase_chip`, are `actuate`: they change the
target, not the debugger, but nothing brings an erased program back. A locked
chip only takes `flash.erase_chip`, which erases the program with the lock.

The simulator runs the debug commands on a small 8051 with a flash controller.
No real debugger has been used yet.

### RTL-SDR receivers

`rtlsdr://` opens a DVB-T stick with an RTL2832U and an R820T or R820T2 tuner,
as a receiver for 24 to 1766 MHz. Written from the tuner's register description
and what the Osmocom rtl-sdr project documented; no code is taken from it.

**Access.** The program opens interface 0 of the stick. On Windows that needs
the WinUSB driver with a device interface GUID, which
[Zadig](https://zadig.akeo.ie) installs: Options, List All Devices, choose
"Bulk-In, Interface (Interface 0)", WinUSB, Install Driver. The entry "WinUsb
Device" of the Device Manager sets no such GUID and is not enough. Television
software no longer sees the stick then. On Linux the user needs access to the
device, as with the udev rule of the rtl-sdr package.

**Spectrum.** A scan steps through the range 2 MHz at a time, at 2.56 MS/s, and
adds up a 256-point transform into steps of 10 kHz (up to 20 MHz wide), 100 kHz
(up to 200 MHz) or 1 MHz. One pass is 3.2 ms per hop. The converter's own offset
is measured first and taken off, so a carrier in the middle of a hop keeps its
level.

**Levels** are dB of the converter's full scale, not dBm. The gain is fixed at
about 30 dB after connecting; levels at different gains do not compare.

The simulator works out its tuning from the registers written, so the
arithmetic of tuner and converter is tested. No real stick has been used yet.

### FTDI FT4232H

`ft4232h://A` to `ft4232h://D` open one channel of the chip, and
`ft4232h://A?serial=...` picks one of several chips. It is a bridge, not an
instrument: the driver carries any bytes over I2C, SPI, JTAG or a UART and
drives single pins, and the caller supplies what the target needs.

| Pin | I2C | SPI | JTAG | UART |
|---|---|---|---|---|
| 0 | SCL | SCK | TCK | TXD |
| 1 | SDA, joined to 2 | MOSI | TDI | RXD |
| 2 | SDA, joined to 1 | MISO | TDO | RTS# |
| 3 | free | CS | TMS | CTS# |
| 4 to 7 | free | free | free | DTR#, DSR#, DCD#, RI# |

I2C, SPI and JTAG use the chip's MPSSE (FTDI AN_108), which only channels A and B
have. Free pins can be driven beside a bus. Windows only so far: the adapter
loads `ftd2xx.dll`, which FTDI's driver installs, from the system directory. A
channel and its COM port cannot be open at once; the other three stay usable
through `serial://`.

Connecting changes nothing. The chip's UART drives pins 0, 2 and 4 high from
power-up until a mode is chosen, and again after disconnecting;
`system.safe_state` makes all eight inputs while connected.

Before each I2C transfer both lines must be high, and after the START pin 2 must
follow pin 1; otherwise the error names what is wrong with the wiring. A write
ends at the first byte that is not acknowledged. SCL is driven, so clock
stretching and other masters are not supported. The MPSSE has no SPI modes 1 and 3.

One board (FT4232HL_TTL V1.2, no serial number) passed on all four channels
through MCP: connect, pin levels, all pins inputs, refusals and immediate
reconnect, and on A and B 256 bytes through the internal loopback; the
transcript is [`ft4232h-a-self-test.session`](../drivers/ftdi/sessions/ft4232h-a-self-test.session).
No pin was driven by a command. I2C, SPI, JTAG, the UART and pin outputs are
tested on `sim://ft4232h` only, which has an I2C memory at 0x50, a JTAG device
and loopbacks on its pins.

### WeAct Studio Power Monitor Mini V1

`weact://COM15` opens the meter's USB serial port; its speed does not matter.
The protocol is WeAct's own, in the user manual and Python library of
[WeActStudio.PowerMonitorV1](https://github.com/WeActStudio/WeActStudio.PowerMonitorV1):
a query is one command byte with 0x80 set, then 0x0A; the answer is that byte,
the data (fixed length, or a length byte first) and 0x0A, little-endian. Writes
are not answered, so clearing the counters is read back until they show zero,
and a PD request until the meter shows the step. A PD request is refused unless
the input is PD, before anything is sent.

The meter refreshes every 50 ms (100 ms before firmware V1.0.2.0); one query
took about 32 ms through MCP. Firmware V1.0.0.1 answers no PD query and not the
INA226 configuration: the façade waits 300 ms for those, then queues an error
that says so and keeps the link. Rebooting, update mode, factory reset and the
calibration writes are not mapped.

One meter (V1.0.0.1, fed 5.15 V DC, nothing drawn) passed every read through
MCP, counter.reset, the refusal of a PD request on its DC input and the report
of the missing PD queries; the transcript is
[`power-monitor-mini-v1.0.0.1-dc.session`](../drivers/weact/sessions/power-monitor-mini-v1.0.0.1-dc.session),
with COM1 and a made-up serial number. The PD steps and requests are tested on
`sim://weact` only, which offers 5 to 20 V at 3 A and draws 0.5 A.

### Saleae logic analyzers

| Model | Supported | Through |
| --- | --- | --- |
| Logic 8, Logic Pro 8, Logic Pro 16 | yes (`saleae.logic`) | the Logic 2 app or the headless server |
| Logic MSO | yes (`saleae.mso`) | the headless server only |
| the original Logic, Logic 4, the original Logic 16 | no | Saleae's API marks them as not supported |

Saleae publishes no USB protocol, but its software has an
[automation API](https://docs.saleae.com/): a gRPC server on
`127.0.0.1:10430`. The adapter is a client of it, so Saleae's software must run
on the same computer, as the same user:

- **Logic 2 app**: switch on the automation server in its preferences.
- **Headless server**: part of Saleae's Python package `logic2-automation`.

Then connect to `saleae://`, or `saleae://<device-id>` when several analyzers are
connected. `?port=10500` selects another port; since anything could listen there,
that needs `--allow-connect 127.0.0.1`. hardware-mcp contains none of Saleae's
software and does not start it. Its licence allows use with Saleae's own devices only.

1. **Choose channels and rates**: `channels.digital` (`"0-3,6"`), `channels.analog`,
   `rate.digital`, `rate.analog`, `threshold`. Channels count from 0, as printed
   on the device. Which rates work depends on model and channels; Logic 2 checks
   them when the capture starts, and its explanation is passed on.
2. **Capture**: `capture.timed`, `capture.on_edge`, `capture.on_pulse`,
   `capture.on_level` (MSO), or `capture.start` and `capture.stop`. One command
   waits up to 60 s. One capture is kept; it is closed, unsaved, when the next one
   is made and on disconnect.
3. **Read it**: `edges.stats`, `edges.list`, `wave.stats`, `wave.data`,
   `decode.i2c`, `decode.spi`, `decode.serial`. At most 2000 items per answer;
   `from` pages through the rest.

The measurements `frequency`, `duty_cycle` and `voltage_dc` are for the virtual
bench: each makes a short capture (`measure.window`, 100 ms) of one channel
(`measure.channel`) and closes it, leaving the kept capture alone.

Logic 2 hands data over as files. They go into a directory in the system's
temporary folder that only this user can enter, and are deleted once read. A
channel may have up to 10 million transitions or 20 million samples.

On the Logic MSO, digital channel `4 × port + n` is input `n` of the probe on
instrument port `port`. Not mapped: saving `.sal` files, high-level analyzers
(Saleae extensions), linked trigger channels, analog pulse triggers, and digital
signals derived from scope channels.

The messages follow `saleae.proto` 1.4.0 and the files Saleae's descriptions of
binary format versions 0 and 1. `sim://logic8`, `sim://logicpro8`,
`sim://logicpro16` and `sim://logicmso` simulate the server: 1 to 8 kHz on
digital channels 0 to 7, and a 50 Hz sine around 1.65 V on the analog ones.

### FNIRSI FNB58

`fnb58://` opens the HID interface of the only FNB58 plugged in, and
`fnb58://<usb-serial>` one of several; discovery lists each with its serial
number. On Windows the interface belongs to the HID class driver, so nothing is
installed; on Linux it is a `/dev/hidraw*` node, which needs read and write
permission (a udev rule for 2e3c:5558). The meter's serial port and small disk
are not used.

The protocol is baryluk's description in
[fnirsi-usb-power-data-logger](https://github.com/baryluk/fnirsi-usb-power-data-logger):
64-byte reports starting `AA`, ending in a CRC-8 (polynomial 0x39, initial value
0x42). After `AA 81` and `AA 82` twice, the meter sends four samples every 40 ms,
and keeps doing so while the host sends `AA 83`. The adapter sends it every
second; on one meter the readings stopped about 1.5 s after the last one. A
sample holds the voltage and current in 10 µV and 10 µA, D+ and D− in mV, and
the temperature in 0.1 °C. A report with a wrong checksum is skipped and
counted.

A background task reads every report, so nothing is lost between queries. The
measurements are the mean of the latest report's four samples. The meter sends
no energy or charge over USB: the adapter adds them up, 10 ms per sample, from
connecting or `counter.reset`. `trace.recent` gives up to the last 1000 samples
(10 s). A reading older than 1.5 s is a timeout, and a broken link says to
reconnect.

Nothing that changes the meter's settings or triggers a fast-charge protocol is
known over USB. One reverse-engineered client guesses at report types 85 and 86
for triggering; they are not sent here, because a trigger raises the voltage on
whatever is plugged in.

`sim://fnb58` draws 0.25 A at 5.08 V, the current 10 mA up and down once a
second, and stops sending 1.5 s after the last `AA 83`, like the real one.

### FNIRSI DPS-150

`dps150://COM12` opens the supply's USB serial port. The adapter speaks its binary
protocol (frames `F1 START CMD LEN DATA CHK`, numbers as little-endian `f32`) and
offers a text façade: `MODEL?`, `STATUS?`, `MEAS:VOLT?`, `VOLT <v>`, `OUTP ON`,
`OVP <v>` and so on; the full list is in `hwmcp_protocol::dps150`. Raw commands are
refused. Connecting opens a session on the supply and disconnecting closes it; the
output is left as it is.

The supply answers queries but not writes. After every write the adapter reads the
full status every 50 ms, for up to a second, until two reads in a row show the new
value, and sends the write once more if half a second brings nothing. Two reads,
because during a large change of the output voltage the supply reported its output
off for one read while it stayed on; an off command sent at that moment was lost. A value it
did not take, such as a voltage above what the input allows, is an instrument
error that quotes what the supply reports instead. The readings it sends by itself
while a session is open, about every 0.6 s, are read past.

The protocol is not published by FNIRSI. Two independent descriptions,
[cho45/fnirsi-dps-150](https://github.com/cho45/fnirsi-dps-150) and
[philipp-iot/fnirsi_protocol](https://philipp-iot.github.io/fnirsi_protocol/), agree on
the framing, the queries and the output and setpoint writes; they disagree on what
some fields mean. One supply (versions V1.0 and V1.2) settled the fields the driver
uses: the temperature is at offset 24 of the full status, and offset 107 is 1 while
the output is on. The protection-level writes are from cho45 only.

On that supply, with nothing connected, the output settled about 0.7 s after it
was switched or its setpoint changed, so `output.enabled` and `output.voltage`
wait 0.8 s. Stepping down from 20 V to 3.3 V, it dipped to 2.5 V on the way. A
setpoint of 21 V with a 20.1 V input was kept, and the output stopped at 19.95 V.
Every command of the driver was run through MCP over stdio on it and every setting
was put back afterwards; the transcript is
[`dps150-v1.2-no-load.session`](../drivers/fnirsi/sessions/dps150-v1.2-no-load.session),
with COM1 as a placeholder.

`sim://dps150` takes what it is sent, keeps its output 0.15 V below its 20 V
input, changes the output at once, and sends a reading of its own before each
answer.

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
