# DYMO LabelManager 280 and PnP

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `dymo.labelmanager` | DYMO LabelManager 280 and LabelManager PnP (USB), 12 mm D1 tape | untested on hardware | text and QR labels through `print_label`, status, tape colours, feed |

`dymo://` opens the printer on USB. The adapter speaks the D1 tape protocol on the bulk endpoints of
the printer-class interface (interface 0, OUT 0x05, IN 0x85) and offers a text façade: `MODEL?`,
`STATUS?`, `TAPE BLACK_ON_YELLOW`, `FEED 57`, `PRINT <hex>`; the full list is in
`hwmcp_devices::dymo::facade`. Raw commands are refused.

## Connecting

`discover` finds the printer by its USB id: `0922:1006` for the LabelManager 280, `0922:1002` for the
LabelManager PnP.

- **Linux:** your user needs access to the device, usually a udev rule for vendor `0922`. The kernel's
  own printer driver is detached while the session is open. If the printer shows up as a USB drive
  (`0922:1005`, or `0922:1001` for the PnP) it is in its storage mode; `usb_modeswitch` turns it into
  the printer, and most distributions ship the rule for that.
- **Windows:** the printer interface needs the WinUSB driver, set with Zadig. That takes the printer
  away from DYMO's own software until the driver is put back. Not tried.
- **macOS:** not tried.

Switch the printer on first: on battery it switches itself off after a while, and then nothing answers.

## Printing

`print_label` draws text, a QR code or both to the 64 dots of the head (about 9 mm, on 12 mm tape) and
30 mm long unless told otherwise (10 to 150 mm), and prints up to 5 copies a call. With `preview` it
returns the image and sends nothing. Printing is classed `actuate`: start the server with
`--allow-actuate=confirm` to be asked before each print, or `--allow-actuate` to allow it.

The head sits 8 mm before the cutter. So every label starts with 8 mm of bare tape, and after the last
row the adapter advances the tape by 16 mm (113 rows): a finished label is its print with 8 mm bare on
either side, 46 mm of tape for a 30 mm print. Cut it with the button on the printer; the 280 has no
motor for that.

For each label the adapter asks for the status, says what tape is loaded (`ESC C`), resets the shift
across the head (`ESC B 0`), sets eight bytes a row (`ESC D 8`) and sends the rows, each after a `SYN`,
64 rows at a time with a status query in between: the answer comes when the printer has caught up,
which is what keeps a long label from overrunning it. Without a cassette, with a jammed cutter or with
the error bit set it is sent nothing more, and the print fails saying which.

`print.tape` tells the printer the colours of the tape, which it cannot sense and which set how hot it
prints. Black on white is the safe choice when unsure.

## What this is based on, and what is not known

The protocol is described by the [thermal-label](https://thermal-label.github.io/d1-core/protocol)
project and implemented by [labelle](https://github.com/labelle-org/labelle); both name DYMO's
LabelWriter technical reference as the source, and they agree on the opcodes. thermal-label lists the
LabelManager PnP as verified and the 280 as untested. Nothing in this driver has run on a printer
through hardware-mcp yet. In particular:

- The status byte is read as thermal-label documents it: bit 6 cassette, bit 4 cutter jam, bit 2
  error. labelle reads the reply and ignores it. If your 280 reports "no cassette" with a cassette in,
  that table is what to check.
- Lengths are counted at 7 dots a millimetre; the head has 7.09 (180 dots an inch), so a label comes
  out about 1 % shorter than asked.
- 9 mm and 6 mm tape are not supported yet: the capability is fixed at 64 dots, and the print would
  run over the edges of narrower tape.
- Whether the label comes out the right way up was taken from labelle's rotation, not seen. If it is
  upside down, change `leading` in the descriptor.
- The PnP is included because it is described as the same protocol on the same head.

`sim://lm280` takes the same opcodes and keeps what it printed.
