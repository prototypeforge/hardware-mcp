# 0009. Sequences: many steps in one call

- Status: Proposed
- Date: 2026-12-30

## Context

A model pays for every tool call with a round trip, and reads the whole conversation again each time.
"Set 20 voltages and measure voltage and current at each" is 60 calls. The instrument is busy for a few
seconds of that; the rest is waiting for the model, with uneven spacing between the readings.

Device commands are not tools here, so the breadth of a device already costs nothing. What is left is
the number of calls, and about 5,700 tokens of tool descriptions that every session carries.

## Decision

- A new tool, `sequence`, takes a list of steps: a device command, a measurement or a wait. One loop
  variable (`for`), a number of passes (`repeat`) and a period (`every_s`) say how often they run. What the
  steps read comes back as one table; more than 100 rows go to a CSV file, with a summary.
- It is data, not a program. There are no conditions and no expressions, and no code from the model runs.
- It is no new way to an instrument. Every step of every pass is validated and checked against the policy
  before the first is sent. Exactly what was checked is sent, to the session it was checked for.
- Where the policy says `confirm`, the user is asked once for each device, with every different message
  listed. More than 30 different ones are refused: nobody would read them.
- The first error ends it, and the rows up to there are returned. `finally` steps run in any case, also after
  a cancellation, so an output can be switched off.
- At most 2,000 steps and 300 seconds.
- Tool descriptions are kept short, and a test limits their size. What only some sessions need is given on
  demand: address forms by `connect`, commands by `describe`.

## Does it touch the core?

Yes: `hwmcp-session` (the sequence), `hwmcp-server` (the tool, the descriptions), and `hwmcp-driver` (one-line
commands in the overview, the search). No device changes. A plugin could not do it, because the policy and the
sessions are in the core.

## Consequences

- Fewer calls and evenly spaced readings; numbers are in the pull request.
- Another client can use the device between two steps, as it can between two calls.
- In the live view a sequence is one entry, plus one for every command that changes something.
- `describe` leaves out empty capabilities, and for small devices has `commands` instead of
  `command_groups`. Programs that read it may need a change.
- A client that gives up on a call after less than 300 seconds may cancel a long sequence.
- `capture`, `sweep`, `spectrum` and `screenshot` are not steps yet.

## Alternatives

- **Run code from the model**, as Cloudflare's Code Mode does: more flexible, but it needs a sandbox, and
  what it will send cannot be checked or shown to the user beforehand.
- **A batch of calls without a loop**: the model would still write out all 60 steps.
- **Leave it to the client**: some can call tools from a script, most cannot, and the timing stays uneven.
