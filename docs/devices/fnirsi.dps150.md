# FNIRSI DPS-150

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `fnirsi.dps150` | FNIRSI DPS-150 USB-C power supply | **verified** on a DPS-150 (V1.0 / V1.2, Windows x64) without a load | setpoints, output, CV/CC mode, protection levels and trip state, input voltage, temperature, measurements; every setting is read back |

`dps150://COM12` opens the supply's USB serial port. The adapter speaks its binary
protocol (frames `F1 START CMD LEN DATA CHK`, numbers as little-endian `f32`) and
offers a text façade: `MODEL?`, `STATUS?`, `MEAS:VOLT?`, `VOLT <v>`, `OUTP ON`,
`OVP <v>` and so on; the full list is in `hwmcp_devices::dps150::facade`. Raw commands are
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
[`dps150-v1.2-no-load.session`](../../drivers/fnirsi/sessions/dps150-v1.2-no-load.session),
with COM1 as a placeholder.

Nothing was connected to the output, so these have not been tried: CC mode, a
protection that trips, and the measurements of power, charge and energy, which
stay near zero without a current. Linux has not been tried either.

`sim://dps150` takes what it is sent, keeps its output 0.15 V below its 20 V
input, changes the output at once, and sends a reading of its own before each
answer.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-21 | DPS-150, V1.0 / V1.2 | Windows x64 | every command, every setting read back | a load: CC mode, a protection that trips, power, charge and energy | [recording](../../drivers/fnirsi/sessions/dps150-v1.2-no-load.session) |
