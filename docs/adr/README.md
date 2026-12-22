# Architecture decision records

An ADR is a short file that records one decision about how this project is built, and why. Read the
accepted ones before a larger contribution; reviews refer to them by number.

Start with [ADR 0001](0001-devices-stay-out-of-the-core.md). It is the architectural statement of the
project, and the others follow from it.

## When a change needs one

Write an ADR when the change:

- adds to or alters the **core**: any crate except `hwmcp-devices`;
  a bug fix, a test or a refactoring without visible effect does not need one,
- adds a transport, a protocol shared by several devices, a capability or a tool,
- changes the safety policy, or what a safety class means,
- changes the descriptor format or the `Adapter` trait,
- goes against an accepted ADR.

**Adding a device does not need one.** If it seems to, that is usually a sign that the device is reaching
into the core.

## How

1. Copy [`template.md`](template.md) to `NNNN-short-title.md` with the next free number. If another pull
   request takes the number first, the later one to be merged renumbers. There is no list to update: this
   folder is the list.
2. Set the status to `Proposed` and open a pull request. For a core change, propose the ADR first or in
   the same pull request, never afterwards, and keep both apart from the device that prompted them.
3. The discussion happens in the pull request. A maintainer accepts by setting `Accepted`, or `Rejected`:
   a rejected ADR is worth keeping when the idea is likely to come back.
4. An accepted ADR is not rewritten. A new one replaces it: the old one becomes
   `Superseded by NNNN`. Fixing typos and links is fine.

Keep it to a page. Say what was given up, not only what was gained.
