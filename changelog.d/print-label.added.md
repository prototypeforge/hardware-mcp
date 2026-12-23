- **Label printing**: a `print_label` tool that draws lines of text and an optional QR code to the
  printer's tape and prints them, or with `preview` only returns the image. Printing follows the
  `actuate` policy and, where the policy asks, the user is shown what the label says. Drivers declare
  it with `[capability.print]` and the new class `label_printer`
  ([ADR 0004](docs/adr/0004-printing-labels.md)).
