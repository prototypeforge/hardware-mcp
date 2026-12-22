# Rigol DS1000Z oscilloscopes

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `rigol.ds1000z` | Rigol DS1054Z, DS1074Z, DS1104Z, -S, Plus, MSO1000Z | untested on hardware | channels, timebase, edge trigger, acquisition, 18 measurements, waveform capture, screenshot |

Speaks SCPI, over the LAN or USB. What the driver was written from, what is known about the connection and
what it leaves out are in the `notes` of [its descriptor](../../drivers/rigol/ds1000z.toml).
