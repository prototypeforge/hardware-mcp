# 0001. Devices stay out of the core

- Status: Proposed
- Date: 2026-12-22

## The statement

> **hardware-mcp is a small core that knows no device, and a library of devices that know nothing of each
> other.** Supporting a device means adding files. It does not mean editing the core, and it does not mean
> editing another device.

## Context

The value of the project is the number of instruments it supports, and most of them will come from people
who own one and want it to work. They work in parallel and do not know each other.

Until now a device with a protocol of its own had to add a line, a match arm or a function to about a
dozen shared files: the address parser, the session manager, discovery, the lint, the simulator list, the
documentation and the changelog. Two such pull requests always conflicted, and a reviewer had to look for
the effects of a new gadget on every other instrument.

The core decides what may be sent to hardware that can be damaged. It should change rarely, and for
reasons that concern every device.

## Decision

**What the core is.** Every crate except `hwmcp-devices`: core types, transports, shared protocols (SCPI,
Modbus, serial shells), the descriptor model, sessions, the policy, discovery and the server. The core
has no code for one particular device.

**What a device is.** Its own files, all of them new:

| Always | Only with a protocol of its own |
|---|---|
| `drivers/<vendor>/<product>.toml` | `crates/hwmcp-devices/src/devices/<device>/` |
| `docs/devices/<driver id>.md` | `crates/hwmcp-devices/tests/<device>.rs` |
| `changelog.d/<name>.added.md` | |

The build finds them. There is no list to edit, and lists that every device would have to edit are not
introduced.

**Take the first step that is enough:**

1. **A descriptor.** Data, no code. Right for anything that speaks SCPI, Modbus or a serial shell.
2. **A bridge plugin**, when the device needs a vendor library or another language.
3. **An adapter** in `hwmcp-devices`, when the device has a protocol of its own.
4. **A change to the core**, only if the device cannot be supported without it and the change makes sense
   without that device. It is a separate pull request with an ADR, merged before the device.

**What contributors keep in mind:**

- **Safety is not the device's choice.** A device describes what its commands do: `read`, `configure`,
  `actuate`, `dangerous`. The core decides whether they run. An adapter never goes around the policy, and
  refuses messages outside its dialect without sending anything.
- **A device leaves things safe.** If it switches something on for a session, it says what happens on
  disconnect.
- **Devices do not depend on each other.** What two of them share moves to the core, by step 4, once
  there are two.
- **Every device can be worked on without owning it.** An adapter comes with a simulator, and tests that
  run against it.
- **Say what is known.** `verified` means it ran on the real instrument. Everything else is `untested`,
  and the notes say what the driver was written from and what it leaves out.

## Does it touch the core?

Yes, once: this decision needed the `Adapter` trait and the build scripts that find the files. They exist
so that later devices do not touch it.

## Consequences

- Two pull requests that each add a device do not conflict, unless both add a library dependency
  (`crates/hwmcp-devices/Cargo.toml` and `Cargo.lock` are still shared).
- A review of a device is a review of its files.
- The core cannot special-case a device, so the `Adapter` trait has to be able to express what devices
  need. When it cannot, extending it is a core change.
- The README's support table and the changelog are put together at a release, so they lag behind `main`.
- `cargo fmt` does not see files that a build script adds; `scripts/fmt.sh` does.

`crates/hwmcp-devices/tests/adapters.rs` and `crates/hwmcp-driver/tests/library.rs` check the parts of this
that can be checked.

## Alternatives

- **Edit the shared lists and resolve the conflicts.** What we did. It costs every contributor a little
  and the maintainer a lot.
- **A crate per device.** Stronger separation, but every device would need a manifest and an entry in the
  dependencies of another crate, which is a shared list again.
- **Load adapters at run time.** Rust has no stable interface for that. Bridge plugins already cover
  devices outside this repository.
