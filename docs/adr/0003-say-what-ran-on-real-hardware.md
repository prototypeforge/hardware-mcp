# 0003. Say what ran on real hardware in one way

- Status: Proposed
- Date: 2026-12-22

## Context

Whoever connects an instrument, a person or a model, needs to know whether its driver has met one. Today
that is said in several ways that do not agree:

- **Too few states.** A definition is `verified`, `untested` or `simulated`. `ftdi.ft4232h`, which ran
  in part on a real board, is `untested`, and so is `rigol.dp800`, which nobody has connected. Clients see
  only this field, as `driver_status`.
- **No clear meaning of `verified`.** In the README it was that the maintainer has run it, in ADR 0001 that it
  ran on the real instrument. Neither says how much of it has to have run.
- **Free text for the rest.** The device pages say "untested on hardware", "simulator only", "written and
  simulated", "partly tried" and "contributor-tested". The first three mean the same. The library test
  compares a page with its definition only for `verified`.
- **What was tested is hard to find.** Some pages say it in their text, some not at all.

## Decision

**Four states**, in the definition's `status`:

| `status` | Means |
|---|---|
| `simulated` | The definition is for a simulator |
| `untested` | It has not run on the real product. A simulator does not count |
| `partly_verified` | Some of its commands have run on the real product |
| `verified` | Every command has. The page names conditions that were not tried, such as a load |

It is not called `partial`, because `coverage = "partial"` already says how much of the product is mapped.

**It does not matter who tested**, the maintainer or a contributor. What counts is that the page says what
ran. Changing a protocol or a command that was tested puts its row back to "not since the change".

**The page says it in the same words.** The status in its table begins with `**untested**`,
`**partly verified**` or `**verified**`; details may follow. If it is not `untested`, the page has this
section, and otherwise it does not:

```markdown
## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-22 | FT4232H | Windows x64 | connect, pin levels, internal loopback | I2C, SPI, JTAG and UART with a device | [session](...) |
```

Evidence is a recorded session where there is one, otherwise "none kept". Serial numbers are replaced.

**A test keeps both together**: the library test compares all states with the page and asks for the section.

**No status per command.** Recorded sessions already show it: `hardware-mcp driver coverage --sessions
drivers` lists what none of them has exercised.

## Does it touch the core?

Yes, `hwmcp-driver`: `status` gets a fourth value, and its test compares more. A definition has no other
field a client could read this from, and free text in `notes` is what does not work today. No device is
special-cased.

## Consequences

- A client can tell a driver that has met its device from one that has not.
- All pages of `docs/devices/` change once, in the pull request that implements this. Five definitions
  become `partly_verified`: `buspirate.5`, `ftdi.ft4232h`, `robotell.usb_can`, `wch.ch9143` and
  `weact.power_monitor_mini`. Whether the NanoVNA and LiteVNA stay `verified` is for whoever ran them to
  say; their pages have no details yet.
- A version from before this change refuses a definition with the new value, given with `--drivers`.
- A page can still claim too much. A session is better evidence than a sentence, but it is not required.

## Alternatives

- **Only agree on the wording of the pages.** No change to the core, but a client would still see
  `untested` for a tested driver.
- **`verified` for everything that ran at all.** One state fewer, but it would hide that, for example, the
  buses of the FT4232H have run on the simulator only.
- **A status on every command.** Exact, but nobody would keep it up to date.
