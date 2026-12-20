# hardware-mcp

**Give AI models hands on the lab bench.**
An [MCP](https://modelcontextprotocol.io) server, written in Rust, that connects LLMs to test & measurement
instruments: oscilloscopes, multimeters, VNAs, power supplies, signal generators, spectrum analyzers and more.

> **Status: pre-alpha.** Milestones M0 and M1 are implemented and tested against simulated instruments:
> LAN, USB and serial transports, a typed command model, measurements, waveform capture and screenshots.
> **No driver has been verified on real hardware yet.** See [what works today](#what-works-today) and the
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
(or a script, or later a GUI) can use:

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
| `connect` / `disconnect` | Open or close a session, optionally under an alias (`"bench-dmm"`) |
| `devices` | List connected devices with class, measurable quantities and capabilities |
| `describe` | Overview of one device: channels, capabilities, commands grouped by area |
| `search_commands` | Find device commands by keyword (`"trigger holdoff"`), with argument types, units and ranges |
| `invoke` | Run one device command: set a value, read it back, or execute an action. Arguments are typed, unit-aware (`"200mV"`) and range-checked before anything is sent |
| `measure` | Class-level measurement (DMM reading, scope auto-measurement) |
| `capture` | Acquire a waveform. Saves all samples to a CSV file, returns statistics and a short preview |
| `screenshot` | Grab the instrument display as an image |
| `raw` | Escape hatch, policy-gated |
| `discover`, `snapshot` / `restore` | *Planned*: bus scan; save and restore the full instrument setup |

Bulk data never goes into the conversation: `capture` and `screenshot` write files and return a summary.
Publishing them as MCP resources as well is *planned*.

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
status   = "untested"            # verified | untested | simulated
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
types are `quantity`, `int`, `bool`, `enum`, `string` and `channel`. Which arguments a call supplies
decides the operation: all of `set`'s placeholders set the value, only `get`'s read it back.
The loader rejects inconsistent descriptors, and every command of every descriptor is exercised by the
test suite against a scripted instrument.

Instruments that are not SCPI (Modbus power supplies, serial-shell devices like the NanoVNA, binary
handheld-DMM protocols) are covered by protocol adapters or, where data files are not enough, by a
Rust driver implementing the same trait. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#drivers).

### Device support

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `rigol.ds1000z` | Rigol DS1054Z, DS1074Z, DS1104Z, -S, Plus, MSO1000Z | untested on hardware | channels, timebase, edge trigger, acquisition, 18 measurements, waveform capture, screenshot |
| `keysight.truevolt` | Keysight 34460A, 34461A, 34465A, 34470A | untested on hardware | 9 measurement functions, DC voltage configuration, ranges, triggering, display text |
| `generic.scpi` | anything that answers `*IDN?` | n/a | identification and policy-gated `raw` only |
| `sim.dmm`, `sim.scope` | built-in simulators | simulated | everything their descriptors declare |

"Untested on hardware" means written from the manufacturer's programming guide and checked for internal
consistency, but never run against the real instrument. Reports and recorded sessions are very welcome.

*Planned*: more multimeters and scopes (Siglent), power supplies (Rigol DP800, Riden RD60xx over Modbus),
VNAs (NanoVNA, LibreVNA), signal generators. The order follows the hardware contributors have on the bench.

## Safety

An LLM turning on a 30 V output into your 3.3 V board is a real failure mode. Every command carries a
safety class, and the server decides before a byte reaches the wire:

| Class | Examples | Today |
|---|---|---|
| `read` | measurements, queries, screenshots | allowed |
| `configure` | ranges, timebase, trigger | allowed |
| `actuate` | output enable, source level, relay switching | denied unless started with `--allow-actuate` |
| `dangerous` | calibration, firmware, protection settings | always denied |
| raw commands | anything sent through `raw` | denied unless started with `--allow-raw` |

Driver-declared ranges (for example a maximum output voltage) are enforced regardless of what the model
asks for. Reading a value back is always classed `read`, even for an `actuate` command.

*Planned (M2)*: per-device rules and operator-defined limits in a config file, and asking the user for
confirmation through MCP elicitation instead of a blanket flag:

```toml
# hardware-mcp.toml (planned)
[policy.device."bench-psu"]
actuate = "confirm"
limits  = { "source.voltage" = { max = "5.5V" }, "source.current" = { max = "500mA" } }
```

## Quick start

Not yet published to crates.io; build from source (Rust 1.88 or newer):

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

Any other MCP client:

```json
{ "mcpServers": { "hardware": { "command": "/path/to/hardware-mcp", "args": ["serve", "--sim", "dmm,scope"] } } }
```

Then ask the model to *measure the DC voltage*, or to *show what is on channel 1 of the scope*.

To use a real instrument, drop `--sim` and ask the model to connect to its address:

| Address | Transport |
|---|---|
| `tcp://192.168.1.50:5025` | SCPI over a LAN socket. The port is vendor-specific: 5025 is common, Rigol uses 5555 |
| `usbtmc://1ab1:04ce` or `usbtmc://1ab1:04ce/SERIAL` | USB Test & Measurement Class, vendor and product id in hex (from `lsusb`) |
| `serial:///dev/ttyUSB0?baud=115200` | Serial port, 8N1. `serial://COM3?baud=9600` on Windows |
| `sim://dmm`, `sim://scope` | Built-in simulators |

On Linux, USB access needs permission to open the device; add a udev rule for your instrument or you will
get "permission denied".

| Option | Meaning |
|---|---|
| `--sim dmm,scope` | Pre-connect simulated instruments |
| `--allow-raw deny\|queries\|all` | What the `raw` tool may send. Default `deny` |
| `--allow-actuate` | Allow commands that energize or switch hardware. Default off |
| `--data-dir <dir>` | Where captures and screenshots are saved. Default: `hardware-mcp` in the system temp directory |
| `--drivers <dir>` | Load additional driver descriptors; they override built-in ones with the same id |

### What works today

| Area | State |
|---|---|
| Transports | TCP socket, USBTMC, serial port, simulator. Text messages and IEEE 488.2 binary blocks on all of them |
| Protocol | SCPI: identification, queries, block data, error queue handling |
| Drivers | Descriptor format with identity matching, channels, typed commands, measure / waveform / screenshot capabilities |
| Tools | `connect`, `disconnect`, `devices`, `describe`, `search_commands`, `invoke`, `measure`, `capture`, `screenshot`, `raw` |
| Safety | Safety class per command; `actuate` and `raw` off by default; `dangerous` always denied |
| Simulators | Multimeter (ranges, integration time, overload) and two-channel oscilloscope (settings, measurements, waveforms, rendered screen) |

What has **not** been exercised on real hardware: the two instrument drivers, and the USB layer that sits
below the USBTMC framing (the framing itself is tested against a simulated device, serial against a
pseudo-terminal, TCP against real sockets).

Not yet: discovery, HiSLIP / VXI-11 / GPIB, per-device policy and confirmations, MCP resources, setup
snapshot / restore, non-SCPI protocols.

## Repository layout

```text
crates/
  hwmcp-core        shared types: quantities & units, errors, capability traits
  hwmcp-transport   USBTMC, TCP, HiSLIP, VXI-11, serial, GPIB adapters
  hwmcp-protocol    SCPI / IEEE 488.2, Modbus
  hwmcp-driver      descriptor format, loader, registry, identity matching
  hwmcp-session     device actors, session manager, safety policy, event bus
  hwmcp-sim         simulated instruments, record / replay
  hwmcp-server      MCP frontend and the `hardware-mcp` binary
drivers/            the driver library (descriptors), one folder per vendor
docs/               architecture, driver authoring guide
```

The core is a library; the MCP server is just one frontend on top of it. A GUI can later attach to the
same sessions without touching drivers or transports.

## Development

Everything runs without hardware, against simulated and scripted instruments.

| Command | What it does |
|---|---|
| `scripts/build.sh [--release]` | Build the workspace |
| `scripts/test.sh [cargo test args]` | Run the test battery, e.g. `scripts/test.sh -p hwmcp-driver` or `scripts/test.sh overload` |
| `scripts/smoke.sh` | Build the release binary, then read a voltage and capture a waveform through the real MCP stdio interface |
| `scripts/check.sh` | Format check, clippy, tests and smoke test. This is exactly what CI runs |

`make build`, `make release`, `make test`, `make smoke` and `make check` wrap the same scripts.

The tests are layered like the code:

| Suite | Covers |
|---|---|
| `hwmcp-transport/tests/tcp.rs` | Real sockets: framing, split and merged packets, binary blocks, timeouts, dropped and refused connections |
| `hwmcp-transport/tests/serial.rs` | The serial transport over a pseudo-terminal pair |
| `hwmcp-transport/tests/usbtmc.rs` | USBTMC framing against a simulated device: tags, padding, multi-transfer responses |
| `hwmcp-protocol/tests/client.rs` | SCPI client against a scripted transport: queries, blocks, identification, error queue |
| `hwmcp-driver/tests/library.rs` | Every descriptor in `drivers/`: valid, built in, unique ids, no two drivers claiming one instrument |
| `hwmcp-driver/tests/commands.rs` | Command model: argument validation, rendering, response parsing, search, descriptor mistakes |
| `hwmcp-session/tests/drivers.rs` | Conformance: every measurement, every command in every form and every capture sequence of every driver, checking the exact messages sent; simulators against their descriptors |
| `hwmcp-session/tests/instruments.rs` | Settings, actions, waveforms and screenshots in-process and over TCP; safety policy |
| `hwmcp-session/tests/robustness.rs` | Overload, garbage replies, silent or disconnecting instruments, 200 concurrent requests |
| `hwmcp-session/tests/sessions.rs` | Connect, measure, aliases, raw-access policy |
| `hwmcp-server/tests/stdio.rs`, `cli.rs` | The real binary: MCP over stdio, tool schemas and safety hints, files written, command line |

A new descriptor dropped into `drivers/` is picked up by the library and conformance suites automatically.
Each descriptor lists sample `*IDN?` responses (`idn_examples`) that the loader and the tests check.

## Roadmap

- [x] **M0 — Walking skeleton.** Workspace, core types, TCP SCPI transport, generic SCPI driver, simulator,
      MCP server with `connect` / `devices` / `measure` / `raw`.
- [x] **M1 — Real bench.** USBTMC and serial, typed command model, first DMM and scope drivers,
      `describe` / `search_commands` / `invoke`, waveform `capture` and `screenshot`.
      Open: verification of the drivers and the USB layer on real instruments.
- [ ] **M2 — Trust.** Per-device policy, confirmations, operator limits, discovery (mDNS / LXI / USB),
      HiSLIP and VXI-11, record / replay tests for drivers, MCP resources, setup snapshot / restore.
- [ ] **M3 — Breadth.** Modbus and non-SCPI devices, PSU / VNA / generator classes, driver lint and
      coverage tooling, plugin drivers.
- [ ] **M4 — Daemon and GUI.** Long-running daemon over HTTP shared by several clients, live device view.

## Contributing

The most valuable contribution is a **driver for the instrument on your desk**. A descriptor plus a recorded
session transcript is enough for CI to keep it working without the hardware. A driver authoring guide will
land with milestone M1. Until then, issues with design feedback are very welcome.

## Prior art

[PyVISA](https://github.com/pyvisa/pyvisa), the [IVI Foundation](https://www.ivifoundation.org) instrument
classes, [sigrok](https://sigrok.org) and [lxi-tools](https://github.com/lxi-tools/lxi-tools) all shaped
this design. `hardware-mcp` differs in being built for model-driven use: self-describing, searchable,
unit-aware and policy-gated.

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
