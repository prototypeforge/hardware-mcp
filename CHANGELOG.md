# Changelog

All notable changes to hardware-mcp are listed here, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versions follow
[Semantic Versioning](https://semver.org/); while the project is in alpha, any release may change
behaviour.

"Untested on hardware" means a driver was written from documentation or firmware sources and has only
run against a simulated device.

## [Unreleased]

## [0.1.0-alpha.6] - 2026-12-23

Label printing, and the first two label printers. Neither has run on a real printer yet. Printing uses
up labels, so it is off until the server is started with `--allow-actuate=confirm` or
`--allow-actuate`; a preview needs neither.

### Added

- **DYMO LabelManager 280 and PnP** label printers (`dymo.labelmanager`) on USB: labels with text and
  QR codes on 12 mm D1 tape, printer status, tape colours and feed. Written from published
  descriptions of the D1 tape protocol; not yet run on a printer. `sim://lm280` simulates it.
- **Fichero D11s** Bluetooth label printer (`fichero.d11s`), over the serial port of its Bluetooth
  pairing: labels with text and QR codes on 12 mm tape, status, battery, density, kind of labels,
  shutdown time and feed. Written from a published description of the protocol; not yet run on a
  printer. `sim://d11s` simulates it.
- **Label printing**: a `print_label` tool that draws lines of text and an optional QR code to the
  printer's tape and prints them, or with `preview` only returns the image. Printing follows the
  `actuate` policy and, where the policy asks, the user is shown what the label says. Drivers declare
  it with `[capability.print]` and the new class `label_printer`
  ([ADR 0004](docs/adr/0004-printing-labels.md)).

### Changed

- The access to FTDI's D2XX library moved from the core to the FT4232H's own folder, following
  ADR 0001. Nothing changes for users.

## [0.1.0-alpha.5] - 2026-12-22

Eleven new drivers, a virtual bench in the daemon, and the fixes from a code review of
0.1.0-alpha.4 ([plan](https://github.com/prototypeforge/hardware-mcp/blob/main/docs/REVIEW-FIXES.md)). Some of them change behaviour:

- An address typed for the first time needs `--allow-connect`, `hardware-mcp bench add`, or a
  `discover` that finds it.
- Protection levels and generator settings now fall under the policy for actuating commands
  (`--allow-actuate`).
- Custom drivers for power supplies, generators and electronic loads must state `safety` on every
  command that writes.

### Added

- **8-channel, 24 MHz USB logic analyzers with a Cypress FX2LP** (`cypress.fx2_logic8`,
  `fx2logic://`, `sim://fx2logic`), the inexpensive ones with USB ID 0925:3881: timed, edge- and
  pulse-triggered captures from 50 kHz to 24 MHz; edges, frequency and duty cycle; I2C, SPI and
  serial decoding. The program the chip needs is part of hardware-mcp and goes into its RAM on
  connecting. Discovery lists the analyzer. Tested on the simulator only.
- **Robotell USB-CAN** adapter (`robotell.usb_can`, `robotell://COM20`, `sim://robotell`): sends
  data and remote frames, keeps received ones with their time until they are read, and sets the
  bit rate, the filters, retransmission and recovery. Settings live in the adapter's flash, so
  one that is so already is not written again.
- **WCH CH9143** bridge between USB, a UART and Bluetooth Low Energy (`wch.ch9143`,
  `ch9143://COM21`, `sim://ch9143`), as on the WeAct Studio board: sends and receives data; with
  the AT switch on, reads the addresses and settings and changes power, connection interval and
  UART settings. Discovery suggests the address for 1a86:55d6.
- **TI CC Debugger** (`ti.cc_debugger`, `ccdebugger://`, `sim://ccdebugger`): puts TI's 8051 radio
  chips in debug mode, halts and steps them and reads and writes their memory; reads, erases and
  writes the flash of the CC253x and CC254x. Flash is only written where it is erased, and read
  back. Tested on the simulator only.
- **RTL-SDR receivers** (`realtek.rtlsdr_r820t`, `rtlsdr://`, `sim://rtlsdr`): DVB-T sticks with an
  RTL2832U and an R820T or R820T2 tuner. Spectrum scans from 24 to 1766 MHz in steps of 10 kHz,
  100 kHz or 1 MHz, signal level, frequency, gain, sample rate, crystal correction and short I/Q
  captures. Levels are relative to full scale, not calibrated. Tested on the simulator only.
- **FTDI FT4232H** (`ftdi.ft4232h`, `ft4232h://A` to `ft4232h://D`, `sim://ft4232h`): each channel
  as a device with I2C, SPI (modes 0 and 2), JTAG (chain scan, IR and DR shifts), UART and single
  pins, and a self-test through the chip's internal loopback. I2C reports lines that are not high,
  data pins that are not joined and the byte that was not acknowledged. Windows only, through the
  `ftd2xx.dll` that FTDI's driver installs. Discovery lists the chip.
- **WeAct Studio Power Monitor Mini V1** (`weact.power_monitor_mini`, `weact://COM15`,
  `sim://weact`): voltage, current and power and their peaks, the meter's charge and energy
  counters and their reset, uptime, the kind of input and the shunt; fed by a USB-PD source, its
  steps and a request for one, read back until the meter shows it. Queries that older firmware
  does not answer are reported as instrument errors. Discovery suggests the address for 1a86:fe0c.
- **Saleae logic analyzers** (`saleae://`): Logic 8, Logic Pro 8 and Logic Pro 16 (`saleae.logic`)
  and Logic MSO (`saleae.mso`), through the automation server of Saleae's own software, which must
  run on the same computer. Timed, triggered and manual captures of digital and analog channels;
  edges, frequency, duty cycle and voltages; I2C, SPI and serial decoding. Frequency, duty cycle and
  voltage are on the virtual bench. Saleae's API does not cover the original Logic, Logic 4 and
  original Logic 16. Untested on hardware. Simulated as `sim://logic8`, `sim://logicpro8`,
  `sim://logicpro16` and `sim://logicmso`.
- **FNIRSI FNB58** USB tester (`fnirsi.fnb58`, `fnb58://`, `sim://fnb58`): VBUS voltage, current
  and power, D+ and D-, temperature, charge and energy counted from its 100 samples per second, and
  the last 10 s of samples as a trace, all but the trace on the virtual bench. It is read through
  its HID interface on Windows and Linux, which needs no driver; discovery suggests the address.
- **HID transport** (`hwmcp_transport::hid`): a USB HID device with fixed-size reports as a byte
  stream, on Windows through the HID class driver and on Linux through `/dev/hidraw*`.
- **FNIRSI DPS-150** power supply (`fnirsi.dps150`, `dps150://COM12`, `sim://dps150`): voltage and
  current setpoints, output on and off, CV/CC mode, over-voltage, over-current, over-power and
  low-input protection, the protection that tripped, input voltage, temperature and the output
  readings, all on the virtual bench. The supply does not answer writes, so each one is read back
  and a value it did not take is an error. Discovery suggests the address for its USB id.
- **Virtual bench** in the daemon (`/bench`): a canvas where you place the values of connected
  devices as tiles, each with the device name, the value's name, the live reading and its recent
  history. Tiles can be moved, resized, renamed and removed; the layout is saved by the daemon.
- **`dashboard` key in driver descriptors**, on measurements and on readable commands: it marks a
  value as safe to read continuously and gives it a name. The bench offers only marked values.
  The built-in drivers for multimeters, power supplies, scopes, the DG1000Z and the NanoVNA V2 mark
  theirs; `driver lint` warns when a driver measures and marks nothing.
- **Bus Pirate 5: general commands for any target**: supply from 0.8 to 5 V with
  a limit of 1 to 500 mA (`power.set`, `power.off`), single IO pins (`pins.output`, `pins.input`) and
  I2C transfers of any bytes with any device (`i2c.write`, `i2c.transfer`, `i2c.receive`), up to
  512 bytes and 1000 kHz. Run on a REV10 board at 1.8 to 5 V without a load and at 400 kHz; long
  transfers on the simulator only.
- **Bus Pirate 5 on the virtual bench**: supply voltage and current, whether the supply is on, and
  the voltage of each IO pin. The same values can be read one at a time with `measure` and `invoke`.
- Driver descriptors: argument type `bytes`, given in hex.

### Changed

- **Adding a device no longer edits shared files.** Descriptors in `drivers/` are found by the build;
  a device with a protocol of its own is one folder in the new `hwmcp-devices` crate; each driver has
  a page in `docs/devices/`; changelog entries are files in `changelog.d/`. Addresses, simulators
  and drivers work as before. The scheme of a device's address may now be written in capitals, as it
  could for the others.
- **Architecture decision records** in `docs/adr/`, a `CONTRIBUTING.md` and a pull request template.
- Discovery suggests `nanovna2://` for a serial port with USB id 04b4:0008 (NanoVNA V2, LiteVNA)
  instead of a plain serial address with a guessed baud rate.
- **Disconnecting a Bus Pirate 5 returns it to its safe state**, supply off, if the session changed
  the board. So does a server that exits normally. If the board cannot be reached, `disconnect` says
  that the supply may still be on.
- Saved files are limited to 1 GiB and 5000 files by default; the oldest are removed to make room
  (`--data-limit`, `0` keeps everything).
- The daemon sends `X-Content-Type-Options`, `X-Frame-Options`, `Referrer-Policy` and, for the live
  view, a `Content-Security-Policy`; more proxy headers are recognised as "came through a tunnel".
- **Bus Pirate 5 is about ten times faster on Windows.** The port is read with blocking calls: a
  status takes 4.4 ms instead of 45 ms and an I2C scan 0.27 s instead of 10.2 s, measured on a REV10
  board.
- A driver of class `power_supply`, `signal_generator` or `electronic_load` must state `safety` on
  every command that writes; a descriptor that does not is refused. **Custom drivers of these classes
  need the key added.**
- Binary blocks are limited to 16 MiB (was 64 MiB) and waveform records to 4,000,000 samples.
- With operator limits in force, a command that loads a stored preset is refused (new descriptor key
  `recalls_settings`). A global limit naming a command a device's driver does not have is reported on
  that device as `limits_not_applied`.

### Fixed

- `disconnect` waits until a device's serial port or USB interface is released, so it can be connected
  again at once; before, it could still be held for a moment and opening it failed on Windows.
- **A reply that arrived after its timeout was returned as the answer to the next query**, and every
  answer after it was shifted by one, on raw TCP, serial, the NanoVNA shell and the NanoVNA V2 /
  LiteVNA adapter. After a failed read the stream is now brought back in step before anything else is
  sent: late input is discarded and, on SCPI, the instrument's identification is used as a known
  reply to read up to. While an instrument is still busy with the earlier query, later requests fail
  with a clear message instead of returning wrong data.
- Input that is already waiting when a query is about to be sent is no longer taken for its answer.
- A response without a line end within 1 MiB is an error, not a truncated response followed by its
  tail; text where a binary block was expected is read only by its first 256 bytes.
- An error queue entry such as `0,"No error"` is no longer accepted as a reading of 0.
- HiSLIP: a response cut by the timeout between its parts is completed on the next read.
- Bus Pirate 5 on Windows: the first connect after another program had used the port could fail with
  "BPIO2 disconnected". Input left over from that program is now discarded when the port opens.
- **A misbehaving instrument or network peer could hang a session or exhaust memory.** VXI-11 and
  USBTMC reads have one deadline for the whole response and refuse a round that brings neither data
  nor an end; the stale-byte drains of the Modbus and NanoVNA V2 adapters are bounded; every write and
  the HiSLIP connect are under a timeout; a closed session whose instrument is stuck is stopped after
  ten seconds, which frees its port.
- A quantity with an absurd exponent (`1e2147483647k`) is refused. A release build used to send a
  different number instead.
- **A token containing `+`, `/`, `=` or other characters that URLs encode was refused in
  `?token=`.** The value is now decoded before it is compared.
- **Saved devices could be lost** when two programs saved at once (two servers, or `hardware-mcp bench
  add` while a server ran): each wrote its own view of the file. Changes are now merged with the file
  under a lock, and a running server picks up what another program saved.
- A saved address is one address however it is spelled (`TCP://Scope.lab:5025/`, `tcp://scope.lab`).
- The live view kept showing nothing after the daemon restarted, until its event numbers passed the old
  ones. Event ids now name the server run.
- A daemon listening on a loopback address other than `127.0.0.1` (`127.0.0.2`, `[::1]`) refused its
  own MCP endpoint.
- One saved device that is slow to connect no longer holds up calls for the others.
- `restore` appears in the live view and event log, and says when the snapshot came from another unit
  of the same model. Automatically chosen aliases stay within 64 characters.
- `hardware-mcp discover --wait nan` panicked.
- **Ubertooth:** the radio is stopped when the scan request itself fails, and a scan or a stop that
  the device never finishes ends by the clock.
- **Modbus:** a write is accepted only when the device confirms the register and value that were
  sent; a TCP reply must carry the Modbus protocol identifier and the length it announces; a read
  must return whole registers; requests for more than 125 registers to read or 123 to write are
  refused instead of being sent with a byte count that overflowed.
- **Serial shells:** output over the size limit fails that command only, not every later one.
- A command argument whose value contains another argument's placeholder (`{name}`) is sent as
  written instead of being substituted again.
- **Bus Pirate 5:** `ranging.start` checks that the device at 0x29 is a VL53L0X before it writes
  anything to it, and writing a request to the port is under the same deadline as its reply.
- **Bus Pirate 5:** with SDA or SCL low, for example because the target has no power, `i2c.scan`
  listed every address, reads returned zeros and writes seemed to succeed. I2C commands now report
  the voltages of both lines instead, and send nothing.

### Security

- **`--allow-raw queries` let writes through on shell devices** (NanoVNA): adding a `?` to the command
  word made any line count as a read. Raw commands are now classified per protocol, and SCPI queries
  that act (`*TST?`, `*CAL?`, calibration, diagnostics) no longer count as reads.
- **Protection levels and generator outputs ran under the default policy.** Over-voltage and
  over-current protection on the DP800 and RD60xx supplies, and waveform, frequency, amplitude, offset
  and load on the DG1000Z, are now `actuate`, as is reset on both.
- **A confirmed command could reach another instrument** when its alias was given to a different
  device while the confirmation was open. An operation now stays with the session it was checked for.
- **Device rules selected by address could be sidestepped** by respelling the address (`localhost`,
  `127.1`, a symlink to the serial port). Addresses are compared by where they lead.
- **One instrument could be connected twice**, by respelling its address or by two connects at once.
- **`connect` could be pointed at any host, port or file.** A model that had read hostile text could
  make the server open connections to other services on the computer or network, read their replies
  through the error message, or open any file as a serial port. `connect` now reaches only
  simulators, USB devices, and hosts and serial ports that were discovered, saved, or allowed by the
  operator (`--allow-connect`, `[policy] connect`); serial addresses take device nodes and COM ports
  only; a non-instrument's reply is no longer quoted. **An address typed for the first time needs
  `--allow-connect`, `hardware-mcp bench add`, or a `discover` that finds it.**
- **A single network packet could list any host as a discovered instrument.** An mDNS announcement is
  now believed only about the address it came from.
- **Saved files went to a shared temporary directory**, where another account could plant a link to
  have a file of yours overwritten or read. They now go to a private directory of your own
  (`--data-dir` or `HARDWARE_MCP_DATA` to choose), are written without following links, and a
  directory other users can write to is refused. The bench file no longer falls back to the temporary
  directory.
- Text reported by instruments and announcements is stripped of control and text-direction characters
  and cut to length; the confirmation prompt shows only the device's name and address.

### Build and releases

- Release builds check integer overflow, so a wrapped number is an error and never a value sent to
  an instrument.
- Releases are published only from a commit on `main`, and each published archive gets a build
  attestation (`gh attestation verify`).
- Workflow actions are pinned to commits; CI scans the locked dependencies for known advisories on
  every change and weekly; Dependabot proposes updates. `SECURITY.md` says how to report a flaw.

## [0.1.0-alpha.4] - 2026-12-21

### New hardware

- **Bus Pirate 5** (`buspirate.5`, `bpio2://COM7` or `bpio2:///dev/ttyACM1`), contributed by
  @slawekmarczak and tested by them on a REV10 board with firmware `2deb6a4`:
  - device, protocol, pin and power status over the binary BPIO2 interface;
  - a 3.3 V supply with a 50 mA limit, on-board pull-ups, I2C bus scan and register reads;
  - distance ranging with a VL53L0X sensor;
  - `system.safe_state` to return to HiZ with the supply and pull-ups off. The supply stays on until
    it runs: disconnecting does not switch it off.
- **Ubertooth One** (`greatscott.ubertooth_one`, `ubertooth://`), untested on hardware. Receive only:
  the 2.4 GHz spectrum scan in 1 MHz steps, channel, modulation, squelch, high-gain mode, lights, and
  firmware and board information. Nothing that transmits is mapped, and `raw` cannot reach it either.
  Levels are signal strength indications and are flagged as uncalibrated.
- Simulated versions of both: `sim://bp5` and `sim://ubertooth`.

### Added

- `spectrum` tool: scan a band with a spectrum analyzer or scanning receiver. Saves every bin as CSV
  and returns the level range, a noise floor estimate and the strongest peaks.
- `[capability.spectrum]` in driver descriptors.
- `hardware-mcp setup <client>`: how to connect Claude, ChatGPT, Grok, Gemini, editors and other MCP
  clients, per vendor. The same guide is in `docs/CLIENTS.md` and in the daemon's live view.
- `discover` lists an Ubertooth on USB with the address to connect to.
- USB devices driven with vendor requests can now have an adapter (used by the Ubertooth).

### Changed

- **Safety policy:** a query-only command classed `actuate` or `dangerous`, such as an I2C read, is
  now checked against the policy. Before, every query ran as a harmless read. No driver from earlier
  releases is affected.
- **Daemon:** without a token, requests that arrive through a tunnel or proxy are refused. With a
  token, any host name is accepted and the token is required.

## [0.1.0-alpha.3] - 2026-12-20

### Added

- Named devices: save an instrument with a name and a description, then refer to it by name or by
  kind ("the vna") without an address. New tools `remember` and `forget`, and
  `hardware-mcp bench list|add|remove|path`.
- A saved device connects automatically on first use.
- On Linux, serial devices are saved by their stable `/dev/serial/by-id/` link.

## [0.1.0-alpha.2] - 2026-12-20

### Added

- Windows x86-64 build, and the test suite now also runs on Windows.

### Changed

- The NanoVNA and LiteVNA drivers are marked verified on hardware.

## [0.1.0-alpha.1] - 2026-12-20

First release, for Linux x86-64, Raspberry Pi (64-bit and 32-bit) and macOS (Apple silicon and Intel).

### Added

- MCP server over stdio (`serve`) and a daemon over HTTP shared by several clients (`daemon`), with a
  read-only live view in the browser.
- Transports: TCP socket, HiSLIP, VXI-11, USBTMC and serial port. Discovery over mDNS, USB and serial
  ports.
- Protocols: SCPI, Modbus RTU and TCP, serial shells, the NanoVNA V2 binary protocol, and bridge
  plugins for anything else.
- Drivers as TOML descriptors with a typed command model: Rigol DS1000Z, DP800 and DG1000Z, Keysight
  Truevolt, Riden RD60xx, NanoVNA, NanoVNA V2 / LiteVNA, and a generic SCPI fallback.
- Tools: `discover`, `connect`, `disconnect`, `devices`, `describe`, `search_commands`, `invoke`,
  `measure`, `capture`, `sweep`, `screenshot`, `snapshot`, `restore` and `raw`.
- Safety policy with per-device rules, operator limits and confirmations.
- Session record and replay, driver lint and coverage tools, and simulated instruments.

[Unreleased]: https://github.com/prototypeforge/hardware-mcp/compare/v0.1.0-alpha.6...HEAD
[0.1.0-alpha.6]: https://github.com/prototypeforge/hardware-mcp/compare/v0.1.0-alpha.5...v0.1.0-alpha.6
[0.1.0-alpha.5]: https://github.com/prototypeforge/hardware-mcp/compare/v0.1.0-alpha.4...v0.1.0-alpha.5
[0.1.0-alpha.4]: https://github.com/prototypeforge/hardware-mcp/compare/v0.1.0-alpha.3...v0.1.0-alpha.4
[0.1.0-alpha.3]: https://github.com/prototypeforge/hardware-mcp/compare/v0.1.0-alpha.2...v0.1.0-alpha.3
[0.1.0-alpha.2]: https://github.com/prototypeforge/hardware-mcp/compare/v0.1.0-alpha.1...v0.1.0-alpha.2
[0.1.0-alpha.1]: https://github.com/prototypeforge/hardware-mcp/releases/tag/v0.1.0-alpha.1
