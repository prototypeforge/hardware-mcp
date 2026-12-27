# RTL-SDR receivers

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `realtek.rtlsdr_r820t` | RTL-SDR sticks (RTL2832U with R820T / R820T2) | **untested**, simulator only | receive only: spectrum 24 to 1766 MHz and signal level, **uncalibrated**; frequency, gain, sample rate, correction, short I/Q captures |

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

`sim://rtlsdr` works out its tuning from the registers written, so the
arithmetic of tuner and converter is tested. No real stick has been used yet.
