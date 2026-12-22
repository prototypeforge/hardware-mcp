# Keysight Truevolt multimeters

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `keysight.truevolt` | Keysight 34460A, 34461A, 34465A, 34470A | untested on hardware | 9 measurement functions, DC voltage configuration, ranges, triggering, display text |

Speaks SCPI, over the LAN or USB. What the driver was written from, what is known about the connection and
what it leaves out are in the `notes` of [its descriptor](../../drivers/keysight/truevolt.toml).
