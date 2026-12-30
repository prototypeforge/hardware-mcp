# Architecture

This document describes the design of `hardware-mcp`. Milestones M0 and M1 of the roadmap are
implemented; where a section describes something not built yet it says so. The open questions at the end
are real.

## Goals

1. A model can connect to an instrument, configure it, measure with it and retrieve data from it.
2. Device support lives in a **driver library** that maps the full functional scope of each device.
3. Adding a device should usually mean writing a data file, not Rust.
4. The server must not be able to damage hardware beyond what the operator's policy allows.
5. The core is frontend-agnostic so that a GUI can be added without restructuring.

The rules that keep devices out of the core are in [ADR 0001](adr/0001-devices-stay-out-of-the-core.md).

Non-goals for now: hard real-time control, streaming acquisition at instrument sample rates, replacing
vendor software for calibration or firmware work.

## Layering

```mermaid
flowchart TB
    subgraph Frontends
        MCP["MCP server (stdio, streamable HTTP)"]
        CLI["CLI"]
        GUI["Live view (browser)"]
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
    /// Send one message. The transport appends its terminator.
    async fn write_message(&mut self, message: &[u8]) -> Result<()>;
    /// Receive one text message, terminator stripped.
    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>>;
    /// Receive one IEEE 488.2 definite-length binary block and return its payload.
    async fn read_block(&mut self, timeout: Duration) -> Result<Vec<u8>>;
}
```

Block reading is part of the transport because framing differs: a byte stream (TCP, serial) must read
exactly the announced length, since the payload may contain terminator bytes, while a message transport
(USBTMC, HiSLIP, VXI-11) receives the whole message and parses it. Implemented: TCP, HiSLIP, VXI-11,
serial, USBTMC, simulator. GPIB adapters are planned. Device clear, locking and service requests are not
exposed yet. HiSLIP and VXI-11 are written to the specifications and tested against this project's own
simulated servers only; neither has talked to a real instrument.

| Transport | Notes |
|---|---|
| Raw TCP socket | SCPI over a plain socket. Port is vendor-specific (5025 is common, Rigol uses 5555). |
| USBTMC | USB Test & Measurement Class (interface class `0xFE`, subclass `0x03`), with USB488 extensions. |
| Serial | RS-232 / USB-CDC / USB-UART bridges. Baud rate and line ending come from the driver. |
| HiSLIP | Modern LXI transport on TCP 4880. Message-based, over a synchronous and an asynchronous channel. |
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

### Protocols other than SCPI

Instruments that do not speak SCPI are attached through **adapters that present them as a message
transport**. An adapter owns the raw byte stream and implements the same `Transport` trait as a TCP
socket, so everything above it (the command model, policy, the device actor, transcripts, snapshot and
restore, the conformance suite) is shared and unchanged. What differs is the text in a descriptor's
templates:

- **Modbus** (RTU with CRC-16 on a serial line, or TCP with an MBAP header). Templates use a register
  dialect: `REG? <address> [u16|i16|u32|i32] [x<scale>] [map=NAME:value,...]` reads holding registers,
  `IREG?` input registers, and `REG <address> ... <value>` writes (`ON` / `OFF` are 1 / 0). The adapter
  converts between register words and scaled decimal text, so a driver author writes `REG 8 x100 {value}`
  and never handles fixed point.
- **Serial shells** (NanoVNA and similar): a template whose first word ends in `?` is a query, sent
  without the `?`, whose output up to the next prompt is the reply. Anything a non-query command prints
  is treated as its error message, since such shells are silent on success.
- **Ubertooth One**: USB vendor control requests plus 64-byte packets from one bulk endpoint. The adapter
  sits on a small `VendorUsb` trait (control in, control out, bulk in), so the same code runs on the real
  bus and on the simulated device. It is deliberately receive-only: the list of request numbers it can
  send is a constant, checked in tests, and holds none of the firmware's transmit, jamming, register-write,
  reset or firmware requests. `SPECAN? start stop passes` starts the firmware's scan, gathers whole
  passes, always stops the radio again, and returns one line per megahertz with the peak and mean level.
- **NanoVNA V2 binary protocol** (NanoVNA V2 family, LiteVNA): one-byte opcodes that read and write
  registers, and a FIFO of 32-byte records with the raw reference and received waves per frequency.
  The adapter turns `SWEEP? start stop points` into the whole exchange and returns the same text a
  NanoVNA shell prints for `scan`, so one decoder serves both. The data is uncorrected: these devices
  keep their calibration to themselves, and correcting on the host (a calibration procedure with
  open, short, load and through standards, stored per device) is not built yet. Drivers declare
  `calibrated = false`, and the sweep tool passes that on with every result.

