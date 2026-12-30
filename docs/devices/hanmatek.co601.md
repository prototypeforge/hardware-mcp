# HANMATEK CO601

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `hanmatek.co601` | HANMATEK CO601 clamp meter and oscilloscope, over Bluetooth Low Energy, on Windows and Linux | **verified** on one meter: every command, with current and voltage at zero. The other functions were not measured | readings of every function, and its Select, Range and Hold keys. Nothing from the oscilloscope |

Switch the meter's Bluetooth on by holding its MENU/BLE key, and close the app on the phone: it takes one
connection at a time. `hanmatek-co601://` connects to the only one in range and
`hanmatek-co601://A1:B2:C3:D4:E5:F6` to one of several; when more than one is heard, the error lists them. Pairing
is not needed. `discover` does not list it. Connecting takes 3 to 9 seconds.

On Windows nothing has to be installed. On Linux it needs BlueZ, which most distributions have, with the service
`bluetooth` running and Bluetooth switched on (`bluetoothctl power on`); it needs no special rights. On macOS the
address is refused with that explanation. `sim://hanmatek-co601` works everywhere.

## Measuring

The meter measures one thing at a time, and `measure` answers only for what it is set to; otherwise it says what
that is. `status.all` gives everything it shows, with the second display where there is one, such as the duty cycle
next to a frequency.

`function.select` presses Select until the wanted function is there. Select stays within a group, such as DC and AC
current. Only the Tab key on the meter changes the group, and it cannot be pressed over Bluetooth.

After a change of function or range the meter sent wrong values for up to 1.4 s, zero among them. A reading
therefore waits until function and range have been the same for 2 s. Without a change it takes about 0.2 s. A
range that keeps changing for 8 s makes `measure` fail; `status.all` then says `"settled": false`.

- **Hold** freezes the display, so `measure` refuses while it is on. Switching it on waits for a settled reading first.
- **Relative** mode shows a difference to a reference, so `measure` refuses there too; `status.all` shows both.
- **Overload** is reported as such, without a value.
- With nothing in the clamp the tested meter showed -0.6 A of DC current. Zero it on the meter before measuring.

## Not covered

- The oscilloscope. In that mode the meter sends no readings, no waveform and takes no keys.
- Starting the relative, max/min and inrush modes, which only the meter's own keys do.
- Renaming the meter.
- The OWON CMS061 and UNI-T UT217A, which are said to be the same meter. One that gives the same series number is
  opened; none was tried.

What the messages mean is known from the notes of [AmpBeam](https://github.com/ChristianMayer/AmpBeam) and
[dmm-tools](https://github.com/antoinecellerier/dmm-tools). No code was taken from them.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-26 | CO601, firmware 1.1.1 | Windows 11 | every command; DC and AC current with an empty clamp, DC and AC voltage with open probes; the changes between them; ranges of DC current by hand and back to automatic; hold; reconnecting; ten minutes without a break. Resistance (overload) and capacitance were seen in `status.all` | a real current or voltage, so no reading was compared with a known value; measuring resistance and capacitance; continuity, diode, frequency, duty cycle and NCV; relative and max/min; the oscilloscope mode; several meters at once | [current](../../drivers/hanmatek/sessions/co601-1.1.1-current.session), [voltage](../../drivers/hanmatek/sessions/co601-1.1.1-voltage.session) |
| 2026-12-27 | CO601, firmware 1.1.1 | Ubuntu 24.04 in WSL 2, BlueZ 5.72 | every command: DC voltage with open probes, once around the voltage group with Select, ranges by hand and back to automatic, hold, reconnecting | what the row above names, and current; a Linux computer without WSL | [session](../../drivers/hanmatek/sessions/co601-1.1.1-linux.session) |
