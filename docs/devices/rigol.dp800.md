# Rigol DP800 power supplies

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `rigol.dp800` | Rigol DP831, DP832 power supplies | untested on hardware | per-channel voltage, current, output, CV/CC mode, over-voltage and over-current protection, measurements |

Speaks SCPI, over the LAN or USB. What the driver was written from, what is known about the connection and
what it leaves out are in the `notes` of [its descriptor](../../drivers/rigol/dp800.toml).
