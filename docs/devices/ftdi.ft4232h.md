# FTDI FT4232H

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `ftdi.ft4232h` | FTDI FT4232H, one channel at a time (Windows only) | **partly verified** on one board (Windows x64): connect, pin levels, internal loopback, all pins inputs | I2C, SPI modes 0 and 2, JTAG, UART and single pins |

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
transcript is [`ft4232h-a-self-test.session`](../../drivers/ftdi/sessions/ft4232h-a-self-test.session).
No pin was driven by a command. I2C, SPI, JTAG, the UART and pin outputs are
tested on `sim://ft4232h` only, which has an I2C memory at 0x50, a JTAG device
and loopbacks on its pins.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-22 | FT4232HL_TTL V1.2 | Windows x64 | connect, pin levels, internal loopback, all pins inputs | I2C, SPI, JTAG, UART, driven pins | [recording](../../drivers/ftdi/sessions/ft4232h-a-self-test.session) |
