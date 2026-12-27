# WCH CH9143

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `wch.ch9143` | WCH CH9143 USB / UART / BLE bridge (WeAct Studio board) | **partly verified** on one board (Windows x64), with its AT switch off | send and receive over the UART and Bluetooth; with its AT switch on, addresses, power, connection interval and UART settings |

`ch9143://COM21` opens the USB serial port of a CH9143 bridge, such as WeAct
Studio's board. What is sent comes out of its UART and over Bluetooth Low
Energy, and what comes in from either is received. `?baud=` sets the speed,
115200 without it. Nothing identifies the chip, and connecting sends nothing.

**AT commands.** With its AT pin low, switch A of the WeAct board, the chip takes
commands instead of data; they are in the
[datasheet](https://github.com/WeActStudio/WeActStudio.CH9143_BLE2USB2UART/tree/master/Doc).
The adapter cannot see the switch: `at.test` sends the chip's test and tells
from the answer. AT commands are refused until it gives on, data after that, so
neither goes where the other belongs. With the switch off the test itself goes
out as data.

One board was tried on Windows with its switch off: discovery, connect, reading
with nothing connected, `at.test` giving off, the refusal of AT commands, and
connecting again at once. Data over the UART or Bluetooth and the AT commands are
tested on `sim://ch9143` only; whether the chip takes AT commands from USB, or
only from its UART, is not in the datasheet.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-22 | WeAct Studio CH9143 board, AT switch off | Windows x64 | connect, reading with nothing connected, `at.test`, refusal of AT commands | data over the UART or Bluetooth, AT commands | [recording](../../drivers/wch/sessions/ch9143-switch-off.session) |
