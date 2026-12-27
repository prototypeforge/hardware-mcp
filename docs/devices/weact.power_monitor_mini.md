# WeAct Studio Power Monitor Mini V1

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `weact.power_monitor_mini` | WeAct Studio Power Monitor Mini V1 | **partly verified** on one meter (Windows x64), DC input | voltage, current, power and their peaks, charge and energy, uptime, input kind, shunt; USB-PD source steps and requests, on the simulator only |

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
[`power-monitor-mini-v1.0.0.1-dc.session`](../../drivers/weact/sessions/power-monitor-mini-v1.0.0.1-dc.session),
with COM1 and a made-up serial number. The PD steps and requests are tested on
`sim://weact` only, which offers 5 to 20 V at 3 A and draws 0.5 A.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-22 | firmware V1.0.0.1, 5.15 V DC, nothing drawn | Windows x64 | every read, `counter.reset`, refusal of PD requests on a DC input | USB-PD steps and requests, a current | [recording](../../drivers/weact/sessions/power-monitor-mini-v1.0.0.1-dc.session) |
