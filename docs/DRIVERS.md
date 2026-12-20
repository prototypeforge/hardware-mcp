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

Add the file to the `BUILTIN` list in `crates/hwmcp-driver/src/lib.rs`, then:

```sh
scripts/test.sh -p hwmcp-driver      # the descriptor loads; ids, types and templates are consistent
scripts/test.sh -p hwmcp-session     # every measurement and command renders and runs against a scripted instrument
hardware-mcp drivers                 # it is in the library
```

To try a descriptor without rebuilding, keep it in a folder of its own and pass `--drivers <dir>`.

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
3. Replace the serial number if you would rather not publish it (in the `*IDN?` reply near the top).
4. Save it as `drivers/<vendor>/sessions/<what-it-covers>.session`.
5. Set `status = "verified"` and put a real `*IDN?` reply in `idn_examples`.

From then on the test suite replays the transcript on every change: if an edit to the descriptor or to the
server would send the instrument anything different, or read a reply differently, the build fails.

A transcript is a regression test for what it exercised, nothing more. Commands you did not run while
recording are still unverified, so record generously.
