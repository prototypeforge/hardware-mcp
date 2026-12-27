# Bus Pirate 5

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `buspirate.5` | Bus Pirate 5 REV10, firmware `2deb6a4` | **partly verified** on a REV10 board (Windows x64) | BPIO2 2.0 device, protocol, pins and power status; supply from 1.8 to 5 V without a load, all IO pins, pull-ups, I2C scan and transfers up to 400 kHz, VL53L0X ranging |

A contributor tested all four read-only commands on 2026-12-20 using one
USB-only Bus Pirate 5 REV10 on Windows x64, firmware `2deb6a4`, BPIO2 2.0.
The board stayed in HiZ with the PSU and pull-ups off. The descriptor says
`coverage = "partial"` because SPI, UART, 1-Wire and the LED modes are not mapped yet.

| Physical test | Result | Evidence |
| --- | --- | --- |
| MCP over stdio | 11 consecutive `status.device` calls and one after reconnect passed | [Two replayable sessions](../../drivers/buspirate/sessions/) with COM1 as a placeholder |
| MCP over HTTP | All five calls passed in order: `status.device`, `status.protocol`, `status.pins`, `status.power`, `status.device` | [Sanitized HTTP results](../../drivers/buspirate/evidence/bp5-rev10-2deb6a4-http.jsonl) |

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
Run `cargo test --workspace --locked bp5` and `cargo test -p hwmcp-devices --locked buspirate5`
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

## Supply, pins and I2C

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
| Supply on | Set 3299 mV, reported 3378 mV and 2 mA, no error | [I2C session](../../drivers/buspirate/sessions/bp5-rev10-2deb6a4-i2c-vl53l0x.session) |
| Scan at 100 kHz | Only 0x29 answered | same session |
| Identification registers | `EEAA10` in 10 of 10 reads | same session |
| Continuous ranging, one read per second | 10 of 10 samples valid, 68 to 100 mm | [Ranging session](../../drivers/buspirate/sessions/bp5-rev10-2deb6a4-vl53l0x-ranging.session) |
| `system.safe_state` | HiZ, supply off after both runs | both sessions |
| `power.set` 3.3 V, 50 mA | Reported 3390 mV and 3 mA, no error | [General session](../../drivers/buspirate/sessions/bp5-rev10-2deb6a4-general.session) |
| I2C at 400 kHz | Scan found 0x29; `i2c.read` and `i2c.transfer` returned `EEAA10` 10 of 10 times each; `i2c.receive` read the register selected by `i2c.write` | same session |
| `i2c.write`, 4 data bytes | Read back as written, then restored; a write to an absent address was refused and the bus kept working | same session |
| Ranging at 400 kHz | 5 of 5 samples valid | same session |
| `pins.output` on IO2, unconnected | High 3391 to 3393 mV, low 43 mV by the board's own ADC; 67 mV as an input | same session |
| `power.set` 1.8 V, 5 V and 3.3 V, no load | Reported 1853, 5124 and 3391 mV | [Bare board session](../../drivers/buspirate/sessions/bp5-rev10-2deb6a4-bare-board.session) |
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

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-20 to 21 | Bus Pirate 5 REV10, firmware `2deb6a4` | Windows x64 | status, supply from 1.8 to 5 V, IO pins, pull-ups, I2C scan and transfers, VL53L0X ranging | a load on the supply; answers of more than 12 bytes; the single pin voltages and `power.enabled` are in no recording | [recordings](../../drivers/buspirate/sessions/) |
