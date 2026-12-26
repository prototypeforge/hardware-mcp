# Fichero D11s

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `fichero.d11s` | Fichero D11s Bluetooth label printer (AiYin D11s), 12 mm tape | untested on hardware | text and QR labels through `print_label`, status, battery, density, kind of labels, shutdown time, feed |

`fichero://COM7` opens the printer on the serial port that pairing it over Bluetooth gives. The adapter
speaks the printer's byte commands (`10 FF ..` for queries and settings, the ESC/POS raster command
`1D 76 30` for the image) and offers a text façade: `MODEL?`, `STATUS?`, `BATT?`, `DENS DARK`,
`PAPER GAP`, `SHUTDOWN 30`, `FEED`, `PRINT <hex>`; the full list is in
`hwmcp_devices::fichero::facade`. Raw commands are refused.

## Connecting

The printer is reached over classic Bluetooth, as a serial port. Pair it first, then use the port:

- **Windows:** pair it in Settings, then open "More Bluetooth settings", tab "COM Ports". Use the
  *outgoing* port: `fichero://COM7`.
- **Linux:** pair it with `bluetoothctl`, then `sudo rfcomm bind 0 AA:BB:CC:DD:EE:FF 1` gives
  `/dev/rfcomm0`: `fichero:///dev/rfcomm0`. Your user needs access to that port (group `dialout`).
- **macOS:** after pairing, a port named after the printer should appear under `/dev/cu.*`. Not tried.

`discover` does not find it: a Bluetooth serial port does not say what is behind it. Save it once with
`remember` under a name such as "labels", and it connects by that name from then on. On connecting, the
adapter asks for the model; a port where nothing answers like this printer is refused with a hint.

Its USB-C socket charges it. Whether it also carries data is not known here, and not used.

## Printing

`print_label` draws text, a QR code or both to 96 dots across (12 mm at 8 dots a millimetre) and 30 mm
long unless told otherwise (10 to 100 mm), and prints up to 10 copies a call. With `preview` it returns
the image and sends nothing. Printing is classed `actuate`: start the server with
`--allow-actuate=confirm` to be asked before each print, or `--allow-actuate` to allow it.

For each label the adapter follows the sequence of the vendor's app: it reads the status and stops
there if the cover is open, the labels are out, the head is too hot or a print is running; it sends the
density and the kind of labels, twelve zero bytes to wake the printer, the command that enables a print,
the image, a form feed, and the command that ends the print. It then waits up to 60 s for the printer to
report the label as finished. A fault reported instead (`FF nn`) is passed on in words; no report at all
is an error that says to look at the printer before printing again.

`print.density` and `print.paper` are sent with every print. They read back what this session prints
with (medium, labels with a gap, until set), not what the printer's own app left.

## What this is based on, and what is not known

The protocol is not published by the maker. It is taken from the reference in
[0xMH/fichero-printer](https://github.com/0xMH/fichero-printer), whose author read it out of the
vendor's Android app and checked each command on one D11s with firmware 2.4.6. Nothing in this driver
has run on a printer through hardware-mcp yet. In particular:

- Answers have no frame and no terminator. An answer is taken to be complete when nothing has arrived
  for 60 ms, which that tool's 50 ms suggests; a slow Bluetooth link could split one.
- The label is sent turned the way that tool turns it: the right edge of the label, as it is read,
  leaves the printer first. If your labels come out upside down, that is the line to change:
  `leading` in the descriptor.
- Only the D11s is matched. Other printers of the same vendor app (sold as Fichero too) need a
  different command to enable a print and print nothing with this one, so they are not claimed.
- Bluetooth Low Energy, which the printer also offers, is not used: this server has no such transport.

Not mapped: factory reset, firmware update, print speed.

`sim://d11s` answers the same commands, keeps what it is told to print, and like the real one prints
nothing unless the print was enabled first.
