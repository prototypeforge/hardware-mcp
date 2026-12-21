# Review fix plan

A code review of `main` at `756907c` (v0.1.0-alpha.4) found five high-severity defects, a set of
medium ones and a tail of smaller ones. This file is the plan for fixing them, most critical first.
Each milestone is one coherent set of changes with its own regression tests, and is ticked off here
as it lands.

Severity: **H** high, **M** medium, **L** low. "Repro" names the behaviour a regression test pins.

| Milestone | What it closes | State |
|---|---|---|
| F1 | Safety policy can be bypassed (4 high, 1 medium) | **done** |
| F2 | A late reply makes a session return wrong data (1 high) | **done** |
| F3 | Hangs and unbounded memory against a misbehaving peer | **done**, one item open |
| F4 | What a client can reach: connect targets, discovery, saved files | **done** |
| F5 | Daemon and stored-state correctness | **done** |
| F6 | Device adapters: Bus Pirate, Ubertooth, Modbus, shell | **done except Bus Pirate** (waits for #5) |
| F7 | Build, CI and release hardening | **done** |

## F1. The safety policy cannot be bypassed

The policy is the product's safety promise, so its holes come first.

- [x] **H `raw = "queries"` lets writes through on shell devices.** A command counts as a read when
  its first word ends in `?`, and the shell adapter strips that `?`. Repro: `sweep? start 123456789`
  is sent under `queries`. Fix: classify raw commands per protocol. On shell devices only a line
  that is one of the driver's own read queries counts as a read. On SCPI, queries known to have side
  effects (`*TST?`, `*CAL?`, calibration and diagnostic subsystems) do not count as reads.
- [x] **H Output-affecting commands run under the default policy.** A command without a `safety`
  key is `configure`, which is always allowed. Repro: over-voltage protection off on a DP832, and
  generator amplitude and offset, with actuate denied. Fix: class protection settings, generator
  output levels and preset recall as `actuate`; make `lint` refuse a power supply, signal generator
  or electronic load driver whose writing commands do not state their class.
- [x] **H A confirmation can be executed on another instrument.** The alias is looked up before
  the prompt and again after it. Repro: rename while the prompt is open; the approved command
  reaches a device whose own rule denies it. Fix: look the session up once and send on that
  session's own channel; a session that ended or was renamed away fails the request.
- [x] **H Address-keyed device rules can be sidestepped.** Addresses are compared as text. Repro:
  a rule on `tcp://127.0.0.1:P` is missed by `tcp://localhost:P`, `tcp://127.1:P`; the same
  spellings open the same instrument twice. Fix: compare where an address leads (resolved IP and
  port, canonical device path, baud ignored), for rules and for the "already connected" check.
- [x] **H Two concurrent connects to one address both succeed.** Fix: reserve the place before the
  handshake and release it when the connect finishes or fails.
- [x] **M Operator limits miss preset recall and differently named commands.** Repro: a 5 V limit
  on `output.voltage` does not stop `memory.recall`. Fix: preset recall is `actuate` (above), and
  a device with any limit refuses commands the driver marks as loading stored settings; a global
  limit that matches no command of a connected driver is reported at connect.

## F2. A late reply cannot shift later answers

- [x] **H Stream transports (TCP, serial).** After a read timeout or a protocol error the stream is
  marked out of step and is brought back before the next exchange: input is drained until quiet
  within a bound, and the session checks it with a sentinel query. `SYST:ERR?` is not sent on an
  out-of-step stream. Repro: one slow reply, then `FAST?` returns the previous answer.
- [x] **H Shell adapter.** Output of a command whose reader gave up is discarded, not queued.
- [x] **H NanoVNA V2 adapter.** A receive timeout re-runs the connect-time resynchronisation.
- [x] **M Over-long line.** A line past the size limit is an error and consumes to its terminator.
- [x] **M Block errors.** `#0` and oversize headers leave the stream out of step, not misaligned.
- [x] **L** `parse_f64` rejects trailing text; HiSLIP keeps a partial message across a timeout.

How it works: a transport says whether it is a bare stream (`Transport::unframed`), can report input
nobody is waiting for (`has_unread_input`) and can discard it (`discard_input`). `ScpiClient` marks
itself out of step after any failed read on such a transport, and before the next write discards
input, sends `*IDN?` and reads until the identification it saw at connect comes back. Transports
whose framing ties replies to requests (HiSLIP, VXI-11, USBTMC, Modbus TCP) are unaffected.

Known limit: a session recorded while unasked-for input triggered a resynchronisation replays with a
mismatch, because the replay cannot know that input was waiting.

## F3. A misbehaving peer cannot hang or exhaust the server

- [x] **M** Stale-byte drains (Modbus, NanoVNA V2) are bounded in time.
- [x] **M** VXI-11 and USBTMC multi-round reads get one overall deadline and require progress.
- [x] **M** The text-instead-of-block path is bounded (300 MiB was buffered in the repro). Done with F2.
- [x] **M** Quantity exponent overflow (`1e2147483647k`) is rejected.
- [x] **M** Waveform memory: blocks limited to 16 MiB and records to 4,000,000 samples. A per-capability
  block limit and a compact sample type are left for later; the limits bound the cost today.
- [x] **L** Every write, and the HiSLIP connect, is under a timeout; a closed session's stuck task is
  stopped after a grace period. Not covered: the Bus Pirate adapter's write (F6).
- [ ] **L** Transcripts: large blocks recorded by length and hash; writes off the device task.
  **Open**: with blocks limited to 16 MiB the cost is bounded, and recording a hash instead of the data
  would make such sessions impossible to replay. Needs a decision, not a patch.

## F4. What a client can reach

- [x] **M** `connect` targets: simulators, USB devices, plugins and plugged-in USB serial adapters
  always; network hosts and other serial ports only when discovered, saved, connected by the config
  file or allowed by the operator (`--allow-connect`, `[policy] connect`). Checked before the address
  is resolved. Errors no longer echo a non-instrument's reply.
- [x] **M** Serial-style addresses accept device paths only (`/dev/...` without `.`/`..`, or `COMn`).
- [x] **M** Discovery: a service is at its sender's address; text is stripped and capped; at most 256
  services per search.
- [x] **M** Data directory: per-user by default, private permissions, no symlink following; a
  directory others can write to is refused. The bench file no longer falls back to the temp directory.
- [x] **L** Device-reported text: length-capped, control and text-direction characters removed, kept
  out of the confirmation prompt. The server's instructions tell the client to treat it as data; it
  is not marked field by field.

Known limits: trust is per host, so allowing an instrument allows every port on that host. A host
name is trusted as a name; what it resolves to can change. An announcement's sender address can be
forged by someone on the same network segment, who could then get that address listed.

## F5. Daemon and stored state

- [x] **M** Saved devices: changes merge with the file on disk under a lock file; a running server
  reloads what another program saved; addresses stored and compared canonically.
- [x] **M** Token in the URL is percent-decoded before comparison.
- [x] **L** `restore` publishes an event and reports a snapshot taken on another unit. It does not
  refuse it: copying a setup to a second instrument of the same model is a normal use.
- [x] **L** Auto aliases respect the 64-character rule.
- [x] **L** Live view survives a daemon restart (event ids name the server run); any loopback listen
  address works; the tunnel check covers more proxy headers; hardening headers on every response and
  a content security policy on the page.
- [x] **L** Saved data has a retention limit (`--data-limit`, default 1 GiB and 5000 files);
  `discover --wait nan` is rejected; saved devices connect under a lock of their own.

Known limits: the lock is a file next to the bench, not an OS lock (the minimum Rust version has
none); a lock left behind is ignored after 30 seconds. A change another program made is noticed by
the file's time and size.

## F6. Device adapters

- [ ] **L** Bus Pirate: sensor identity checked before ranging setup; supply off on disconnect;
  the module's "never forwards caller bytes" statement made true or corrected; its write under a
  timeout. **Waiting:** pull request #5 rewrites the same file; these follow once it is decided.
- [x] **L** Ubertooth: the radio is stopped when the scan request itself fails; the scan and the
  stop step each have a wall-clock deadline.
- [x] **L** Modbus: protocol identifier and announced length validated on TCP; write echo checked;
  odd byte counts refused; reads over 125 and writes over 123 registers refused.
- [x] **L** Shell: buffer reset on overflow; prompt search no longer rescans; template
  substitution is single-pass.

## F7. Build, CI and release

- [x] Actions pinned to commits; advisory scan in CI (and weekly); Dependabot; `SECURITY.md`.
- [x] Releases only from `main`, with build attestations.
- [x] Overflow checks on in release builds; the `claude/**` CI trigger removed.

Left to the repository owner, because they are settings and not files: branch protection for `main`
(require the CI jobs), private vulnerability reporting (Security tab), and Dependabot alerts.
The release workflow changes run for the first time at the next release.
