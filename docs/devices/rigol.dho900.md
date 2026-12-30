# Rigol DHO900 oscilloscopes

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `rigol.dho900` | Rigol DHO914, DHO924 | **verified** on a DHO914 | the programming guide without the generator: channels, digital channels, timebase, all 17 trigger types, 34 measurements and statistics, cursors, math and FFT, decoding, search, recording, mask test, saving and loading, network settings, waveform capture, screenshot |

The DHO914S and DHO924S have a generator and a Bode plot. They are other products, this driver does not claim them,
and they need one of their own from someone who can test it.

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
- The voltmeter reads 0 for about two seconds after it is switched on.
- `navigate.frame.*` pages through the frames of UltraAcquire, not of `record.*`: set `acquire.type` to `ultra`,
  record with `acquisition.single`, then navigate.
- Switch `save.overwrite` on before `save.setup`. With it off, `setup.load` did not find the file afterwards.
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
- `cursor.track.axis` is set as asked, but reads back the other axis.
- `timebase.xy_x`, `xy_y` and `xy_z` kept their old value until `timebase.xy_enabled` was on and the channels displayed.
- The guide has `*SAV` and `*RCL` for 50 places in the instrument. The firmware refuses every place with `-108`, so
  the driver has only `save.setup` and `setup.load`, with files.
- Without the logic probe, names of digital channels are accepted but read back empty.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-26 | DHO914, 00.01.03 | Windows 11, LAN | every command except `lan.*` settings, which are in the next row: settings written, read back and put back; all actions; saving to and loading from the instrument; AUX output settings; reset and restart; 16-bit capture and screenshot | DHO924; the logic probe; decoding and triggering on real bus data; a USB stick; what comes out of AUX OUT | recordings of [settings 1](../../drivers/rigol/sessions/dho914-00.01.03-settings-1.session), [2](../../drivers/rigol/sessions/dho914-00.01.03-settings-2.session), [3](../../drivers/rigol/sessions/dho914-00.01.03-settings-3.session), [4](../../drivers/rigol/sessions/dho914-00.01.03-settings-4.session), [5](../../drivers/rigol/sessions/dho914-00.01.03-settings-5.session), [actions](../../drivers/rigol/sessions/dho914-00.01.03-actions.session), [setup, frames and AUX](../../drivers/rigol/sessions/dho914-00.01.03-setup-frames-aux.session), [various](../../drivers/rigol/sessions/dho914-00.01.03-various.session), [counter](../../drivers/rigol/sessions/dho914-00.01.03-counter.session), [saving](../../drivers/rigol/sessions/dho914-00.01.03-saving.session), [restart](../../drivers/rigol/sessions/dho914-00.01.03-restart.session) |
| 2026-12-26 | DHO914, 00.01.03 | Linux (WSL 2), USB | discovery; the network settings, applied and put back; most settings, all measurements, capture and screenshot, with the same results as over the LAN; going on after a query without an answer | USB on Windows | [recording](../../drivers/rigol/sessions/dho914-00.01.03-network-usb.session) of the network settings |
| 2026-12-26 | DHO914, 00.01.03 | Windows 11, LAN, channel 1 on the probe compensation output (1 kHz) | autoscale; all 34 measurements, with frequency, average and RMS agreeing with the captured samples; triggering, and not triggering, as the settings say, on edge, pulse, slope, timeout, runt, window, nth edge and pattern; counter, voltmeter, FFT with its list of peaks, sum of two channels, track cursors, delay and phase | other signals; the other trigger types; the accuracy of the values, for which there was no reference | recordings of [the measurements](../../drivers/rigol/sessions/dho914-00.01.03-measurements.session) and [the FFT](../../drivers/rigol/sessions/dho914-00.01.03-probe-signal.session) |
