![hardware-mcp](docs/assets/logo.svg)

**Give AI models hands on the lab bench.**

[![CI](https://github.com/prototypeforge/hardware-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/prototypeforge/hardware-mcp/actions/workflows/ci.yml)
[![Release builds](https://github.com/prototypeforge/hardware-mcp/actions/workflows/release.yml/badge.svg)](https://github.com/prototypeforge/hardware-mcp/actions/workflows/release.yml)
[![Status: alpha](https://img.shields.io/badge/status-alpha-yellow)](#what-works-today)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-93450a?logo=rust)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![Platforms: Linux, Raspberry Pi, macOS, Windows](https://img.shields.io/badge/platforms-Linux%20%7C%20Raspberry%20Pi%20%7C%20macOS%20%7C%20Windows-informational)](#quick-start)
[![MCP](https://img.shields.io/badge/protocol-MCP-6f42c1)](https://modelcontextprotocol.io)

An [MCP](https://modelcontextprotocol.io) server, written in Rust, that connects LLMs to test & measurement
instruments: oscilloscopes, multimeters, VNAs, power supplies, signal generators, spectrum analyzers and more.

> **Status: alpha.** Milestones M0 to M4 are implemented and tested against simulated instruments:
> LAN (raw socket, HiSLIP, VXI-11), USB and serial transports, Modbus and serial-shell instruments,
> discovery, a typed command model, measurements, waveform capture, frequency sweeps, spectrum scans, screenshots, an
> operator safety policy with confirmations, session record / replay, driver lint and coverage tools, and
> a daemon that shares the bench between several clients over HTTP, with a live view in the browser.
> **Verified on the real device: LiteVNA, NanoVNA and FNIRSI DPS-150.** A contributor also tested all four
> [Bus Pirate 5 status commands](docs/devices/buspirate.5.md) on a REV10 board.
> [Add or request your instrument](#contributing). See [what works today](#what-works-today) and the
> [roadmap](#roadmap); parts of this page marked *planned* describe the design being built towards.

```text
You:    What's on channel 1 of the scope? Zoom in so I can see two periods.

Claude: → measure(device="bench-scope", quantity="frequency", channel=1)
          { "quantity": "frequency", "channel": 1, "value": 1000.0, "unit": "Hz" }
        → search_commands(device="bench-scope", query="timebase scale")
          timebase.scale: "Horizontal scale, in seconds per division."  set {value} | get {}
        → invoke(device="bench-scope", command="timebase.scale", args={ "value": "200us" })
          { "operation": "set", "sent": ":TIMebase:MAIN:SCALe 0.0002" }
        → capture(device="bench-scope", channel=1)
          { "stats": { "peak_to_peak": 2.0, "mean": 0.0, "frequency_estimate_hz": 1000.0 }, "file": ".../bench-scope-ch1.csv" }

        Channel 1 carries a 1 kHz sine, 2 V peak to peak, centred on 0 V. The timebase is now
        200 µs/div, so the screen shows a little over two periods.
```

## Why

Bench instruments are already programmable, but every one of them speaks its own dialect over its own
cable. `hardware-mcp` hides that behind one consistent, typed, self-describing interface that a model
(or a script, or the live view) can use:

- **Plug in, get tools.** Connect a device; the server identifies it, picks the matching driver from its
  library, and exposes what the device can do.
- **Complete, not lowest-common-denominator.** A driver maps the *whole* command set of an instrument, not
  just "read a value". Portable high-level tools sit on top for the common cases.
- **Safe by default.** Anything that can energize a circuit is classified, limited by policy, and can
  require human confirmation.
- **No vendor runtime.** No NI-VISA, no Python. One static binary that talks USBTMC, LAN and serial natively.

## How it works

```mermaid
flowchart LR
    C["MCP client<br/>(Claude, other models, IDEs)"] -- "stdio / HTTP" --> S

    subgraph S["hardware-mcp"]
        direction TB
        M["MCP frontend<br/>tools · resources · prompts"]
        P["Safety policy"]
        SM["Session manager<br/>one actor per device"]
        D["Driver library<br/>declarative descriptors + Rust plugins"]
        PR["Protocols<br/>SCPI / IEEE 488.2 · Modbus · vendor"]
        T["Transports<br/>USBTMC · TCP · HiSLIP · VXI-11 · serial · GPIB"]
        M --> P --> SM --> D --> PR --> T
    end

    T --> I1["Oscilloscope"]
    T --> I2["Multimeter"]
    T --> I3["VNA"]
    T --> I4["Power supply"]
```

1. **Discover** — scan USB, the LAN (mDNS / LXI) and serial ports for instruments.
2. **Identify** — ask the device who it is (`*IDN?`, USB VID/PID, protocol probes).
3. **Match** — look the identity up in the driver library; fall back to a generic SCPI driver if unknown.
4. **Expose** — the driver's command model becomes searchable, typed, documented operations.
5. **Use** — the model configures the instrument, takes measurements and pulls data.

### Three tiers of access

A scope has hundreds of commands. Dumping them all into the model's context as individual tools does not
scale, so the surface is layered:

| Tier | What | Portability | Example |
|---|---|---|---|
| **1. Class tools** | A handful of high-level tools per instrument class | Works on any device of that class | `measure(device, quantity="voltage_dc")` |
| **2. Device commands** | The complete, typed command model of one specific device, found via search | Device-specific | `invoke(device, "channel.scale", {channel: 1, value: "200mV"})` |
| **3. Raw** | Direct protocol passthrough, off unless enabled by policy | None | `raw(device, ":TRIG:EDGE:SLOP POS")` |

### MCP surface

| Tool | Purpose |
|---|---|
| `discover` | Look for instruments on the local network (mDNS), USB and serial ports. Listens and enumerates only |
| `connect` / `disconnect` | Open or close a session, optionally under an alias (`"bench-dmm"`) |
| `devices` | List connected devices with class, measurable quantities, capabilities and your description, plus the saved devices that are not connected |
| `remember` / `forget` | Save a device under a name with a description of what it is and what it is wired to, or remove it |
| `describe` | Overview of one device: channels, capabilities and its commands, in full where there are few |
| `search_commands` | Find device commands by keyword (`"trigger holdoff"`), with argument types, units and ranges |
| `invoke` | Run one device command: set a value, read it back, or execute an action. Arguments are typed, unit-aware (`"200mV"`) and range-checked before anything is sent |
| `sequence` | Run several commands, readings and waits in one call, in a loop if wanted, and return one table. Everything is checked against the policy before the first step is sent |
| `measure` | Class-level measurement (DMM reading, scope auto-measurement) |
| `capture` | Acquire a waveform. Saves all samples to a CSV file, returns statistics and a short preview |
| `sweep` | Run a frequency sweep on a network analyzer. Saves a Touchstone file, returns per-parameter extremes and the best match |
| `spectrum` | Scan a band with a spectrum analyzer or scanning receiver. Saves every bin as CSV, returns the level range, a noise floor estimate and the strongest peaks |
| `screenshot` | Grab the instrument display as an image, or take a picture with a camera |
| `print_label` | Print a label with text, a QR code or both on a label printer, drawn to fit the tape. With `preview` it only returns the image |
| `snapshot` / `restore` | Save every setting the driver can read and write, and write them back later |
| `raw` | Escape hatch, policy-gated |

Bulk data never goes into the conversation: `capture`, `sweep`, `spectrum`, `screenshot` and `snapshot` write files and return
a summary. The files are also offered as MCP resources (`hwmcp://data/<file>`), next to `hwmcp://devices`.

## Drivers

A driver is a **declarative descriptor**: a data file that maps an instrument's functions to typed,
documented commands. No Rust needed for the common (SCPI) case.

```toml
# drivers/rigol/ds1000z.toml (excerpt)
[driver]
id       = "rigol.ds1000z"
name     = "Rigol DS1000Z / MSO1000Z oscilloscope"
class    = ["oscilloscope"]
protocol = "scpi"
status   = "untested"            # verified | partly_verified | untested | simulated
coverage = "partial"             # how much of the command set is mapped
idn_examples = ["RIGOL TECHNOLOGIES,DS1054Z,DS1ZA170000000,00.04.04.SP3"]

[[match]]
idn = { manufacturer = "RIGOL TECHNOLOGIES", model = "(DS|MSO)1(05|07|10)4Z(-S)?( Plus)?" }

[topology]
channel = { count = 4, scpi = "CHANnel{n}" }

[[capability.measure]]
quantity = "voltage_pp"
unit     = "V"
query    = ":MEASure:ITEM? VPP,{channel}"
doc      = "Peak-to-peak voltage."

[[command]]
id     = "channel.scale"
doc    = "Vertical scale of a channel, in volts per division."
args   = [
  { name = "channel", type = "channel" },
  { name = "value", type = "quantity", unit = "V", min = "1mV", max = "10kV" },
]
set    = ":{channel}:SCALe {value}"
get    = ":{channel}:SCALe?"
safety = "configure"             # read | configure | actuate | dangerous
```

From this the server derives input validation, search, documentation and response parsing. Argument
types are `quantity`, `int`, `bool`, `enum`, `string`, `bytes` and `channel`. Which arguments a call supplies
decides the operation: all of `set`'s placeholders set the value, only `get`'s read it back.
The loader rejects inconsistent descriptors, and every command of every descriptor is exercised by the
test suite against a scripted instrument.

Instruments that are not SCPI (Modbus power supplies, serial-shell devices like the NanoVNA, binary
handheld-DMM protocols) are covered by protocol adapters or, where data files are not enough, by a
Rust driver implementing the same trait. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#drivers).

### Device support

<!-- support table: written by scripts/support-table.sh at each release; do not edit -->
| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `buspirate.5` | Bus Pirate 5 REV10, firmware `2deb6a4` | **partly verified** on a REV10 board (Windows x64) | BPIO2 2.0 device, protocol, pins and power status; supply from 1.8 to 5 V without a load, all IO pins, pull-ups, I2C scan and transfers up to 400 kHz, VL53L0X ranging |
| `cypress.fx2_logic8` | 8-channel, 24 MHz USB logic analyzers with a Cypress FX2LP | **untested**, simulator only | timed, edge- and pulse-triggered captures; edges, frequency, duty cycle; I2C, SPI and serial decoding |
| `dymo.labelmanager` | DYMO LabelManager 280 and LabelManager PnP (USB), 12 mm D1 tape | **untested** | text and QR labels through `print_label`, status, tape colours, feed |
| `fichero.d11s` | Fichero D11s Bluetooth label printer (AiYin D11s), 12 mm tape | **untested** | text and QR labels through `print_label`, status, battery, density, kind of labels, shutdown time, feed |
| `fnirsi.dps150` | FNIRSI DPS-150 USB-C power supply | **verified** on a DPS-150 (V1.0 / V1.2, Windows x64) without a load | setpoints, output, CV/CC mode, protection levels and trip state, input voltage, temperature, measurements; every setting is read back |
| `fnirsi.fnb58` | FNIRSI FNB58 USB tester | **untested**, simulator only | VBUS voltage, current, power, D+ and D-, temperature, charge and energy counted from the samples, the last 10 s of samples at 100/s |
| `ftdi.ft4232h` | FTDI FT4232H, one channel at a time (Windows only) | **partly verified** on one board (Windows x64): connect, pin levels, internal loopback, all pins inputs | I2C, SPI modes 0 and 2, JTAG, UART and single pins |
| `greatscott.ubertooth_one` | Great Scott Gadgets Ubertooth One (USB) | **untested** | **receive only**: 2.4 GHz spectrum scan (1 MHz steps, **uncalibrated** levels), channel, modulation, squelch, high-gain mode, lights, firmware and board information. Nothing that transmits is mapped |
| `keysight.truevolt` | Keysight 34460A, 34461A, 34465A, 34470A | **untested** | 9 measurement functions, DC voltage configuration, ranges, triggering, display text |
| `nanovna.nanovna` | NanoVNA-H / -H4 (serial shell; not the V2 or LiteVNA) | **verified** on a NanoVNA | S11 / S21 sweeps, continuous sweep range, pause / resume, version |
| `nanovna.v2` | NanoVNA V2 family and LiteVNA 62 / 64 (binary protocol) | **verified** on a LiteVNA | S11 / S21 sweeps, **uncalibrated**; sweep settings, battery voltage (LiteVNA), hand the screen back |
| `realtek.rtlsdr_r820t` | RTL-SDR sticks (RTL2832U with R820T / R820T2) | **untested**, simulator only | receive only: spectrum 24 to 1766 MHz and signal level, **uncalibrated**; frequency, gain, sample rate, correction, short I/Q captures |
| `riden.rd6006` | Riden RD6006 (Modbus) | **untested** | setpoints, output, CV/CC mode, protection levels and trip state, presets, measurements |
| `riden.rd6012_18_24` | Riden RD6012, RD6018, RD6024 (Modbus) | **untested** | as the RD6006, with their current scaling |
| `rigol.dg1000z` | Rigol DG1022Z, DG1032Z, DG1062Z generators | **untested** | waveform shape, frequency, amplitude and unit, offset, phase, duty cycle, output, load |
| `rigol.dp800` | Rigol DP831, DP832 power supplies | **untested** | per-channel voltage, current, output, CV/CC mode, over-voltage and over-current protection, measurements |
| `rigol.ds1000z` | Rigol DS1054Z, DS1074Z, DS1104Z, -S, Plus, MSO1000Z | **untested** | channels, timebase, edge trigger, acquisition, 18 measurements, waveform capture, screenshot |
| `robotell.usb_can` | Robotell USB-CAN adapter | **partly verified** on one adapter (Windows x64): connect, settings, filters | send and receive CAN frames, bit rate, fourteen filters, retransmission and recovery |
| `saleae.logic` | Saleae Logic 8, Logic Pro 8, Logic Pro 16 | **untested** | timed, edge- and pulse-triggered and manual captures, digital and analog; edges, frequency, duty cycle, voltages; I2C, SPI and serial decoding. Needs Saleae's Logic 2 running |
| `saleae.mso` | Saleae Logic MSO | **untested** | as `saleae.logic`, on its probes and scope channels, plus input ranges and level triggers. Needs Saleae's headless server |
| `ti.cc_debugger` | TI CC Debugger, for the CC253x, CC254x and other 8051 radio chips | **untested**, simulator only | halt, step, memory; flash read, page erase, verified write and full erase on the CC253x and CC254x |
| `wch.ch9143` | WCH CH9143 USB / UART / BLE bridge (WeAct Studio board) | **partly verified** on one board (Windows x64), with its AT switch off | send and receive over the UART and Bluetooth; with its AT switch on, addresses, power, connection interval and UART settings |
| `weact.power_monitor_mini` | WeAct Studio Power Monitor Mini V1 | **partly verified** on one meter (Windows x64), DC input | voltage, current, power and their peaks, charge and energy, uptime, input kind, shunt; USB-PD source steps and requests, on the simulator only |
| `generic.scpi` | anything that answers `*IDN?` | n/a | identification and policy-gated `raw` only |
| `sim.*` | built-in simulators | simulated | everything their descriptors declare |
<!-- end of support table -->

The rows come from the [device pages](docs/devices); a device added since the last release has its page there first.

"Verified" means every command of the driver has run on the real instrument, and "partly verified" that some have, whoever ran them; the device page says what was tried and what was not. "Untested" means written from the manufacturer's programming guide (for the Riden, NanoVNA and
Ubertooth drivers: from open-source register maps and firmware sources) and checked for internal consistency, but
never run against the real instrument. Each descriptor's `notes` say what it was written from and what it
leaves out. Reports and recorded sessions are very welcome.

**Is your instrument missing?** A driver is one TOML file: [write a definition](docs/DRIVERS.md) for it, or
[open a request](https://github.com/prototypeforge/hardware-mcp/issues/new?template=device-request.yml) and
someone with the same device may pick it up.

*Planned*: more multimeters and scopes (Siglent), LibreVNA, the Riden "P" models, electronic loads. The
order follows the hardware contributors have on the bench.

### Instruments that do not speak SCPI

The command model is the same for every instrument; only the text in a descriptor's templates differs.

- **Modbus** (`protocol = "modbus"`, RTU on a serial line or Modbus TCP). Templates are written in a small
  register dialect: `REG? 10 x100` reads holding register 10 and divides by 100, `REG 8 x100 {value}`
  writes one. Modbus exceptions come back as instrument errors.
- **Serial shells** (`protocol = "shell"`), as on a NanoVNA: a command line, its output, a prompt.
- **NanoVNA V2 binary protocol** (`protocol = "nanovna_v2"`), which the LiteVNA speaks too: register
  reads and writes and a sweep, written as `REG? 0x20 u16`, `REG 0x26 u8 2` and `SWEEP? {start} {stop} {points}`.
  These devices send raw data: their stored calibration is not applied, and host-side correction is not
  implemented yet, so every sweep result is marked `"calibrated": false` with a caution for the model.
- **Ubertooth One** (`protocol = "ubertooth"`): USB vendor requests, written as `CHANnel {mhz}`,
  `SQUELCH?` or `SPECAN? {start} {stop} {passes}`. The adapter is **receive only**: it has no message
  for the firmware's transmit, jamming, injection, register-write, reset or firmware-update requests, so
  neither a driver nor `raw` can reach them. Its levels are signal strength indications, so every scan
  is marked `"calibrated": false`.
- **Anything else**, through a **bridge plugin**: a program the operator configures that presents its
  instrument as line-based SCPI on standard input and output. The server starts it when a model connects
  to `plugin://name`; a model can never choose what is run. Add a descriptor for the bridged instrument
  with `--drivers` to give it typed commands and measurements.

  ```toml
  [[plugin]]
  name    = "oven"
  command = ["python3", "/opt/bridges/oven.py"]
  ```

These instruments have no `*IDN?`, so a descriptor says how to identify them (`[identify]`). See
[docs/DRIVERS.md](docs/DRIVERS.md).

## Safety

An LLM turning on a 30 V output into your 3.3 V board is a real failure mode. Every command carries a
safety class, and the server decides before a byte reaches the wire:

| Class | Examples | Default | The operator can |
|---|---|---|---|
| `read` | measurements, queries, screenshots | allowed | |
| `configure` | ranges, timebase, trigger | allowed | limit argument values |
| `actuate` | output enable, source and generator levels, protection levels, preset recall, relay switching | denied | allow, or require confirmation; limit argument values |
| `dangerous` | calibration, firmware | always denied | |
| raw commands | anything sent through `raw` | denied | allow reads only, require confirmation for everything else, or allow all |

Driver-declared ranges (for example a maximum output voltage) are enforced regardless of what the model
asks for. Reading a value back is always classed `read`, even for an `actuate` command.

For `raw`, a read is a single SCPI query (a command ending in `?`), except the ones that act: self-test,
calibration and diagnostics. On serial-shell devices such as the NanoVNA a `?` means nothing to the
device, so only the driver's own read queries count as reads there.

A device rule selected by `address` applies to that endpoint however the address is spelled
(`localhost`, an IP, a `/dev/serial/by-id` link), and an endpoint that is connected cannot be opened a
second time. A serial number is the firmer selector: it follows the instrument to any port. With
operator limits in force, a command that loads a stored preset is refused, because its values cannot be
checked; and a limit that names a command a device's driver does not have is listed on that device as
`limits_not_applied`.

The operator sets the policy in a config file passed with `--config`:

```toml
# hardware-mcp.toml
[policy]
raw     = "queries"        # deny | queries | confirm | all
actuate = "deny"           # deny | confirm | allow

[policy.limits]            # by command id, for every device whose driver has the command
"timebase.scale" = { max = "1s" }

[[policy.device]]          # overrides for one instrument
serial  = "DP8C2345678"    # selected by serial, address and / or model: things a model cannot choose
actuate = "confirm"
limits  = { "source.voltage" = { max = "5.5V" }, "source.current" = { max = "500mA" } }

[[connect]]                # instruments to connect at startup
address = "tcp://192.168.1.60:5025"
alias   = "bench-psu"
```

### What connect can reach

The address given to `connect` comes from the model, and a model can be talked into things by text it
reads. Without a rule, `connect` would open a connection from your computer to any host and port, or
open any serial device. So an address must be known before it is connected:

- **Always reachable:** simulators, USB instruments (USBTMC, Ubertooth), configured plugins, and USB
  serial adapters that are plugged in.
- **Reachable once known:** a network host or other serial port that `discover` found, that is saved on
  the [bench](#name-your-devices) (`hardware-mcp bench add scope tcp://192.168.1.50`), that the config
  file connects at startup, or that the operator allowed.
- **Allowing more:** `--allow-connect 192.168.1.0/24` (or a host name, an IP address, a serial port), or
  in the config file `[policy] connect = ["192.168.1.0/24", "scope.lab"]`. `--allow-connect any` lifts
  the rule.

A refused address is not resolved and nothing is sent to it. Hosts are compared as written: an IP
address in an unusual spelling (`127.1`) is treated as a name and matches no network. Serial-style
addresses only take device nodes (`/dev/...`) and `COMn` ports, never other files. When something that
is not an instrument answers, its reply is not passed back to the model.

Discovery trusts a network announcement only about its sender: an instrument is listed at the address
its announcement came from, whatever addresses the announcement names. What instruments and
announcements say about themselves (names, serial numbers, error messages) is cut to a sensible length,
stripped of control and text-direction characters, and kept out of confirmation prompts.

- **Limits** are tighter bounds on a command's numeric argument than the instrument's own. A value outside
  them is refused before anything is sent. A device rule's limit that the driver cannot enforce (unknown
  command, wrong unit) refuses the connection instead of being silently ignored.
- **`confirm`** asks the person at the keyboard through MCP elicitation, showing the instrument and the
  exact message that will be sent. If the client cannot ask, the action is refused. Elicitation as
  implemented here works with MCP protocol revisions before 2026-07-28; on newer ones `confirm` currently
  behaves like `deny`.
- **Device rules are never selected by alias**, because the model chooses aliases.
- `restore` writes `actuate` settings only when they are allowed outright; it never asks.

## Quick start

Prebuilt binaries are attached to each [release](https://github.com/prototypeforge/hardware-mcp/releases)
:

| Platform | Archive |
|---|---|
| Linux, x86-64 | `hardware-mcp-<version>-x86_64-unknown-linux-musl.tar.gz` |
| Raspberry Pi 3 / 4 / 5 and Zero 2, 64-bit OS | `hardware-mcp-<version>-aarch64-unknown-linux-musl.tar.gz` |
| Raspberry Pi 2 and later, 32-bit OS | `hardware-mcp-<version>-armv7-unknown-linux-musleabihf.tar.gz` |
| macOS, Apple silicon | `hardware-mcp-<version>-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `hardware-mcp-<version>-x86_64-apple-darwin.tar.gz` |
| Windows, x86-64 | `hardware-mcp-<version>-x86_64-pc-windows-msvc.zip` |

The Linux binaries are static and do not depend on the system's C library. The original Raspberry Pi
and the Pi Zero / Zero W (ARMv6) are not built. On Linux, add yourself to the group that owns serial
ports (`dialout` on Raspberry Pi OS, Debian and Ubuntu) to reach USB serial instruments.

Or build from source (Rust 1.88 or newer; not yet on crates.io):

```sh
git clone https://github.com/prototypeforge/hardware-mcp
cd hardware-mcp
cargo build --release          # binary: target/release/hardware-mcp

hardware-mcp drivers           # list the driver library
hardware-mcp serve --sim dmm,scope   # MCP over stdio, with simulated instruments pre-connected
```

Claude Code:

```sh
claude mcp add hardware -- /path/to/hardware-mcp serve --sim dmm,scope
```

Most other MCP clients:

```json
{ "mcpServers": { "hardware": { "command": "/path/to/hardware-mcp", "args": ["serve", "--sim", "dmm,scope"] } } }
```

### Connect your AI client

`hardware-mcp setup` prints the steps for your client, with the real path of your binary filled in:

```sh
hardware-mcp setup                  # the clients it knows
hardware-mcp setup claude-desktop   # steps for one of them
hardware-mcp setup tunnel           # for clients that run in the cloud
```

| Vendor | On your machine | In the cloud (needs a tunnel) |
|---|---|---|
| Anthropic | Claude Code, Claude Desktop | claude.ai |
| OpenAI | Codex CLI, Codex IDE extension, ChatGPT desktop app | ChatGPT on the web |
| xAI | Grok Build | grok.com |
| Google | Gemini CLI, Antigravity | Gemini app |
| Microsoft / GitHub | VS Code with Copilot, Copilot CLI | Copilot Studio |
| Mistral, Perplexity | | Le Chat, Perplexity |
| Editors and terminals | Cursor, Windsurf / Devin Desktop, Cline, Continue, Zed, JetBrains, Kiro, Amazon Q CLI, Warp | |
| Local and open models | LM Studio, Goose, opencode, Open WebUI, Jan | |

The full guide is [docs/CLIENTS.md](docs/CLIENTS.md); the daemon's live view shows the same steps under
"Connect an AI client". Each entry follows the vendor's own documentation and says when it was read; none
has been tried against a real client by this project yet. A client in a vendor's cloud cannot see your
machine: it needs a public address, and the daemon lets a tunnel in only when it has a token.

Then ask the model to *measure the DC voltage*, or to *show what is on channel 1 of the scope*.

To use a real instrument, drop `--sim` and ask the model to connect to its address once; give it a name and
you will [not need the address again](#name-your-devices):

| Address | Transport |
|---|---|
| `tcp://192.168.1.50:5025` | SCPI over a LAN socket. The port is vendor-specific: 5025 is common, Rigol uses 5555 |
| `hislip://192.168.1.50` | HiSLIP (LXI). Port 4880 and sub-address `hislip0` unless given: `hislip://host:4880/hislip1` |
| `vxi11://192.168.1.50` | VXI-11 (LXI). Logical device `inst0` unless given: `vxi11://host/gpib0,5` |
| `usbtmc://1ab1:04ce` or `usbtmc://1ab1:04ce/SERIAL` | USB Test & Measurement Class, vendor and product id in hex (from `lsusb`) |
| `serial:///dev/ttyUSB0?baud=115200` | Serial port, 8N1. `serial://COM3?baud=9600` on Windows |
| `modbus:///dev/ttyUSB0?baud=115200&unit=1` | Modbus RTU on a serial port. `unit` is the device's Modbus address (default 1) |
| `modbus-tcp://192.168.1.70?unit=1` | Modbus TCP, port 502 unless given |
| `shell:///dev/ttyACM0` | A text shell on a serial port (classic NanoVNA: -H, -H4) |
| `dps150://COM12`, `ubertooth://`, `saleae://` and others | A device with a protocol of its own. How to write its address is on [its page](docs/devices) |
| `plugin://oven` | A bridge program defined in the config file |
| `sim://dmm`, `sim://scope`, `sim://psu`, `sim://vna` | Built-in simulators: multimeter, oscilloscope, Modbus power supply, shell network analyzer. Devices with [a page](docs/devices) of their own name theirs there |

On Linux, USB access needs permission to open the device; add a udev rule for your instrument or you will
get "permission denied". On Windows, an Ubertooth needs the WinUSB driver (not verified here).

`hardware-mcp discover` (or the `discover` tool) lists instruments that announce themselves on the local
network, USB test and measurement devices, an Ubertooth on USB and USB serial adapters, with the address
to connect to.

| Option | Meaning |
|---|---|
| `--sim dmm,scope,psu,vna` | Pre-connect simulated instruments |
| `--config <file>` | Policy, startup connections and bridge plugins, see [Safety](#safety) |
| `--allow-raw deny\|queries\|confirm\|all` | What the `raw` tool may send. Overrides the config file's default |
| `--allow-actuate[=deny\|confirm\|allow]` | Commands that energize or switch hardware. Bare flag means `allow`. Overrides the config file's default |
| `--allow-connect <target>` | Where `connect` may lead besides discovered and saved instruments: a host, an IP, a network (`192.168.1.0/24`), a serial port, or `any`. Repeatable. See [What connect can reach](#what-connect-can-reach) |
| `--record <dir>` | Record every session to a transcript file, see [Record and replay](#record-and-replay) |
| `--data-dir <dir>` | Where captures, sweeps, screenshots and snapshots are saved (also `HARDWARE_MCP_DATA`). Default: `hardware-mcp/data` in your own data directory, readable by you only. A directory other users can write to is refused |
| `--data-limit <MB>` | How much saved data is kept (default 1024, and at most 5000 files). The oldest saved files are removed to make room; `0` keeps everything |
| `--bench <file>` | The file with your [named devices](#name-your-devices). Default: `hardware-mcp/bench.toml` in your configuration directory |
| `--drivers <dir>` | Load additional driver descriptors; they override built-in ones with the same id |

### Name your devices

You should not have to recite an address every time. Tell the model once what a device is, and from then
on ask for it by name, or just by what it is:

> **You:** Connect to `nanovna2:///dev/ttyACM0`. Call it "vna": it is the LiteVNA on the RF bench, port 1
> goes to the antenna under test.<br>
> *(later, in a new conversation, after a restart)*<br>
> **You:** Sweep the antenna from 400 to 500 MHz with the VNA.

How it works:

- **Names and descriptions are saved** in a small file, `bench.toml`, in your configuration directory
  (`hardware-mcp bench path` prints where). The model saves a device with the `remember` tool when you name
  it; you can also do it yourself:

  ```sh
  hardware-mcp bench add vna nanovna2:///dev/ttyACM0 --description "LiteVNA on the RF bench, port 1 to the antenna under test"
  hardware-mcp bench list
  hardware-mcp bench remove vna
  ```

- **A saved device connects on first use.** Any tool accepts its name; nothing is connected until then, so
  an instrument that is switched off does not get in the way.
- **The kind of instrument is enough when there is only one.** "the VNA", "scope", "multimeter", "power
  supply" and similar words find the one device of that kind. With two of a kind the server does not guess:
  it lists them with their descriptions, and the model picks from what you said or asks you.
- **Descriptions are for the model.** `devices` returns them, so "measure the 3.3 V rail" can land on the
  meter you described as sitting on that rail.

```toml
# bench.toml
[[device]]
name = "vna"
address = "nanovna2:///dev/serial/by-id/usb-..."
description = "LiteVNA on the RF bench, port 1 to the antenna under test"
```

On Linux, `remember` saves a USB serial device by its `/dev/serial/by-id/...` link where there is one, so
the name still works when `/dev/ttyACM0` becomes `/dev/ttyACM1` after replugging. On Windows a COM port
number is saved as it is; Windows normally keeps it for the same device on the same USB port. Use `--bench
<file>` (or `HARDWARE_MCP_BENCH`) to keep the list somewhere else.

### Record and replay

`--record <dir>` writes one transcript per session: every operation asked for, every message exchanged with
the instrument, and every outcome, as readable text.

```text
@ {"channel":null,"op":"measure","quantity":"voltage_dc"}
> MEASure:VOLTage:DC?
< +3.30050836E0
> SYSTem:ERRor?
< +0,"No error"
= {"ok":{"overload":false,"quantity":"voltage_dc","unit":"V","value":3.30050836}}
```

`hardware-mcp replay <files or directories>` re-runs the operations against the recorded replies, without
the instrument, and fails if a driver would now send different messages or reach different results. A
transcript saved as `drivers/<vendor>/sessions/<name>.session` is replayed by the test suite, so one
recording on real hardware keeps that driver honest from then on. Transcripts contain the instrument's
serial number.

### Driver tools

```sh
hardware-mcp driver lint drivers/            # or no path: the whole built-in library
hardware-mcp driver coverage --sessions drivers/
hardware-mcp driver coverage --driver rigol.dp800 --reference dp800-commands.txt
```

`lint` checks that descriptors load, that every template fits the driver's protocol, and for habits that
make a driver unsafe or hard to trust (an output switch classed `configure`, an energizing command
without limits, missing notes). `--strict` fails on warnings too. `coverage` shows how many of a driver's
commands and measurements recorded sessions exercise; with `--reference` (a text file with the
instrument's SCPI commands, one per line, in the manual's notation) it lists the commands the driver does
not map. That makes "complete" a number instead of a claim.

### Daemon and live view

`serve` is one server for the one client that started it. Most instruments accept a single controller,
so two clients each running their own `serve` would fight over the bench. `daemon` is one long-running
process that owns the instruments and serves any number of clients:

```sh
hardware-mcp daemon --sim dmm,scope            # listens on 127.0.0.1:7878
claude mcp add --transport http hardware http://127.0.0.1:7878/mcp
```

It takes the same options as `serve` (`--config`, `--allow-raw`, `--allow-actuate`, `--record`,
`--data-dir`), plus `--listen` and `--token`. What one client connects, every client can use; the
safety policy applies to all of them alike.

Open `http://127.0.0.1:7878/` for the live view: the connected instruments with their identity, driver
and policy, the latest readings, and a running log of every operation, including what the policy refused.

![The live view: device cards with latest readings on the left, the activity log on the right](docs/assets/live-view.png)

The live view only watches. It has no controls, and nothing a browser can reach changes an instrument.

#### Virtual bench

`http://127.0.0.1:7878/bench` is a canvas you build yourself. "Add values" lists every connected device
with the values its driver offers; place the ones you want, and each becomes a tile showing the device,
the value's name, the current reading with its unit and a chart of its recent history. Mix devices freely: a
supply's output voltage next to a meter's reading and a scope's frequency.

![The virtual bench: tiles for a meter, a power supply and a scope, with the list of values to add on the left](docs/assets/virtual-bench.png)

- **Arrange:** drag a tile by its top bar, resize it at the corner, double-click its name to rename it,
  remove it with ✕. The arrow keys work too (Shift resizes, Delete removes).
- **Rate:** each tile is read every 0.5, 1, 2, 5 or 10 seconds. A hidden browser tab reads nothing.
- **Axes:** a chart shows the last 2 minutes, on a scale that fits the readings and ends on round
  numbers. The button under it sets the time shown (10 seconds to 1 hour) and the scale: a usual one
  for the unit, such as 0 to 5 V, or your own.
- **Zoom:** drag a chart sideways to look back, up or down to move its scale. Click a tile first and the
  wheel zooms the time, with Shift or over the scale the values. A double-click returns to now and to
  the automatic scale.
- **Kept:** the layout, with the axes you set, is saved by the daemon next to your saved devices
  (`virtual-bench.json`), so it is the same in every browser. A tile whose device is away stays and
  resumes when it is back.
- **Data:** "CSV" on a tile downloads the readings it has collected: those of the last hour, since the
  page was opened. The daemon stores no readings, so a reloaded page starts anew.
- **Read-only:** the bench reads values and sets nothing. It can read only what a driver marks
  `dashboard`, which its author has declared safe to read repeatedly; see
  [docs/DRIVERS.md](docs/DRIVERS.md#values-for-the-virtual-bench-dashboard). Bench reads do not appear
  in the activity log, and with `--record` they are part of the transcript like any other exchange.

| Path | What |
|---|---|
| `/mcp` | MCP over streamable HTTP |
| `/` | the live view, one self-contained page (no internet needed) |
| `/api/state` | connected devices and server facts, JSON |
| `/api/events` | recent and live events as server-sent events; resumes after `Last-Event-ID` |
| `/api/clients` | setup instructions for each AI client, filled in for this daemon |
| `/bench` | the virtual bench, one self-contained page |
| `/api/bench/values` | what each connected device offers to the bench, JSON |
| `/api/bench/read?device=&value=&channel=` | one value, read from the instrument |
| `/api/bench/layout` | the saved canvas: `GET` reads it, `PUT` replaces it |
| `/healthz` | `ok`, for supervisors; never needs a token |

Who is let in:

- By default the daemon listens on the loopback interface only. Requests must be addressed to
  `localhost`, `127.0.0.1` or `[::1]`, and requests carrying another site's `Origin` are refused, so a
  web page open in your browser cannot reach the instruments.
- A tunnel or proxy (for a client in the cloud) is let in only when a token is set. Without one, a
  request under another host name, or one carrying a proxy's forwarding headers, is refused.
- To listen on another interface you must set a token of at least 16 characters (`--token` or the
  `HARDWARE_MCP_TOKEN` variable); the daemon refuses to start without one. Clients send
  `Authorization: Bearer <token>`; the live view takes `?token=<token>`.
- The daemon speaks plain HTTP. On a network you do not fully trust, put it behind a TLS-terminating
  proxy or an SSH tunnel: the token and everything the instruments say travel unencrypted.

### What works today

| Area | State |
|---|---|
| Transports | TCP socket, HiSLIP, VXI-11, USBTMC, USB vendor requests (Ubertooth), serial port, simulator. Text messages and IEEE 488.2 binary blocks on all of them. Bridge plugins for everything else |
| Discovery | mDNS for the LXI service types, USB test and measurement devices, Ubertooth on USB, USB serial adapters |
| Protocol | SCPI: identification, queries, block data, error queue handling. Modbus RTU and TCP (holding and input registers). Serial shells |
| Drivers | Descriptor format with identity matching (by `*IDN?` or by declared queries), channels, typed commands, measure / waveform / sweep / spectrum / screenshot / print capabilities |
| Tools | `discover`, `connect`, `disconnect`, `devices`, `remember`, `forget`, `describe`, `search_commands`, `invoke`, `sequence`, `measure`, `capture`, `sweep`, `spectrum`, `screenshot`, `print_label`, `snapshot`, `restore`, `raw` |
| Driver tools | `driver lint`, `driver coverage` |
| Daemon | MCP over streamable HTTP for several clients sharing one bench; event stream; read-only live view; host, origin and token checks |
| Resources | Saved captures, sweeps, spectrum scans, screenshots and snapshots, and the device list |
| Safety | Safety class per command; config file with global defaults, per-device rules and argument limits; confirmation through elicitation; `dangerous` always denied |
| Record / replay | Session transcripts, replay without hardware, stored transcripts replayed in CI |
| Simulators | Multimeter and two-channel oscilloscope, reachable in-process and over raw TCP, HiSLIP and VXI-11; a Modbus power supply with a resistive load (RTU and TCP); a network analyzer with a NanoVNA-style shell measuring a band-pass filter, and one speaking the NanoVNA V2 binary protocol; an Ubertooth One hearing a Wi-Fi network and a Bluetooth advertiser |

What has **not** been exercised on real hardware:

- Rigol DS1000Z, DP800 and DG1000Z, Keysight Truevolt and Riden RD60xx. The NanoVNA and LiteVNA
  drivers have been run on the real devices, but no recorded session from them is in the repository yet,
  so CI still tests those two against simulators only;
- the Ubertooth One driver and the USB vendor-request layer under it. They were written from the
  Ubertooth firmware and host library sources and have only talked to this project's own simulated
  device;
- Modbus against a real device. It has only talked to this project's own
  simulator, which was written from the same understanding of the protocol as the client;
- HiSLIP and VXI-11. Their message layouts and constants were checked against the IVI-6.1 specification
  and the pyvisa-py and python-vxi11 implementations, but they have only talked to this project's own
  simulated servers;
- the USB layer below the USBTMC framing, and USB and mDNS discovery on a real bus and network;
- confirmation prompts in a real MCP client (the tests answer them with a scripted client), and
  confirmation prompts over HTTP at all;
- the daemon with a real MCP client. The tests speak the HTTP transport with a plain HTTP client, and the
  live view was checked in headless Chromium only.

Not implemented: HiSLIP and VXI-11 locking, service requests and device clear; HiSLIP 2.0 encryption;
mDNS on more than the default network interface; GPIB; Modbus coils and discrete inputs; class-level
tools for power supplies and generators beyond `measure` (their functions are device commands);
discovery of Modbus and shell devices (connect to them by address); TLS in the daemon; controls in
the live view (it is read-only by design for now); calibration (error correction) of NanoVNA V2 and
LiteVNA sweeps, which those devices leave to the host; Bluetooth sniffing with the Ubertooth (only its
spectrum scan and settings are mapped), and anything that makes it transmit, which is left out on purpose.

## Repository layout

```text
crates/
  hwmcp-core        shared types: quantities & units, errors, capability traits
  hwmcp-transport   TCP, HiSLIP, VXI-11, USBTMC, serial
  hwmcp-protocol    SCPI / IEEE 488.2, Modbus RTU / TCP, serial shells
  hwmcp-driver      descriptor format, loader, registry, identity matching
  hwmcp-discovery   mDNS, USB and serial port discovery
  hwmcp-devices     devices with a protocol of their own, one folder each: adapter, simulator, tests
  hwmcp-session     device actors, session manager, safety policy, transcripts, snapshot / restore, bridge plugins
  hwmcp-sim         simulated instruments, in-process and as TCP / HiSLIP / VXI-11 / Modbus TCP servers
  hwmcp-server      MCP frontend, driver lint and coverage, and the `hardware-mcp` binary
drivers/            the driver library: one descriptor per product, and recorded sessions
docs/               architecture and its decision records (adr/), driver guide, one page per device (devices/)
changelog.d/        changelog entries, one file each, until a release collects them
```

The core is a library; the MCP server is just one frontend on top of it. The daemon's live view is a
second one, attached to the same sessions without touching drivers or transports.

## Development

Everything runs without hardware, against simulated and scripted instruments.

| Command | What it does |
|---|---|
| `scripts/build.sh [--release]` | Build the workspace |
| `scripts/test.sh [cargo test args]` | Run the test battery, e.g. `scripts/test.sh -p hwmcp-driver` or `scripts/test.sh overload` |
| `scripts/smoke.sh` | Build the release binary, then through the real MCP stdio interface: read a voltage, capture a waveform, drive the Modbus supply, sweep the analyzer, use a bridge plugin, hit the policy, list resources, replay the recorded sessions and lint the driver library. Then start the daemon and share a device between two HTTP clients (needs `curl`) |
| `scripts/fmt.sh [--check]` | Format all Rust code. `cargo fmt` alone misses the device adapters |
| `scripts/changelog.sh collect`, `scripts/support-table.sh` | Before a release: collect `changelog.d/` into the changelog, and the device pages into the support table |
| `scripts/check.sh` | Format check, clippy, tests and smoke test. This is exactly what CI runs |
| `scripts/package.sh [target]` | Build a release binary for one target and pack it into `dist/`, as the `Release` workflow does for every platform |

`make build`, `make release`, `make test`, `make smoke` and `make check` wrap the same scripts.

The tests are layered like the code:

| Suite | Covers |
|---|---|
| `hwmcp-transport/tests/tcp.rs` | Real sockets: framing, split and merged packets, binary blocks, timeouts, dropped and refused connections |
| `hwmcp-transport/tests/serial.rs` | The serial transport over a pseudo-terminal pair |
| `hwmcp-transport/tests/usbtmc.rs` | USBTMC framing against a simulated device: tags, padding, multi-transfer responses |
| `hwmcp-transport/tests/hislip.rs` | HiSLIP against a scripted peer: handshake, message ids, fragmentation, stale answers after a timeout, error reports |
| `hwmcp-discovery/tests/discover.rs` | mDNS discovery against a fake responder; a full search on the test machine. The DNS parser is unit-tested with truncated and hostile packets |
| `hwmcp-protocol/tests/client.rs` | SCPI client against a scripted transport: queries, blocks, identification, error queue |
| `hwmcp-driver/tests/library.rs` | Every descriptor in `drivers/`: valid, built in, unique ids, no two drivers claiming one instrument |
| `hwmcp-driver/tests/protocols.rs` | Descriptors for non-SCPI instruments: identification rules, shell settings, sweep limits and decoding |
| `hwmcp-devices/tests/adapters.rs` | What must hold for every adapter: unique schemes, protocols, models and USB ids, a simulator, a descriptor, addresses that read back the same |
| `hwmcp-devices/tests/<device>.rs` | Each device through a whole session, against its simulator: addresses, commands, policy, record and replay |
| `hwmcp-devices/tests/nanovna_v2_protocol.rs` | The NanoVNA V2 / LiteVNA adapter on the wire: handshake, exact opcodes, records out of order, batched reads, incomplete sweeps, a classic NanoVNA on the port |
| `hwmcp-devices/src/devices/ubertooth/facade.rs` (unit tests) | The Ubertooth adapter against a scripted USB device: request numbers and value fields, big-endian scan packets, whole passes only, keep-alives, a scan that dies or is refused is still stopped, and that no transmit request can be sent |
| `hwmcp-sim/tests/facades.rs` | Modbus and shell adapters on the wire: frames, damaged, late and misdirected responses, exceptions, devices that are not the expected shell |
| `hwmcp-driver/tests/commands.rs` | Command model: argument validation, rendering, response parsing, search, descriptor mistakes |
| `hwmcp-session/tests/drivers.rs` | Conformance: every measurement, every command in every form and every capture sequence of every driver, checking the exact messages sent; simulators against their descriptors |
| `hwmcp-session/tests/instruments.rs` | Settings, actions, waveforms and screenshots in-process and over TCP; safety policy |
| `hwmcp-session/tests/robustness.rs` | Overload, garbage replies, silent or disconnecting instruments, 200 concurrent requests |
| `hwmcp-session/tests/sessions.rs` | Connect, measure, aliases, raw-access policy |
| `hwmcp-session/tests/policy.rs` | Config parsing, device rule selection, operator limits, confirmation: approved, declined, unavailable |
| `hwmcp-session/tests/lan.rs` | Whole sessions over HiSLIP and VXI-11 against the simulated servers, with fragmented messages; refusals and unreachable hosts |
| `hwmcp-session/tests/breadth.rs` | The Modbus supply and the shell analyzer end to end: identification, setpoints, load behavior, protection, sweeps, policy and limits, Modbus TCP, record / replay, bridge plugins |
| `hwmcp-session/tests/transcripts.rs` | Recording, replay, drift detection, snapshot / restore; replays every transcript stored in `drivers/` |
| `hwmcp-server/tests/daemon.rs` | The real binary as a daemon: clients sharing and concurrently using the bench over HTTP, the event stream and its resume, the live view page, forged-request refusals, tokens |
| `hwmcp-server/tests/stdio.rs`, `cli.rs` | The real binary: MCP over stdio, tool schemas and safety hints, confirmation prompts, config file, resources, snapshot / restore, record and replay, command line |

A new descriptor dropped into `drivers/` is picked up by the library and conformance suites automatically.
Each descriptor lists sample identities (`idn_examples`) that the loader and the tests check.
`hardware-mcp driver lint` runs as part of the smoke test, so a descriptor with a warning fails CI.
A transcript dropped into `drivers/<vendor>/sessions/` is replayed automatically as well.

## Roadmap

What each release changed is in the [changelog](CHANGELOG.md). To report a security problem, see [SECURITY.md](SECURITY.md).

- [x] **M0 — Walking skeleton.** Workspace, core types, TCP SCPI transport, generic SCPI driver, simulator,
      MCP server with `connect` / `devices` / `measure` / `raw`.
- [x] **M1 — Real bench.** USBTMC and serial, typed command model, first DMM and scope drivers,
      `describe` / `search_commands` / `invoke`, waveform `capture` and `screenshot`.
      Open: verification of the drivers and the USB layer on real instruments.
- [x] **M2 — Trust.** Per-device policy, confirmations, operator limits, discovery (mDNS / LXI / USB),
      HiSLIP and VXI-11, record / replay tests for drivers, MCP resources, setup snapshot / restore.
      Open: HiSLIP, VXI-11 and discovery on real instruments; confirmations on MCP 2026-07-28 and later.
- [x] **M3 — Breadth.** Modbus (RTU and TCP) and serial-shell instruments, power supply, generator and
      network analyzer drivers, frequency `sweep` with Touchstone output, driver lint and coverage tools,
      bridge plugins for other protocols.
      Open: all of these on real hardware except the NanoVNA and LiteVNA; class-level tools for power supplies and generators.
- [x] **M4 — Daemon and GUI.** Long-running daemon over HTTP shared by several clients, event stream,
      read-only live view in the browser.
      Open: a real MCP client against the daemon; controls in the live view; TLS.
- [x] **Ubertooth One.** USB vendor-request transport, a receive-only adapter, the `spectrum` tool and
      capability for spectrum analyzers and scanning receivers.
      Open: the real device; Bluetooth sniffing.

## Contributing

The most valuable contribution is a **definition for the instrument on your desk**. Support for a device is
a TOML descriptor, not Rust code, and a descriptor plus a recorded session transcript is enough for CI to
keep it working without the hardware. Three ways to help, easiest first:

- **Request a device.** Open a
  [device request](https://github.com/prototypeforge/hardware-mcp/issues/new?template=device-request.yml)
  with the model, how it connects and a link to its programming manual.
- **Record a session.** If you own an instrument with an `untested` driver, run
  `hardware-mcp serve --record ./sessions` and send the transcript. It shows exactly where the driver is
  wrong and then becomes its permanent test.
- **Add a definition.** The [driver authoring guide](docs/DRIVERS.md) walks through writing a descriptor and
  checking it with `hardware-mcp driver lint`. A partial driver that says what it leaves out is welcome.

A device is a set of new files; adding one edits neither the core nor another device.
[CONTRIBUTING.md](CONTRIBUTING.md) lists the files, and the
[architecture decision records](docs/adr/README.md) say why.

## Prior art

[PyVISA](https://github.com/pyvisa/pyvisa), the [IVI Foundation](https://www.ivifoundation.org) instrument
classes, [sigrok](https://sigrok.org) and [lxi-tools](https://github.com/lxi-tools/lxi-tools) all shaped
this design. `hardware-mcp` differs in being built for model-driven use: self-describing, searchable,
unit-aware and policy-gated.

## License

Released under the [MIT License](LICENSE).
