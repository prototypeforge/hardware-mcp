# Rigol DG1000Z generators

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `rigol.dg1000z` | Rigol DG1022Z, DG1032Z, DG1062Z generators | untested on hardware | waveform shape, frequency, amplitude and unit, offset, phase, duty cycle, output, load |

Speaks SCPI, over the LAN or USB. What the driver was written from, what is known about the connection and
what it leaves out are in the `notes` of [its descriptor](../../drivers/rigol/dg1000z.toml).
