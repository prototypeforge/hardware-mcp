# NanoVNA V2 and LiteVNA

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `nanovna.v2` | NanoVNA V2 family and LiteVNA 62 / 64 (binary protocol) | **verified** on a LiteVNA | S11 / S21 sweeps, **uncalibrated**; sweep settings, battery voltage (LiteVNA), hand the screen back |

`protocol = "nanovna_v2"` is for analyzers of the NanoVNA V2 (S-A-A-2) family, the LiteVNA included.
Connect with `nanovna2:///dev/ttyACM0`; simulated as `sim://vna2`. Templates use the adapter's dialect:

| Template | Meaning |
|---|---|
| `MODEL?` | `V2 rev <n>` for the known device variant, otherwise `variant <v> rev <n>` |
| `FW?` | firmware version, `major.minor` |
| `REG? <address> [u8\|u16\|u32\|u64]` | read a register (`u8` unless given); addresses may be hex (`0xF2`) |
| `REG <address> [u8\|u16\|u32\|u64] <value>` | write a register |
| `SWEEP? {start} {stop} {points}` | one sweep; a line `frequency s11re s11im s21re s21im` per point |

The sweep sets start, step and point count, clears the device's FIFO, reads the records in batches of
at most 255, orders them by the point index each record carries, divides the received waves by the
reference wave, and hands the screen back to the device. Declare `calibrated = false` in
`[capability.sweep]`: these devices do not apply their stored calibration to USB data.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-20 or before | a LiteVNA, firmware not noted | not noted | every command, run by the maintainer | not noted | none kept |
