# 0004. Printing labels: one tool, one capability, and the drawing in the core

- Status: Accepted
- Date: 2026-12-23

## Context

Small label printers sit on the same bench as the instruments: for cables, parts, boxes. Asking for
"a label that says PSU-07" should work as asking for a voltage does. What these printers have in common
is little: a print head some dots wide, a tape, and a command that takes a black and white image row by
row. Everything else differs between vendors: the bytes, the handshake, what the status says.

A model cannot make that image itself. It can say what the label should say; turning text into dots
needs a font and a layout, and has to give the same result on every printer and before printing, so that
a person can look at the label first. Printing also uses up a label, which nothing takes back.

## Decision

- A label printer is a device like any other, with the class `label_printer`, a descriptor, and an
  adapter in its own folder when it speaks a protocol of its own.
- Its descriptor declares `[capability.print]`: the dots across its head, its resolution, which edge of
  the label leaves first, the label lengths it takes, and the id of **one ordinary command** that prints
  rows of dots given as a `bytes` argument. That command must be classed `actuate`.
- One portable tool, `print_label`, takes text, an optional QR code, a length and a number of copies. A
  new core crate, `hwmcp-label`, draws them to the printer's size as a 1-bit image, with one built-in
  font. The session turns the image into rows and runs the declared command through the same path as
  `invoke`: the same checks, the same policy, the same transcript.
- `print_label` with `preview` draws and returns the image and sends nothing. It needs no permission.
- Printing follows the `actuate` policy: refused by default, asked for with `--allow-actuate=confirm`,
  allowed with `--allow-actuate`. The question put to the user quotes the text and the QR content, not
  the bytes.

## Does it touch the core?

Yes. `hwmcp-core` gets the class, `hwmcp-driver` the capability, `hwmcp-session` `draw_label` and
`print_label`, `hwmcp-server` the tool; `hwmcp-label` is new and brings two dependencies (`fontdue`,
`qrcode`) and one font file (DejaVu Sans Bold, under its own free license, kept next to it).

It cannot live in an adapter: drawing is the same for every printer, and a second printer would copy it.
It cannot live in a descriptor: a descriptor has no way to say "draw this text". The part that is
specific to a printer stays out of the core entirely: the session never sees more of it than a command
id and five numbers.

## Consequences

- A new printer is a descriptor and, usually, an adapter. It gets text, QR codes, previews, the policy
  and the confirmation without writing any of them.
- The rows of a label travel as hex in an ordinary command, so a long label is a message of some
  kilobytes, and transcripts of prints are that much larger. Accepted: it keeps printing on the one path
  every other command takes, and makes a recorded print replayable.
- One font, in one weight. Characters it does not have are refused with the character named, rather than
  printed as boxes. Images, barcodes other than QR, and fonts to choose from are not part of this
  decision; they can be added to `hwmcp-label` without changing a descriptor.
- The binary grows by the font, about 700 kB.
- `fontdue` reads the font with `ttf-parser`, which the RustSec database lists as unmaintained
  (RUSTSEC-2026-0192: a notice, not a vulnerability; `cargo audit` passes with a warning). Accepted for
  now because it only ever reads the one font built into the program, never a file from outside. If the
  notice becomes a problem, the rasterizer can be replaced inside `hwmcp-label` without changing anything
  else.
- Printing is `actuate`, so it is off until the operator turns it on. That is one more step before the
  first label, accepted because the alternative is a tool that spends consumables unasked.
- The label length is given by the caller or the descriptor's default. Printers that can report the
  tape that is loaded are not asked yet.

## Alternatives

- **A `print` command with a text argument in each descriptor, drawn by each adapter.** Every adapter
  would carry a font and a layout, and previews would differ between printers. Rejected.
- **Let the model send the image.** Models do not produce exact bitmaps, and a person could not be shown
  what is about to be printed in words. Rejected; the command that takes rows stays available through
  `invoke` for whoever has an image.
- **Drive the operating system's print queue (CUPS, the Windows spooler).** That works only where the
  vendor's driver is installed, hides the printer's status, and would be the first device this server
  does not talk to itself. Rejected.
- **A new safety class for consumables.** One more class for every policy to consider, for a harm that
  `actuate` already describes: it changes something outside the instrument. Rejected.
