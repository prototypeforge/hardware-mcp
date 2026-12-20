# Writing a driver

A driver is a TOML descriptor in `drivers/<vendor>/<family>.toml`. It tells the server how to recognise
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
status   = "untested"                     # verified | untested | simulated
coverage = "partial"                      # full | partial
notes    = "Not mapped: data logging, math functions."
idn_examples = ["ACME,DMM6010,AC123456,1.02"]   # real *IDN? replies, one per model you know

[[match]]
idn = { manufacturer = "ACME", model = "DMM60[1-4]0" }
```

`match` patterns are regular expressions, anchored and case-insensitive. Every `idn_examples` entry must
be claimed by the driver's own match rules, and no two drivers may claim the same example; the loader and
the tests check both. Keep `status = "untested"` until the driver has run on the real instrument.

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

Use the same quantity names as the other drivers of the class (`voltage_dc`, `resistance`, `frequency`,
`voltage_pp`, ...), so a model's request works across instruments. `rigol` is the only waveform decoder
so far; another data format needs a small addition in `crates/hwmcp-driver`.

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
  `bool` (sent as `ON` / `OFF`), `enum` (with `values`), `string`, `channel`.
- **Enum values** are written in SCPI notation: `"POSitive"` is offered to the model as `positive`, sent
  as `POS`, and both `POS` and `POSITIVE` are recognised in replies.
- **Reading back.** A value reads back with the type it is written with. For a query-only command, or a
  reply of a different type, add `returns = { type = "enum", values = [...] }`.
- **Ranges** are enforced before anything is sent. Declare the instrument's real limits.
- **Documentation** is what the model searches and reads. Say what the setting does and name its unit.

### Safety classes

Choose honestly; the operator's policy is built on them.

| Class | Use for |
|---|---|
| `read` | Query-only commands |
| `configure` | Settings that change how the instrument measures: ranges, timebase, trigger. The default |
| `actuate` | Anything that energizes or switches something outside the instrument: output enable, source voltage, current or power level, relays, loads |
| `dangerous` | Calibration, firmware, protection thresholds, anything that can damage the instrument or what is connected, or that cannot be undone. Never runs |

## 4. Check it

Lint it first; this needs no rebuild and no test run:

```sh
hardware-mcp driver lint path/to/driver.toml
```

It reports why a descriptor does not load, templates that do not fit the protocol, and habits that make a
driver unsafe: an output switch or source level classed `configure`, an energizing command whose numeric
argument has no `min` and `max`, missing `notes`. Warnings fail CI for descriptors in `drivers/`.

Then add the file to the `BUILTIN` list in `crates/hwmcp-driver/src/lib.rs`, and:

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
5. Set `status = "verified"` and put a real `*IDN?` reply in `idn_examples`.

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

### NanoVNA V2 binary protocol

`protocol = "nanovna_v2"` is for analyzers of the NanoVNA V2 (S-A-A-2) family, the LiteVNA included.
Connect with `nanovna2:///dev/ttyACM0`. Templates use the adapter's dialect:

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

### Ubertooth

`protocol = "ubertooth"` is for the Ubertooth One (and Zero). Connect with `ubertooth://`. Templates use
the adapter's dialect:

| Template | Meaning |
|---|---|
| `BOARD?`, `FW?`, `COMPILE?`, `API?`, `SERIAL?`, `PARTNUM?` | what the device is and runs |
| `CHANnel?` / `CHANnel {mhz}` | centre frequency in megahertz, 2268 to 2794 |
| `MODulation?` / `MODulation {mode}` | `BT_BASIC_RATE`, `BT_LOW_ENERGY`, `80211_FHSS`, `NONE` |
| `LED:USR?`, `LED:RX?`, `LED:TX?` / `LED:USR {state}` … | the lights |
| `HGM?` / `HGM {state}` | receive high-gain mode |
| `SQUELCH?` / `SQUELCH {level}` | squelch threshold, -128 to 127 |
| `PAEN?`, `PALEVEL?`, `V18?` | amplifier enable, amplifier level, 1.8 V rail: read only |
| `PING?`, `STOP` | check the device answers; return the radio to idle |
| `SPECAN? {start} {stop} {passes}` | scan between two frequencies in hertz; a line `frequency peak_dbm average_dbm` per megahertz |

There is no template for anything that transmits, rewrites radio registers, resets the device or touches
its firmware, and a message outside this table is answered with an error without anything being sent.
`STOP`, and with it every scan, resets the channel to 2441 MHz and switches the lights and high-gain
mode off: that is the firmware's idle routine, not the adapter's choice.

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
