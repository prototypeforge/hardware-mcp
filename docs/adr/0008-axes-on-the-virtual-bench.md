# 0008. Charts on the virtual bench have axes the operator can set

- Status: Accepted
- Date: 2026-12-29

## Context

A tile on the virtual bench draws the recent readings of one value as a line. The line has no axes and is
always stretched from the lowest to the highest reading, so 1 mV of noise on a steady 3.3 V fills the tile
and looks like a fault. The page keeps the last 240 readings, which is 2 minutes or 40 depending on the rate
of the tile, and nothing says which.

Two rules limit the choice. The bench only reads, and only values a driver marks `dashboard`. The daemon
stores the layout, but no readings.

This came up with #50.

## Decision

- Each chart has a time axis and a value axis. By default it shows the last 2 minutes, on a scale that fits
  the readings, ends on round numbers and does not draw noise at full height.
- The operator can set both: 10 seconds to 1 hour, and a usual scale for the unit or one of their own.
- What is set belongs to the layout. A tile in `virtual-bench.json` may have three more fields:

  | Field | What it is |
  |---|---|
  | `span_s` | the seconds shown, held between 10 and 3600 |
  | `low`, `high` | the ends of the value axis, in the unit of the value |

  They are optional. `low` and `high` come together, with `low` less than `high`; a layout that breaks this
  is refused.
- Looking back in time is not saved. It belongs to the open page.
- The page keeps the readings of the last hour, as long as the longest chart. The daemon still stores none.
- Time without readings is a gap in the line, not a line across it.

## Does it touch the core?

Yes, but only `hwmcp-server`: the page `bench.html` and the layout in `board.rs`. The charts are part of the
server, so no descriptor, adapter or bridge plugin could add this. Drivers, the descriptor format, sessions
and the policy do not change, and neither does what the bench may read or how often.

## Consequences

- A steady value looks steady, and two charts can be compared because their scales can be made the same.
- The axes are the same in every browser, like the rest of the layout.
- Layouts saved before are read and written as before. An older server ignores the new fields, and drops them
  the next time the layout is saved.
- A page holds more: up to 7200 readings per tile at the fastest rate.
- Reloading the page still starts the charts anew.
- The page gets about 300 lines longer, and the drawing is ours to maintain.

## Alternatives

- **Only a better automatic scale.** It solves the noise, but charts cannot be compared or held still.
- **Keep the axes in the browser.** The server would not change, but the layout would no longer be the same
  in every browser.
- **Store readings in the daemon.** Charts would survive a reload. It needs rules for how much is kept, where
  and for how long, which is a decision of its own.
- **A chart library.** Less code of ours, but a dependency to ship and update inside a page that loads nothing
  from outside.
