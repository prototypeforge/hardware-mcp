# Robotell USB-CAN

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `robotell.usb_can` | Robotell USB-CAN adapter | **partly verified** on one adapter (Windows x64): connect, settings, filters | send and receive CAN frames, bit rate, fourteen filters, retransmission and recovery |

`robotell://COM20` opens the USB serial port of a Robotell USB-CAN adapter, or of
one that works with its programs EmbededDebug and EmbededConfig. SLCAN adapters
speak another protocol. The packets are those the
[python-can](https://github.com/hardbyte/python-can) project and the published
[firmware](https://github.com/sanjuruk/usb2can-stm32-mdk-firmware) of a
compatible adapter describe. Connecting reads the serial number, which shows
that it is such an adapter, and sends nothing to the bus. The USB id is that of
a common serial chip, so discovery does not suggest the address.

**On the bus.** The adapter is an active member from power-up and has no
listen-only mode: at a wrong bit rate it disturbs a bus in use. Set the rate
before joining one. It does not tell whether a frame was acknowledged.

**Receiving.** Frames are kept from connecting on, up to 10000, with the time they
reached the computer, and `can.receive` hands them out in order. The serial port
carries about 500 full frames a second.

**Settings** are kept in the adapter's flash. One that is so already is not
written again; a changed one is read back. `filter.all` restores the two filters
that let everything through.

One adapter with a CP2102 passed on Windows through MCP: connect, settings,
filters, one setting changed and put back, and connecting again at once; the
transcript is [`usb-can-settings.session`](../../drivers/robotell/sessions/usb-can-settings.session),
with COM1 and a made-up serial number. Its bus was silent and nothing was sent,
so frames in both directions are tested on `sim://robotell` only.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-22 | adapter with a CP2102 | Windows x64 | connect, settings, reading filters | sending and receiving frames, recovery, changing filters | [recording](../../drivers/robotell/sessions/usb-can-settings.session) |
