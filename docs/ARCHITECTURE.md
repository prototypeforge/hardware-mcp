# Architecture

This document describes the intended design of `hardware-mcp`. It is a proposal: nothing here is
implemented yet, and the open questions at the end are real.

## Goals

1. A model can connect to an instrument, configure it, measure with it and retrieve data from it.
2. Device support lives in a **driver library** that maps the full functional scope of each device.
3. Adding a device should usually mean writing a data file, not Rust.
4. The server must not be able to damage hardware beyond what the operator's policy allows.
5. The core is frontend-agnostic so that a GUI can be added without restructuring.

Non-goals for now: hard real-time control, streaming acquisition at instrument sample rates, replacing
vendor software for calibration or firmware work.

## Layering

```mermaid
flowchart TB
    subgraph Frontends
        MCP["MCP server (stdio, streamable HTTP)"]
        CLI["CLI"]
        GUI["GUI (future)"]
    end
    API["Core API: SessionManager"]
    POL["Policy engine"]
    ACT["Device actor (one per device)"]
    DRV["Driver: command model + capabilities"]
    PROTO["Protocol codec"]
    TR["Transport"]

    MCP --> API
    CLI --> API
    GUI --> API
    API --> POL --> ACT --> DRV --> PROTO --> TR
```

Each layer only knows the one below it.

| Layer | Responsibility | Knows nothing about |
|---|---|---|
| Transport | Move bytes or messages to a device. Framing, timeouts, reconnect. | What the bytes mean |
| Protocol | Encode commands, decode responses (SCPI, Modbus, vendor formats). | Which device it is |
| Driver | What the device can do: commands, arguments, units, ranges, capabilities. | MCP, policy |
| Device actor | Serialize access, sync, error checking, state cache. | MCP |
| Policy | Decide allow / confirm / deny, enforce limits. | Wire formats |
| Frontend | Present the core API as MCP tools, CLI commands, or UI. | Everything below the core API |

## Transports

```rust
#[async_trait]
pub trait Transport: Send {
    async fn write(&mut self, data: &[u8]) -> Result<()>;
    async fn read(&mut self, until: ReadUntil, timeout: Duration) -> Result<Bytes>;
    async fn clear(&mut self) -> Result<()>;           // device clear, where the bus supports it
    fn info(&self) -> TransportInfo;                   // address, max message size, capabilities
}
```

| Transport | Notes |
|---|---|
| Raw TCP socket | SCPI over a plain socket. Port is vendor-specific (5025 is common, Rigol uses 5555). |
| USBTMC | USB Test & Measurement Class (interface class `0xFE`, subclass `0x03`), with USB488 extensions. |
| Serial | RS-232 / USB-CDC / USB-UART bridges. Baud rate and line ending come from the driver. |
| HiSLIP | Modern LXI transport on TCP 4880. Message-based, supports device clear and service requests. |
| VXI-11 | Older LXI transport over ONC RPC. Needed for a lot of installed equipment. |
| GPIB | Via Prologix-style USB or Ethernet adapters (they look like a serial or TCP transport plus a command prefix). |

An address is a URI: `tcp://192.168.1.50:5025`, `usbtmc://1ab1:04ce/DS1ZA000000001`, `serial:///dev/ttyUSB0?baud=115200`,
`hislip://scope.local/hislip0`. VISA resource strings can be accepted as an alias for familiarity.

### Discovery

- **USB**: enumerate USBTMC interfaces; match known VID/PID for non-TMC devices.
- **LAN**: mDNS service types `_lxi._tcp`, `_scpi-raw._tcp`, `_hislip._tcp`, `_vxi-11._tcp`; optional VXI-11 broadcast.
- **Serial**: list ports with their USB VID/PID. Probing is opt-in per port, because writing bytes to an
  unknown serial device is not safe to do blindly.

## Protocols

The SCPI codec handles IEEE 488.2 concerns once for all drivers: command composition, response types
(NR1/NR2/NR3 numerics, strings, booleans, enumerations), definite and indefinite length **block data** for
waveforms and screenshots, `*OPC?` / `*WAI` synchronization, status byte and `SYST:ERR?` queue draining.

Other protocols (Modbus RTU/TCP, line-oriented serial shells, vendor binary frames) implement the same
internal interface: "execute this operation with these typed arguments, return typed values".

## Drivers

The driver is the unit of device support and the answer to "the library should completely map the
functional scope of the device".

### Command model

Every device function is a **command** with:

- a stable dotted id (`channel.scale`, `trigger.edge.level`, `sense.voltage.dc.nplc`),
- human and model readable documentation,
- typed arguments: `quantity` (with unit and min/max), `enum`, `bool`, `int`, `string`, `channel`,
- a setter template, a getter template, or an action template,
- a response type and parser,
- a safety class: `read`, `configure`, `actuate`, `dangerous`,
- optional preconditions (`requires: trigger.mode == edge`) and options/licenses gating availability.

From this model the server derives input validation, JSON Schemas for `invoke`, the search index for
`search_commands`, and documentation. The model never has to see a SCPI string.

### Capabilities (class layer)

On top of the device-specific commands, a driver declares which **class capabilities** it implements, in
the spirit of the IVI instrument classes:

