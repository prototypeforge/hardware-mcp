# Riden RD6006

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `riden.rd6006` | Riden RD6006 (Modbus) | untested on hardware | setpoints, output, CV/CC mode, protection levels and trip state, presets, measurements |

Speaks Modbus. Connect with `modbus:///dev/ttyUSB0?baud=115200&unit=1`. What the driver was written from and
what it leaves out are in the `notes` of [its descriptor](../../drivers/riden/rd6006.toml).
