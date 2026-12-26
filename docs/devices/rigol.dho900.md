# Rigol DHO900 oscilloscopes

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `rigol.dho900` | Rigol DHO914, DHO924, DHO914S, DHO924S | **partly verified** | the whole programming guide: channels, digital channels, timebase, all 17 trigger types, 34 measurements and statistics, cursors, math and FFT, decoding, search, recording, mask test, generator and Bode plot of the S models, waveform capture, screenshot |

Speaks SCPI, over the LAN (port 5555) or USB. What the driver was written from, what is known about the
connection and what it leaves out are in the `notes` of [its descriptor](../../drivers/rigol/dho900.toml).

## Using it

- Connect with `tcp://<address>:5555`. The instrument shows its address in the menu under Utility, IO.
- `capture` reads the 1000 points on the screen with 16 bits each. For a math trace, set `waveform.source` and
  `waveform.format` to `ascii` and read `waveform.data`.
- Many settings work only while their function is on: `navigate.*` needs `navigate.enabled`, `math.filter.*` a
  filter as `math.operator`, `bus.data` both `bus.display` and `bus.table`. Otherwise the instrument answers
  `-200` or `-222`.
- From 50 ms per division on the display rolls, and the instrument refuses the zoom, the mask test, recording and
  UltraAcquire. `timebase.mode` = `roll` changes the scale to that and leaves it there.
- A saved file goes to the instrument (`C:/name.png`) or to a USB stick (`D:/name.png`), not to the computer.

## What firmware 00.01.03 does differently

- The query `:CURSor:MANual:YDELta?` restarts the instrument's program when the cursors are off; it answers again
  after about ten seconds. With manual cursors it works. The driver leaves it out; do not send it as a raw command
  either. The program also restarted, or the USB connection was lost, a few times during quick series of settings
  around the XY display. It could not be repeated on purpose.
- The first reading of a measurement that is not on the screen can come back as an overload. Ask again.
- Names are taken literally, so quotes would become part of them. The driver sends names and paths without quotes.
- The measurement `VARiance` gives the standard deviation, so the driver calls it `voltage_deviation`.
- `bus.parallel.bit_order` takes positive and negative, not MSB and LSB as in the guide.
- `mask.y` does not follow the range in the guide, and `digital.threshold` reads back with a wrong power of ten.
- The instrument accepts `cursor.track.axis` = `x` and other channels for `timebase.xy_x`, `xy_y` and `xy_z`
  without an error, but keeps the old value.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-26 | DHO914, 00.01.03 | Windows 11, LAN | discovery is by address; every setting that can be read was read, and those of this model outside the network, AUX output and power-on group were written, read back and put back; run, stop, single, force; all 34 measurements asked for, of which eight have a value without a signal; statistics; recording, mask test, search and navigation; 16-bit capture, which agrees with the instrument's own average; screenshot; reset and restart | with a signal: only noise was measured, and autoscale answered `-200`; digital channels with the logic probe; decoded data; saving and loading files and setups; changing the network settings; AUX output; the generator and the Bode plot, which this model does not have | [recording](../../drivers/rigol/sessions/dho914-00.01.03-no-signal.session) |
| 2026-12-26 | DHO914, 00.01.03 | Linux (WSL 2), USB | discovery, and the same settings, actions, measurements, capture and screenshot as over the LAN, with the same results; going on after a query without an answer | as over the LAN; USB on Windows | none kept |
