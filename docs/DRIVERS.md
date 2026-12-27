# Writing a driver

A driver is a TOML descriptor in `drivers/<vendor>/<product>.toml`, one file per product
([ADR 0002](adr/0002-one-definition-file-per-product.md)). It tells the server how to recognise
an instrument and maps its functions to typed, documented commands. No Rust is needed for SCPI
instruments. The existing descriptors are the best reference: `drivers/sim/scope.toml` is small and uses
every feature.

The goal is a driver that maps the instrument's **whole** function set. Work from the manufacturer's
programming guide, section by section, and say in `notes` what you left out.

## 1. Identify the instrument

```toml
[driver]
id       = "acme.dmm6000"                 # vendor.family, lowercase
name     = "ACME DMM6000 series multimeter"
class    = ["multimeter"]                 # multimeter, oscilloscope, power_supply, ...
protocol = "scpi"
status   = "untested"                     # verified | partly_verified | untested | simulated
coverage = "partial"                      # full | partial
notes    = "Not mapped: data logging, math functions."
idn_examples = ["ACME,DMM6010,AC123456,1.02"]   # real *IDN? replies, one per model you know

[[match]]
idn = { manufacturer = "ACME", model = "DMM60[1-4]0" }
```

`match` patterns are regular expressions, anchored and case-insensitive. Every `idn_examples` entry must
be claimed by the driver's own match rules, and no two drivers may claim the same example; the loader and
the tests check both. Keep `status = "untested"` until the driver has run on the real instrument;
[step 5](#5-record-a-session-on-the-real-instrument) says what follows then.

Instruments with channels declare them once:

```toml
[topology]
channel = { count = 4, scpi = "CHANnel{n}" }
```

## 2. Portable capabilities

These back the tools that work the same on every instrument of a class.

```toml
[[capability.measure]]                    # the `measure` tool
quantity = "voltage_dc"
unit     = "V"
query    = "MEASure:VOLTage:DC?"          # may use {channel}
doc      = "DC voltage."

[capability.waveform]                     # the `capture` tool
setup    = [":WAVeform:SOURce {channel}", ":WAVeform:MODE NORMal", ":WAVeform:FORMat BYTE"]
preamble = ":WAVeform:PREamble?"
data     = ":WAVeform:DATA?"
decoder  = "rigol"                        # how preamble and data combine into volts
unit     = "V"

[capability.screenshot]                   # the `screenshot` tool
query = ":DISPlay:DATA? ON,OFF,PNG"
```

### Values for the virtual bench: `dashboard`

The daemon's virtual bench is a canvas where the operator places values and watches them: a supply's
output voltage, a meter's reading, a scope's frequency. It offers only what a driver marks with the
`dashboard` key, so deciding what a device shows there is part of writing its driver.

```toml
[[capability.measure]]
quantity  = "voltage_dc"
dashboard = "Output voltage"              # the name on the tile; `true` makes one from the quantity
unit      = "V"
query     = "MEASure:VOLTage? {channel}"  # per channel: the bench offers one tile per channel
doc       = "Voltage at the output terminals."

[[command]]
id        = "output.enabled"
dashboard = "Output on"                   # the value `get` returns is shown; the bench never sets
doc       = "Output on or off."
safety    = "actuate"
args      = [{ name = "state", type = "bool" }]
set       = "OUTP {state}"
get       = "OUTP?"
```

A tile is read again and again, every 0.5 to 10 seconds, for as long as the page is open. So mark a
value only when that is harmless:

- **Yes:** output voltage, current and power, setpoints, on/off states, a scope's automatic
  measurements, temperatures, battery level.
- **No:** a reading that drives the device under test (diode test, continuity), one that takes seconds,
  and anything that clears a status when read. On a multimeter each quantity switches the measuring
  function, so two tiles of different quantities make its relays click on every read; that is the
  operator's choice, but worth a word in the `doc`.

The descriptor is refused when `dashboard` is on a command without `get`, on a `get` that acts on the
hardware (a query-only command classed `actuate` or `dangerous`), or on a `get` that needs an argument
other than one channel. The name is at most 40 characters. `driver lint` warns when a driver has
measurements and marks none of them.

Use the same quantity names as the other drivers of the class (`voltage_dc`, `resistance`, `frequency`,
`voltage_pp`, ...), so a model's request works across instruments. `rigol` is the only waveform decoder
so far, for one or two bytes per sample as the preamble says; another data format needs a small addition in
`crates/hwmcp-driver`.

## 3. Commands

Everything else the instrument can do becomes a `[[command]]`.

```toml
[[command]]
id     = "channel.coupling"               # dotted lowercase words; the first is the search group
doc    = "Input coupling of a channel."
safety = "configure"                      # read | configure | actuate | dangerous
args   = [
  { name = "channel", type = "channel" },
  { name = "value", type = "enum", values = ["AC", "DC", "GND"] },
]
set    = ":{channel}:COUPling {value}"
get    = ":{channel}:COUPling?"

[[command]]
id        = "acquisition.autoscale"
doc       = "Let the instrument choose scales and trigger for the present signal."
action    = ":AUToscale"
settle_ms = 2000                          # how long the instrument is busy afterwards
```

- **Forms.** `set` writes, `get` reads back, `action` runs something. `set` must take the arguments of
  `get` plus at least one more; which arguments a call supplies selects the form. `action` stands alone.
- **Argument types.** `quantity` (with `unit`, optional `min` / `max`, accepts `0.2` or `"200mV"`), `int`,
  `bool` (sent as `ON` / `OFF`), `enum` (with `values`), `string` (sent in double
  quotes), `text` (sent without them, for instruments that take the quotes as part of a name), `channel`,
  `bytes` (given in hex, `"0A FF"`, sent as `0AFF`; `min` / `max` bound how many).
- **Enum values** are written in SCPI notation: `"POSitive"` is offered to the model as `positive`, sent
  as `POS`, and both `POS` and `POSITIVE` are recognised in replies.
- **Reading back.** A value reads back with the type it is written with. For a query-only command, or a
  reply of a different type, add `returns = { type = "enum", values = [...] }`.
  Text of several lines needs `returns = { type = "block" }` when it comes as a definite-length block
  (`#9000000026...`), and `returns = { type = "lines" }` when it is plain lines with an empty one at the end.
- **Ranges** are enforced before anything is sent. Declare the instrument's real limits.
- **Documentation** is what the model searches and reads. Say what the setting does and name its unit.

### Safety classes

Choose honestly; the operator's policy is built on them.

| Class | Use for |
|---|---|
| `read` | Query-only commands |
| `configure` | Settings that change how the instrument measures: ranges, timebase, trigger. The default, except on sourcing instruments (below) |
| `actuate` | Anything that energizes or switches something outside the instrument, or changes what protects it: output enable, source voltage, current or power level, generator waveform, amplitude and offset, protection levels and their on/off switches, preset recall, reset, relays, loads |
| `dangerous` | Calibration, firmware, anything that can damage the instrument or cannot be undone. Never runs |

Reading a setting back with `get` is always treated as `read`. The exception is a query-only command
(no `set`) classed `actuate` or `dangerous`, such as a bus read that drives the lines: its `get` is
checked against the policy like an action.

A driver of class `power_supply`, `signal_generator` or `electronic_load` must state `safety` on every
command that has a `set` or an `action`; the descriptor does not load otherwise. Such an instrument
drives whatever is wired to it, and a forgotten key would make the command `configure`, which no policy
holds back. Write `safety = "configure"` only for what cannot change the outputs: a display, a key lock.

Mark a command that loads settings stored in the instrument (a preset, a saved state) with
`recalls_settings = true`. Its values are not in its arguments, so an operator's limits cannot check
them, and the command is refused on a device that has limits.

## 4. Check it

Lint it first; this needs no rebuild and no test run:

```sh
hardware-mcp driver lint path/to/driver.toml
```

It reports why a descriptor does not load, templates that do not fit the protocol, and habits that make a
driver unsafe: an output switch or source level classed `configure`, an energizing command whose numeric
argument has no `min` and `max`, missing `notes`. Warnings fail CI for descriptors in `drivers/`.

Save it as `drivers/<vendor>/<product>.toml` and write its page, `docs/devices/<driver id>.md`, which begins
with its row of the support table (copy any page there). The build finds both; there is no list to edit.
Then:

```sh
scripts/test.sh -p hwmcp-driver      # the descriptor loads; ids, types and templates are consistent
scripts/test.sh -p hwmcp-session     # every measurement and command renders and runs against a scripted instrument
hardware-mcp drivers                 # it is in the library
```

To try a descriptor without rebuilding, keep it in a folder of its own and pass `--drivers <dir>`.

To see how much of the instrument you have mapped, put the command list from its programming manual in a
text file, one command per line in the manual's notation, and compare:

```sh
hardware-mcp driver coverage --driver vendor.model --reference commands.txt
```

Commands are compared by header in short form, so `:SOURce[<n>]:VOLTage[:LEVel] {<v>|MIN|MAX}` in the list
matches `:SOURce{channel}:VOLTage {value}` in the descriptor. The same command with `--sessions <dir>`
lists the commands no recorded session has exercised.

These tests prove the driver is consistent with itself. They cannot tell whether the command strings are
right for the instrument. Only the next step can.

## 5. Record a session on the real instrument

```sh
hardware-mcp serve --record ./sessions --allow-raw queries
```

Connect the instrument and exercise the driver: every measurement, a setting from each command group set
and read back, a capture, a screenshot. Check the readings against the instrument's display. The server
writes one transcript per session to `./sessions`.

1. Replay it: `hardware-mcp replay ./sessions` must print `ok`.
2. Read it. An outcome line starting `= {"error":` means the instrument rejected something; fix the
   descriptor and record again.
3. Replace the serial number if you would rather not publish it (in the `*IDN?` reply near the top, or
   in the `# identity:` header line for instruments without `*IDN?`).
4. Save it as `drivers/<vendor>/sessions/<what-it-covers>.session`.
5. Set the `status`: `verified` if every command has run on the instrument, `partly_verified` if some have.
   It does not matter whose instrument it was. Put a real `*IDN?` reply in `idn_examples`.
6. Say it on the device page: its status begins with `**verified**` or `**partly verified**`, and a section
   `## Tested on hardware` has a table with the date, the product and its firmware, the system, what worked,
   what was not tested, and the recording. If a tested command changes later, say so there.

From then on the test suite replays the transcript on every change: if an edit to the descriptor or to the
server would send the instrument anything different, or read a reply differently, the build fails.

A transcript is a regression test for what it exercised, nothing more. Commands you did not run while
recording are still unverified, so record generously.

## Instruments that do not speak SCPI

Everything above applies; three things differ.

### Identification

There is no `*IDN?`, so the descriptor says how to recognize the instrument. `manufacturer` is fixed
text. `model`, `serial` and `firmware` are each either fixed text or a query (first word ending in `?`):

```toml
[driver]
protocol = "modbus"
idn_examples = ["Riden,RD6006,23456,1.41"]   # manufacturer,model,serial,firmware as identified

[identify]
manufacturer = "Riden"
model        = "REG? 0 map=RD6006:60062,RD6006:60061"
serial       = "REG? 1 u32"
firmware     = "REG? 3 x100"

[[match]]
idn = { manufacturer = "Riden", model = "RD6006" }
```

The driver is attached when the answers satisfy its own `[[match]]` rules, so make the model query
specific: with `map=`, a model number the driver does not list stays a number and does not match.

### Modbus: the register dialect

`protocol = "modbus"`. Connect with `modbus:///dev/ttyUSB0?baud=115200&unit=1` or `modbus-tcp://host`.

| Template | Meaning |
|---|---|
| `REG? 10` | Read holding register 10 as an unsigned 16-bit number |
| `REG? 10 x100` | ... and divide by 100: a register holding 330 reads as `3.3` |
| `REG? 1 u32` | Registers 1 and 2 as one 32-bit number, high word first. Also `i16`, `i32` |
| `REG? 17 map=CV:0,CC:1` | Name the values, for `returns = { type = "enum", ... }` |
| `IREG? 4` | An input register (function 4) instead of a holding register |
| `REG 8 x100 {value}` | Write: the value times 100, rounded. A value that does not fit is an error |
| `REG 18 {state}` | A `bool` argument: `ON` writes 1, `OFF` writes 0 |

Options go between the address and the value. A Modbus exception from the device becomes an instrument
error with the exception code. Coils and discrete inputs are not supported yet.

### Serial shells

`protocol = "shell"`, plus how the shell talks. Connect with `shell:///dev/ttyACM0`.

```toml
[shell]
prompt       = "ch> "    # printed when the device is ready
terminator   = "\r"      # ends a command line (the default)
echo         = true      # the device repeats the command line
error_suffix = "?"       # a one-line answer ending like this means "unknown command"
```

`get = "version?"` sends `version` and returns its output; lines are joined with newlines. `set` and
`action` templates are sent as they are, and anything the device prints in answer is taken as the reason
it failed, so only use them for commands that are silent on success.

### A device with a protocol of its own: an adapter

When a device speaks something none of the above covers, it gets an adapter: a **text façade** that takes
messages such as `VOLT?` and turns them into whatever the device speaks. Everything about it lives in one
folder, and nothing outside that folder changes:

```text
crates/hwmcp-devices/src/devices/<device>/
  mod.rs       the `Adapter`: address scheme, how to open it, USB ids, what it accepts, what happens on disconnect
  facade.rs    the protocol, as a `Transport` that reads and writes text
  sim.rs       a simulated device that speaks the same protocol, for `sim://<model>`
crates/hwmcp-devices/tests/<device>.rs    its tests, through a whole session
drivers/<vendor>/<product>.toml           its descriptor, with `protocol = "<name>"`
docs/devices/<driver id>.md               its page: the dialect, how to connect, what was tested
changelog.d/<device>.added.md             its entry in the changelog
```

The build script finds every folder with a `mod.rs` that has a `pub static ADAPTER`. `dps150/` is the
smallest complete example; the trait and its documentation are in `crates/hwmcp-devices/src/lib.rs`.
`crates/hwmcp-devices/tests/adapters.rs` checks what must hold for every adapter: unique schemes, protocol
names, models and USB ids, a simulator, and a descriptor.

Cargo's formatter does not see files that a build script adds, so format with `scripts/fmt.sh`.

A new library dependency goes into `crates/hwmcp-devices/Cargo.toml`; say in the pull request why it is
needed. If the device needs something the core cannot do, that is a separate change with a record of its
own: see [ADR 0001](adr/0001-devices-stay-out-of-the-core.md).

### Frequency sweeps

A network analyzer declares one query that runs a sweep and prints, per point, the frequency and a real
and imaginary part for each parameter:

```toml
[capability.sweep]
query          = "scan? {start} {stop} {points} 7"
decoder        = "frequency_pairs"
parameters     = ["S11", "S21"]
min_frequency  = 50e3
max_frequency  = 2.7e9
max_points     = 101
default_points = 101
```

### Spectrum scans

A spectrum analyzer, or a receiver that can step through a band, declares one query that scans and
prints, per frequency bin, the frequency and one level in dBm for each trace:

```toml
[capability.spectrum]
query          = "SPECAN? {start} {stop} {passes}"
decoder        = "frequency_levels"
traces         = ["peak", "average"]
min_frequency  = 2.4e9
max_frequency  = 2.483e9
resolution     = 1e6        # width of one bin, in hertz
default_passes = 10
max_passes     = 200
calibrated     = false      # levels are indications, not measured power
```

The `spectrum` tool saves the bins as CSV and summarizes them. The first trace is the one peaks are
searched in. With `calibrated = false` every result carries a caution for the model.

### Label printers

A label printer declares how large its labels are and which command prints one. The command is an
ordinary one: an action with one `bytes` argument, classed `actuate`, that takes the label as rows of
dots across the print head, eight dots a byte, most significant bit first, 1 for black:

```toml
[driver]
class = ["label_printer"]

[capability.print]
command           = "label.print_rows"
head_dots         = 96         # dots across the head
dots_per_mm       = 8
leading           = "right"    # the edge of the label, as it is read, that leaves first; default "left"
default_length_mm = 30
min_length_mm     = 10
max_length_mm     = 100
max_copies        = 10         # default 1

[[command]]
id     = "label.print_rows"
doc    = "Print an image given as rows of dots. Uses up one label."
safety = "actuate"
args   = [{ name = "rows", type = "bytes", min = 12, max = 9600 }]
action = "PRINT {rows}"
```

The `print_label` tool draws text and QR codes to that size and runs the command, once per copy. With
`leading = "left"` the first row is the left edge of the label and the first dot of a row is its
bottom; with `"right"` the first row is the right edge and the first dot is the top. The command
should return only when the label is out, and fail if the printer says it is not: the tool reports
every copy as printed on that word. `max` of the argument must hold the longest label.
Mark the printer's state and battery with `dashboard`.

### Cameras

A camera has the class `camera` and declares one query that takes a picture. Its adapter answers it from
`read_block` with a whole JPEG or PNG file:

```toml
[driver]
class = ["camera"]

[capability.screenshot]
query = "SNAP?"
```

The `screenshot` tool runs it, saves the file and shows the model the picture if it is at most 1 MB, so
choose a default size that stays below that. Taking a picture is a `read`: what guards it is that nothing
opens a camera before the user connects it. So connecting must leave the camera off, a picture must switch
it on for no longer than it takes, and a camera whose privacy mode is on must refuse. Class the command that
ends the privacy mode `actuate`. See [ADR 0005](adr/0005-cameras-take-pictures.md).

### When none of this fits: a bridge plugin

If the instrument needs a vendor library, a binary protocol or anything with real logic, write a small
program in any language that reads SCPI-style lines on standard input and answers on standard output. It
must answer `*IDN?` and `SYSTem:ERRor?` (with `0,"No error"` when there is nothing to report), reply to
queries with one line, and stay silent for commands. The operator names it in the config file:

```toml
[[plugin]]
name    = "oven"
command = ["python3", "/opt/bridges/oven.py"]
```

`connect("plugin://oven")` starts it. Write an ordinary SCPI descriptor matching the identity your bridge
reports and load it with `--drivers`; without one, the generic driver attaches and only `raw` is useful.
What the bridge prints on standard error goes to the server's log.
