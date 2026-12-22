# Riden RD6012, RD6018 and RD6024

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `riden.rd6012_18_24` | Riden RD6012, RD6018, RD6024 (Modbus) | untested on hardware | as the RD6006, with their current scaling |

Speaks Modbus. Connect with `modbus:///dev/ttyUSB0?baud=115200&unit=1`. What the driver was written from and
what it leaves out are in the `notes` of [its descriptor](../../drivers/riden/rd6012-18-24.toml).