All adapters answer `SYSTem:ERRor?` from a queue of their own. A Modbus exception, a value that does not
fit a register, a shell's "unknown command" reply all surface exactly like a SCPI instrument error, which
is what lets the actor's "write, then read the error queue" discipline work for every protocol.

The trade-off is deliberate: the alternative, a typed operation interface per protocol, would have
multiplied the policy, recording and test machinery by the number of protocols. The cost is that binary
waveforms are only available over SCPI, and screenshots over SCPI or from an adapter.

Modbus and serial shells are shared by many instruments and live in `hwmcp-protocol`. The adapter of a
single device lives in `hwmcp-devices`, in a folder of its own, behind the `Adapter` trait. The trait is
all the core knows of it: its address scheme and what an address opens (the policy on what may be reached
reads that), which messages it takes (the lint asks), its USB ids (discovery asks), its simulators, whether
raw messages can be allowed, and what must happen on disconnect. A build script finds the folders, and
another finds the descriptors in `drivers/`.

**Bridge plugins** cover everything else. The operator configures a program (`[[plugin]]` in the config
file); when a session connects to `plugin://name` the server starts it and speaks line-based SCPI with it
over its standard input and output. The program translates to whatever its instrument needs: a vendor
library, a binary protocol, an HTTP API. Because only the configuration file can name a program, a model
can use a plugin but cannot choose what is executed. This settles the plugin question for out-of-tree
drivers without dynamic loading: a plugin is a process, written in any language, sandboxed by the
operating system rather than by this project.

## Drivers

The driver is the unit of device support and the answer to "the library should completely map the
functional scope of the device".

### Command model

Every device function is a **command** (implemented) with:

- a stable dotted id (`channel.scale`, `trigger.edge.level`, `sense.voltage.dc.nplc`),
- human and model readable documentation,
- typed arguments: `quantity` (with unit and min/max), `enum`, `bool`, `int`, `string`, `bytes` (hex), `channel`,
- a setter template, a getter template, or an action template,
- a response type and parser,
- a safety class: `read`, `configure`, `actuate`, `dangerous`,
- *planned*: preconditions (`requires: trigger.mode == edge`) and options/licenses gating availability.

A command has a `set` and/or a `get` template, or an `action`. The caller does not name the operation: the
set of argument names supplied selects it (all of `set`'s placeholders, or only `get`'s). The loader
therefore requires `set` to take `get`'s arguments plus at least one more. A value reads back with the
type it is written with unless `returns` says otherwise.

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
| `logic_analyzer` | channels, sample rate, trigger, edges, protocol decoding (as device commands so far; no portable tool) |
| `label_printer` | labels with text and QR codes drawn to the tape, preview, status |
| `camera` | pictures through `screenshot`; aim, zoom, focus and light as device commands |

The portable tools (`measure`, `capture`, `sweep`, `spectrum`, `screenshot`, `print_label`) are implemented once per class against these
capabilities. A device may belong to several classes (a scope with a built-in generator).

### Descriptor versus code

- **Descriptor (TOML)**: the default, and the only in-process kind implemented so far. Vendor-specific
  waveform scaling and sweep formats are handled by named decoders in Rust (`decoder = "rigol"`,
  `decoder = "frequency_pairs"`), selected from the descriptor. Instruments that need real logic can be
  attached today through a bridge plugin (see Protocols).
   Covers any device whose functions map to request/response templates.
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

Instruments without `*IDN?` are identified by their driver: an `[identify]` section gives a fixed
manufacturer and, for model, serial and firmware, either fixed text or a query in the driver's protocol
(`REG? 0 map=RD6006:60062`, `version?`). On connect, each driver for the address's protocol asks its
questions; the first whose answers satisfy its own `match` rules is attached. A refusal (a Modbus
exception) means "not this driver"; silence means nobody is there, and is reported as such. There is no
generic driver for these protocols: a Modbus device nobody has described cannot be used safely.
An instrument is only ever matched against drivers for the protocol of the address it was connected by.

### Completeness and quality

"Complete" is a property of each driver, so it is made measurable:

- each descriptor declares a `status` (verified, partly_verified, untested, simulated), a `coverage` level and notes on
  what is not mapped,
