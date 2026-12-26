# FX2LP logic analyzers

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `cypress.fx2_logic8` | 8-channel, 24 MHz USB logic analyzers with a Cypress FX2LP | **untested**, simulator only | timed, edge- and pulse-triggered captures; edges, frequency, duty cycle; I2C, SPI and serial decoding |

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
