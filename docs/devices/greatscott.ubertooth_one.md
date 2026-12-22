# Ubertooth One

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `greatscott.ubertooth_one` | Great Scott Gadgets Ubertooth One (USB) | untested on hardware | **receive only**: 2.4 GHz spectrum scan (1 MHz steps, **uncalibrated** levels), channel, modulation, squelch, high-gain mode, lights, firmware and board information. Nothing that transmits is mapped |

`protocol = "ubertooth"` is for the Ubertooth One (and Zero). Connect with
`ubertooth://`, or `ubertooth://<usb-serial>` to pick one of several; simulated as `sim://ubertooth`. Templates use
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