- each descriptor lists sample identities that the loader and the tests check,
- the loader validates ids, types, units, ranges and templates; a conformance suite then runs every
  measurement, every command in every form and every capture sequence against a scripted instrument and
  compares the exact messages sent,
- `hardware-mcp driver lint` checks descriptors outside the test suite: that every template fits the
  protocol (for Modbus, that it parses as the register dialect) and for unsafe habits, such as an output
  switch classed `configure` or an energizing command without limits,
- `hardware-mcp driver coverage` reports, per driver, how many commands and measurements recorded
  sessions exercise, and compares a driver against a list of the instrument's commands taken from its
  manual, by SCPI header in short form,
- **record / replay**: a session is recorded as a transcript holding each operation asked for, every
  message exchanged and each outcome. Replaying re-runs the operations against the recorded replies
  through a strict replay transport and records again; any difference from the original (a changed
  message, a changed result) is a failure. Transcripts stored in `drivers/<vendor>/sessions/` are replayed
  by the test suite, so drivers stay verified without hardware in the loop. Today only the simulators have
  transcripts. For instruments without `*IDN?` the transcript's header names the driver and identity,
  because identification happens before recording starts.

### Keeping replies in step

A bare byte stream (raw TCP, serial, a plugin's pipe) carries nothing that ties a reply to its request.
If a query times out and its answer arrives later, that answer would be read as the reply to the next
query, and every reply after it would be one behind. So after any failed read on such a transport the
SCPI client considers itself out of step, and before it sends anything else it discards waiting input,
sends `*IDN?` and reads until the identification it saw at connect comes back. If the instrument is
still busy, the request fails and nothing else is sent. Input that is already waiting before a query is
sent is treated the same way. HiSLIP, VXI-11, USBTMC and Modbus TCP match replies to requests by id and
need none of this; the shell and NanoVNA V2 adapters do the equivalent themselves.

## Sessions and concurrency

Instruments are strictly sequential devices. Each connected device is owned by one **actor** (a Tokio task)
with a command queue:

- one command or one batch at a time per device, many devices in parallel,
- after writes, synchronize (`*OPC?`) and drain the error queue, turning instrument errors into tool errors,
- per-command timeouts with sensible class defaults (a long sweep is not a hung device),
- *planned*: automatic reconnect with identity re-check (same serial number) before resuming,
- an **event bus**: every connect, disconnect and operation (with its outcome, duration and whether the
  policy refused it) is published with a gap-free sequence number. The last 200 events are kept for
  late subscribers. The live view subscribes to it; MCP notifications from it are *planned*.

*Planned*: long operations (single-shot capture waiting for a trigger, VNA sweeps) report MCP progress and are cancellable.

## MCP frontend

- **Tools**: the fixed set listed in the README. The set is small and stable on purpose; device-specific
  breadth is reached through `search_commands` → `invoke`, not through hundreds of tool definitions.
- **Sequences**: `sequence` runs many steps in one call and returns one table, because each call costs a
  model a round trip ([ADR 0009](adr/0009-sequences.md)).
- **Tool annotations**: `readOnlyHint` / `destructiveHint` are set from the safety class so clients can
  apply their own approval rules.
- **Resources**: the device list (`hwmcp://devices`) and every saved capture, sweep, screenshot and settings
  snapshot (`hwmcp://data/<file>`). Only plain file names inside the data directory are served. The
  rendered documentation of a driver as a resource is planned.
- **Elicitation**: used where the policy says `confirm`. The question names the instrument and the exact
  message to be sent. If the client did not declare elicitation support, or the request fails, the call
  is refused with an explanation. From MCP revision 2026-07-28 servers may no longer send requests to
  clients and must return an input-required result instead; that path is not implemented, so `confirm`
  behaves like `deny` there.
- **Results** are structured and unit-explicit: `{ "value": 3.2987, "unit": "V" }`, never bare numbers.
- **Bulk data** stays out of the context window: results carry point count, min/max/mean, a downsampled
  preview and a resource link.

Implementation uses the official Rust MCP SDK (`rmcp`): stdio for `serve`, streamable HTTP for `daemon`.

### The bench: devices by name

Addresses are for machines. The server keeps a *bench*: the instruments the user has named, each with an
address and a description in the user's words, stored in `bench.toml` in the user's configuration directory
(`--bench` / `HARDWARE_MCP_BENCH` to move it; `hardware-mcp bench add | list | remove | path` to edit it).

Every tool that takes a `device` resolves it in this order:

1. the alias of a connected device (exact, then without regard to case);
2. the name of a saved device, which is connected under that name on first use;
3. a kind of instrument ("vna", "scope", "multimeter", "power supply", ...) when exactly one connected or
   saved device has that class. With several candidates the call fails with their names and descriptions:
   the server never guesses between instruments.

`remember` saves a connected device (renaming the live session if asked) or edits a saved one; `forget`
removes it. `devices` returns connected devices with their descriptions and, separately, saved devices that
are not connected. After each connection the server writes what the device identified as (`kind`,
`classes`) back to the file, so matching by kind works before the device is connected next time.

The bench lives in the MCP frontend, not in the session manager: sessions know aliases only. A daemon's
clients share one bench. The policy is unaffected: a saved name is a way to say which device, never a way
around what may be done to it.

## Safety policy

Evaluated in the core, not in the frontend, so it applies equally to MCP, CLI and GUI.

1. Resolve the command's safety class from the driver. Reading a value back is always `read`.
2. Check the arguments against the driver's declared ranges.
3. Check the arguments against the operator's limits for this device.
4. Decide by class: `read` and `configure` are allowed; `actuate` is denied, confirmed or allowed as the
   policy says; `dangerous` never runs.
5. If the decision is `confirm`, ask the user through the frontend's `Confirmer`.

Steps 1 to 4 happen before any I/O and before the user is asked anything: a refused command is never
sent, and the user is never asked to approve a request that would be refused anyway.

The policy comes from a config file: global defaults, global limits, and per-device rules. When a device
connects, the first rule whose selectors all match (serial number, address, model) is merged over the
defaults into that session's `DevicePolicy`. Rules are not selected by alias, because the model chooses
aliases, and an address selector is compared by where it leads (resolved IP and port, or the real device
node with the baud rate ignored), because the model also chooses how to spell an address. The same
comparison refuses a second connection to an endpoint that is connected or being connected. Limits are resolved against the driver at that point, with their units; a device rule's limit
that cannot be resolved refuses the connection rather than being skipped.

`raw` cannot be classified, because the server does not know what an arbitrary string does. Its policy
is separate: `deny`, `queries` (single commands that only read), `confirm` (reads freely, everything
else confirmed) or `all`. What counts as a read depends on the protocol: on SCPI a single query that
is not a self-test, calibration or diagnostic; on a serial shell, where the `?` is the adapter's own
convention and the client's to add, only a line that is one of the driver's read queries.

An operation that checks the policy holds the session it was checked for and sends on that session's
channel. An alias can move to another device while a confirmation is open; the approved command then
still goes to the instrument the user was asked about, or nowhere if that session has ended.

Planned: an audit log of every `actuate` and `raw` operation. (`--record` already captures them, along
with everything else.)

## Discovery

`hwmcp-discovery` finds instruments without sending anything to them:

- **mDNS / DNS-SD** for the service types LXI instruments announce (`_scpi-raw._tcp`, `_hislip._tcp`,
  `_vxi-11._tcp`, `_lxi._tcp`). It sends one-shot queries from an ephemeral port, so responders answer by
  unicast and no multicast membership is needed. The DNS parser is small, bounded and written for hostile
  input. Limitation: queries leave through the default network interface only.
- **USB**: devices with a Test & Measurement Class interface (class `0xFE`, subclass `0x03`).
- **Serial**: USB serial adapters. Whether an instrument is attached, and its baud rate, cannot be known
  without talking to it, so these are listed as candidates.

Instruments that do not announce themselves (many only offer a raw socket) are not found; they are
connected by address once the operator has allowed or saved it.

An mDNS response is one unauthenticated datagram, so it is believed only about its sender: the service
is listed at the address the packet came from, and address records in it are not read. Otherwise a
single packet could present any host as an instrument. Instance names, host names and the four TXT keys
that describe an instrument are kept, each cut to 64 characters and stripped of control characters; one
search collects at most 256 services.

### What connect can reach

`connect` takes its address from the model. `hwmcp-session::reach` decides whether that address may be
opened, before it is resolved: simulators, USB instruments, plugins and plugged-in USB serial adapters
always; a network host or another serial port only when it was discovered, saved on the bench,
connected by the config file, or listed in the policy's `connect` (hosts, IP addresses, networks,
serial ports, or `any`). Hosts are compared as text or as a parsed IP address, never through the
resolver, so the C library's other spellings of an address match nothing. Trust is per host, not per
port: discovery finds one service, and the instrument's other ports are the same device.

