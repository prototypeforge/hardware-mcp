# hardware-mcp

**Give AI models hands on the lab bench.**
An [MCP](https://modelcontextprotocol.io) server, written in Rust, that connects LLMs to test & measurement
instruments: oscilloscopes, multimeters, VNAs, power supplies, signal generators, spectrum analyzers and more.

> **Status: pre-alpha.** Milestone M0 works today: SCPI instruments over a TCP socket, a simulated
> multimeter, and the `connect` / `disconnect` / `devices` / `measure` / `raw` tools. Everything else on this
> page describes the design being built towards; see [what works today](#what-works-today) and the
> [roadmap](#roadmap).

```text
You:    What's the voltage on the 3V3 rail right now?

Claude: → devices()                      1 device: "bench-dmm" (Keysight 34465A, DMM)
        → measure(device="bench-dmm", quantity="voltage_dc")
          { "value": 3.2987, "unit": "V", "range": 10, "nplc": 10 }

        The 3V3 rail reads 3.299 V, about 0.04 % under nominal.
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
| `discover` | Scan buses for instruments, report identity and matching driver |
| `connect` / `disconnect` | Open or close a session, optionally under an alias (`"bench-dmm"`) |
| `devices` | List connected devices, their class and health |
| `describe` | Capability tree of a device: channels, subsystems, supported quantities |
| `search_commands` | Find device commands by keyword (`"trigger holdoff"`) |
| `invoke` | Run one or a batch of device commands with typed, unit-aware, range-checked arguments |
| `measure` | Class-level measurement (DMM reading, scope auto-measurement, PSU readback) |
| `capture` | Acquire bulk data: waveform, trace, S-parameters. Returns a summary plus a resource link |
| `screenshot` | Grab the instrument display as an image |
| `snapshot` / `restore` | Save and restore the full instrument setup |
| `raw` | Escape hatch, policy-gated |

Bulk data (waveforms, traces, Touchstone files) is published as **MCP resources** and files on disk, never
pasted into the conversation; the tool result carries statistics and a downsampled preview.

## Drivers

A driver is a **declarative descriptor**: a data file that maps an instrument's functions to typed,
documented commands. No Rust needed for the common (SCPI) case.

The example below shows the target format (M1). Today's format v0 covers the `[driver]`, `[[match]]` and
`[[capability.measure]]` parts; see [`drivers/`](drivers) for working descriptors.

```toml
# drivers/rigol/ds1000z.toml (excerpt)
[driver]
id      = "rigol.ds1000z"
class   = ["oscilloscope"]
protocol = "scpi"

[[match]]
idn = { manufacturer = "RIGOL TECHNOLOGIES", model = "DS1[01]\\d4Z.*" }

[topology]
channel = { count = 4, scpi = "CHANnel{n}" }

[[command]]
id     = "channel.scale"
doc    = "Vertical scale of an analog channel."
args   = [{ name = "channel", type = "channel" },
          { name = "value", type = "quantity", unit = "V/div", min = "1mV", max = "10V" }]
set    = ":{channel}:SCALe {value}"
get    = ":{channel}:SCALe?"
safety = "configure"

[[capability.measure]]
quantity = "voltage_pp"
query    = ":MEASure:ITEM? VPP,{channel}"
```

Instruments that are not SCPI (Modbus power supplies, serial-shell devices like the NanoVNA, binary
handheld-DMM protocols) are covered by protocol adapters or, where data files are not enough, by a
Rust driver implementing the same trait. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#drivers).

### Planned device support

| Class | First targets | Protocol |
|---|---|---|
| Multimeter | Keysight 344xxA, Siglent SDM3000 | SCPI |
| Oscilloscope | Rigol DS1000Z / MSO5000, Siglent SDS | SCPI |
| Power supply | Rigol DP800, Riden RD60xx | SCPI, Modbus |
| VNA | NanoVNA, LibreVNA | serial shell, SCPI |
| Signal generator | Siglent SDG, Rigol DG | SCPI |
| Anything else with `*IDN?` | generic SCPI driver (tier 3 + IEEE 488.2 common commands) | SCPI |

The first targets are a proposal and will follow whatever hardware contributors actually have on the bench.

## Safety

An LLM turning on a 30 V output into your 3.3 V board is a real failure mode. Every command carries a
safety class, and a policy file decides what happens:

| Class | Examples | Default |
|---|---|---|
| `read` | measurements, queries, screenshots | allowed |
| `configure` | ranges, timebase, trigger | allowed |
| `actuate` | output enable, source level, relay switching | ask the user (MCP elicitation) |
| `dangerous` | calibration, firmware, factory reset, raw writes | denied |

```toml
# hardware-mcp.toml
[policy.device."bench-psu"]
actuate = "confirm"
limits  = { "source.voltage" = { max = "5.5V" }, "source.current" = { max = "500mA" } }
```

Limits are enforced by the server before a byte reaches the wire, independent of what the model asks for.

## Quick start

Not yet published to crates.io; build from source (Rust 1.88 or newer):

```sh
git clone https://github.com/prototypeforge/hardware-mcp
cd hardware-mcp
cargo build --release          # binary: target/release/hardware-mcp

hardware-mcp drivers           # list the driver library
hardware-mcp serve --sim dmm   # MCP over stdio, with a simulated multimeter pre-connected
```

Claude Code:

```sh
claude mcp add hardware -- /path/to/hardware-mcp serve --sim dmm
```

Any other MCP client:

```json
{ "mcpServers": { "hardware": { "command": "/path/to/hardware-mcp", "args": ["serve", "--sim", "dmm"] } } }
```

Then ask the model to *measure the DC voltage*. To use a real instrument, ask it to connect to
`tcp://<instrument-ip>:5025` (the port is vendor-specific; 5025 is common, Rigol uses 5555).

| Option | Meaning |
|---|---|
| `--sim dmm` | Pre-connect a simulated instrument |
| `--allow-raw deny\|queries\|all` | What the `raw` tool may send. Default `deny` |
| `--drivers <dir>` | Load additional driver descriptors; they override built-in ones with the same id |

### What works today

| Area | State |
|---|---|
| Transports | Raw TCP socket (`tcp://host[:port]`), simulator (`sim://dmm`) |
| Protocol | SCPI text messages, `*IDN?` identification, error queue handling |
| Drivers | Descriptor format v0 (identity matching + `measure`). Shipped: simulated DMM, Keysight Truevolt 3446xA (written from documentation, **not yet verified on hardware**), generic SCPI fallback |
| Tools | `connect`, `disconnect`, `devices`, `measure`, `raw` |
| Safety | `raw` is denied by default; `--allow-raw queries` permits single queries only |
| Not yet | USBTMC, serial, discovery, `invoke` / `search_commands`, waveform capture, per-command safety policy |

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
| `scripts/smoke.sh` | Build the release binary and read a voltage through the real MCP stdio interface |
| `scripts/check.sh` | Format check, clippy, tests and smoke test. This is exactly what CI runs |

`make build`, `make release`, `make test`, `make smoke` and `make check` wrap the same scripts.

The tests are layered like the code:

| Suite | Covers |
|---|---|
| `hwmcp-transport/tests/tcp.rs` | Framing, split and merged packets, timeouts, dropped and refused connections on a real socket |
| `hwmcp-protocol/tests/client.rs` | SCPI client against a scripted transport: queries, identification, error queue |
| `hwmcp-driver/tests/library.rs` | Every descriptor in `drivers/`: valid, built in, unique ids, no two drivers claiming one instrument |
| `hwmcp-session/tests/drivers.rs` | Conformance: each driver measures every quantity it declares, sending exactly the declared commands |
| `hwmcp-session/tests/robustness.rs` | Overload, garbage replies, silent or disconnecting instruments, 200 concurrent requests |
| `hwmcp-session/tests/sessions.rs` | Connect, measure, aliases, raw-access policy |
| `hwmcp-server/tests/stdio.rs`, `cli.rs` | The real binary: MCP over stdio, tool schemas and safety hints, command line |

A new descriptor dropped into `drivers/` is picked up by the library and conformance suites automatically.
Each descriptor lists sample `*IDN?` responses (`idn_examples`) that the loader and the tests check.

## Roadmap

- [x] **M0 — Walking skeleton.** Workspace, core types, TCP SCPI transport, generic SCPI driver, simulator,
      MCP server with `connect` / `devices` / `measure` / `raw`.
- [ ] **M1 — Real bench.** USBTMC and serial, descriptor format v0, first DMM and scope drivers,
      `describe` / `search_commands` / `invoke`, waveform `capture` and `screenshot`.
- [ ] **M2 — Trust.** Safety policy, confirmations, limits, discovery (mDNS / LXI / USB), HiSLIP and VXI-11,
      record / replay tests for drivers.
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