| Class | Capabilities |
|---|---|
| `multimeter` | measure (V DC/AC, I DC/AC, R 2W/4W, frequency, continuity, diode, temperature), range, integration time |
| `oscilloscope` | channels, timebase, trigger, auto-measurements, waveform capture, screenshot |
| `power_supply` | set/read voltage and current, output state, OVP/OCP |
| `vna` | sweep setup, calibration state, S-parameter capture (Touchstone) |
| `signal_generator` | waveform, frequency, amplitude, offset, output state, modulation |
| `spectrum_analyzer` | center/span, RBW/VBW, markers, trace capture |
| `electronic_load` | mode (CC/CV/CR/CP), level, input state |

The portable tools (`measure`, `capture`, `screenshot`) are implemented once per class against these
capabilities. A device may belong to several classes (a scope with a built-in generator).

### Descriptor versus code

- **Descriptor (TOML)**: the default. Covers any device whose functions map to request/response templates.
  Easy to review, easy to contribute, and can be drafted from a programming manual and then verified.
- **Rust driver**: implements the same `Driver` trait directly. For devices needing real logic:
  binary framing, multi-step waveform transfers with scaling, stateful handshakes.
- A descriptor can reference named Rust **hooks** for the few hard parts (for example waveform decoding),
  so a driver can be 95 % data and 5 % code.

### Matching

The registry matches a probed identity against driver `match` rules: `*IDN?` fields (regex on
manufacturer and model, optional firmware range), USB VID/PID, or a protocol-specific probe. The most
specific match wins. If nothing matches but the device answers `*IDN?`, the **generic SCPI driver** attaches:
IEEE 488.2 common commands plus raw access, so an unsupported instrument is still usable.

### Completeness and quality

"Complete" is a property of each driver, so it is made measurable:

- each descriptor records the manual revision it was written against and a declared coverage level,
- `hardware-mcp driver lint` checks ids, units, templates and class conformance,
- **record / replay**: a session with real hardware is recorded as a transcript; CI replays it against the
  driver through a mock transport, so drivers stay verified without hardware in the loop.

## Sessions and concurrency

Instruments are strictly sequential devices. Each connected device is owned by one **actor** (a Tokio task)
with a command queue:

- one command or one batch at a time per device, many devices in parallel,
- after writes, synchronize (`*OPC?`) and drain the error queue, turning instrument errors into tool errors,
- per-command timeouts with sensible class defaults (a long sweep is not a hung device),
- automatic reconnect with identity re-check (same serial number) before resuming,
- an **event bus** (state changes, measurements, errors) that the future GUI and MCP notifications subscribe to.

Long operations (single-shot capture waiting for a trigger, VNA sweeps) report MCP progress and are cancellable.

## MCP frontend

- **Tools**: the fixed set listed in the README. The set is small and stable on purpose; device-specific
  breadth is reached through `search_commands` → `invoke`, not through hundreds of tool definitions.
- **Tool annotations**: `readOnlyHint` / `destructiveHint` are set from the safety class so clients can
  apply their own approval rules.
- **Resources**: captured data (`hw://captures/<id>.csv`, `.s2p`, `.png`), device state snapshots, and the
  rendered documentation of a driver.
- **Elicitation**: used for `actuate` confirmations when the client supports it; otherwise the call is
  refused with an explanation of which policy setting allows it.
- **Results** are structured and unit-explicit: `{ "value": 3.2987, "unit": "V" }`, never bare numbers.
- **Bulk data** stays out of the context window: results carry point count, min/max/mean, a downsampled
  preview and a resource link.

Implementation uses the official Rust MCP SDK (`rmcp`) with stdio first, streamable HTTP for daemon mode.

## Safety policy

Evaluated in the core, not in the frontend, so it applies equally to MCP, CLI and GUI.

1. Resolve the command's safety class from the driver.
2. Apply per-device overrides from the config file.
3. Check argument **limits** (max voltage, max current, max RF power).
4. Decide: allow, confirm (elicitation), or deny.
5. Write every `actuate` and `raw` operation to an audit log.

`raw` is `dangerous` by default because the server cannot classify an arbitrary string. A policy may
downgrade raw *queries* (strings ending in `?`) to `read`.

## Simulation

`hwmcp-sim` provides simulated instruments behind the normal transport trait: a DMM, a scope producing
synthetic waveforms, a PSU with a simple load model. They make the project usable and testable with no
hardware, back the examples in the docs, and give CI an end-to-end path through every layer.

## GUI readiness

The GUI is not built now, but three decisions keep the door open:

1. All behavior lives in library crates behind `SessionManager`; the MCP server is a thin adapter.
2. The event bus already provides the live data a UI needs.
3. Daemon mode lets a GUI and one or more MCP clients share the same device sessions, which matters
   because most instruments accept only one controller connection at a time.

## Open questions

- **Descriptor format**: TOML is proposed for readability; very large command sets (500+ commands) may
  read better split across files per subsystem, or generated from a more compact form.
- **Plugin mechanism** for out-of-tree Rust drivers: compile-time features, dynamic libraries, or WASM
  components. WASM is the most attractive for sandboxing, but adds complexity; decision deferred to M3.
- **VXI-11 and HiSLIP** in pure Rust: the available ecosystem needs evaluation; both may have to be
  implemented in this project.
- **Dynamic tools**: whether to additionally register per-class tools at connect time
  (`tools/list_changed`) once client support is uniform enough.
- **Multi-instrument procedures** (sweep a PSU while logging a DMM): leave to the model's own sequencing,
  or provide a server-side `sequence` tool for timing-critical loops.