## Snapshot and restore

A snapshot reads every command that has both a `get` and a `set` form, once per channel where the command
takes a channel. Restore writes them back in descriptor order through the normal policy path. Settings
classed `actuate` are restored only when the policy allows them outright; a restore never prompts. A
snapshot only fits the driver it was taken with. Settings whose state is not reachable through a
get / set pair (or that need a particular order beyond the descriptor's) are outside its reach.

## Simulation

`hwmcp-sim` provides simulated instruments behind the normal transport trait: a DMM with ranges and
overload, and a two-channel scope with settings, measurements, synthetic waveforms and a rendered screen
. Two more exist to exercise the non-SCPI paths on the wire rather than in
the abstract: a power supply that is a real Modbus RTU slave (also served as Modbus TCP) with a resistive
load, constant-current limiting and protection trips, and a network analyzer with a NanoVNA-style shell
that measures a band-pass filter. Devices with an adapter bring their own simulator. A scripted instrument with canned replies backs the driver
conformance tests. They make the project usable and testable with no
hardware, back the examples in the docs, and give CI an end-to-end path through every layer. The
simulators can also be served over raw TCP, HiSLIP and VXI-11, with deliberately small message sizes so
that fragmentation is exercised.

## Daemon and live view

`hardware-mcp daemon` is one process that owns the instruments and serves several frontends at once,
which matters because most instruments accept only one controller connection at a time.

- **One `SessionManager`, many MCP sessions.** Each HTTP client gets its own MCP session (the SDK's
  streamable HTTP transport, stateful mode), all backed by the same manager. Devices, aliases and the
  policy are shared; there is no per-client ownership of a device. Requests from different clients to
  one instrument queue in that instrument's actor like any others.
- **The live view is a second frontend**, not part of the MCP one: a single self-contained HTML page
  (no build step, no external resources) served by the daemon, reading `/api/state` and the event
  stream at `/api/events`. Everything instruments and clients say is inserted as text, never as markup.
- **The virtual bench is a third frontend** (`/bench`, `crates/hwmcp-server/src/board.rs`): a canvas
  of tiles, each one value of one device. It lists what drivers mark `dashboard`
  (`Driver::dashboard`) and reads through `SessionManager::watch`, which accepts only those values,
  applies the policy as to any read, and publishes no event. However many pages are open, one value
  is read from its instrument at most every 200 ms. The layout is the only thing a browser can
  write: a size-limited, validated JSON file next to the saved devices, accepted from the page's own
  origin only.
- **Read-only on purpose.** A browser is a weaker trust boundary than an MCP client the operator
  configured, so nothing reachable from the page changes an instrument. Controls would need the same
  policy path as MCP plus protection against cross-site requests for state-changing calls.
- **Who is let in.** A guard in front of every route but `/healthz` checks, in order: without a
  token, on a loopback bind, that the `Host` header names the loopback interface (defeats DNS rebinding),
  and that the request carries none of the headers proxies and tunnels add (a tunnel that rewrites `Host`
  would otherwise open the bench to the internet); that an `Origin`
  header, if present, is the daemon's own (defeats cross-site requests; MCP clients send none); and the
  token, when one is set, compared in constant time. Binding to a non-loopback address without a token
  is refused at startup. Transport encryption is left to a proxy or tunnel.
- **Events** carry a sequence number used as the SSE event id, so a browser that reconnects sends
  `Last-Event-ID` and receives only what it missed; a viewer that falls behind the live channel gets a
  `lagged` event and reloads the state.

Known limits: confirmations (`confirm` in the policy) rely on the client's own event stream and have
not been exercised over HTTP; all clients see all devices; the event history is in memory only.

## Open questions

- **Descriptor format**: TOML is proposed for readability; very large command sets (500+ commands) may
  read better split across files per subsystem, or generated from a more compact form.
- **In-process plugins.** Out-of-tree drivers are bridge programs today. Whether in-process plugins
  (WASM components) are worth their complexity depends on whether process bridges turn out too slow or
  too awkward for block data; no evidence yet.
- **Class tools for sources.** Power supplies and generators are driven through their device commands.
  A portable `set_output`-style tool would be more convenient but must not weaken the policy, which works
  per command and per argument.
- **Dynamic tools**: whether to additionally register per-class tools at connect time
  (`tools/list_changed`) once client support is uniform enough.
- **Multi-instrument procedures** (sweep a PSU while logging a DMM): leave to the model's own sequencing,
  or provide a server-side `sequence` tool for timing-critical loops.
