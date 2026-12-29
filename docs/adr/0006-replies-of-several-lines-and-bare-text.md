# 0006. Replies of several lines, text without quotes and two-byte samples

- Status: Accepted
- Date: 2026-12-27

## Context

A descriptor describes what a command takes and what it answers. Three things that SCPI instruments do
cannot be written in one:

- **A reply that is not one line.** Tables, such as decoded bus data or a list of peaks, come either as a
  definite-length block (`#9000000026...`) or as plain lines with an empty one at the end. Read as a line,
  the first is a strange text and the second leaves its other lines waiting, to be taken for the answers to
  later queries.
- **Text without quotes.** `string` is sent in double quotes, as the SCPI standard has it. Some instruments
  take the quotes as part of the name, so a file saved with them cannot be found again or is refused.
- **Samples of two bytes.** The `rigol` waveform decoder knows one byte per sample. Newer oscilloscopes of
  the same maker have converters of 12 bits, and say in the same preamble that a sample has two bytes.

This came up with the Rigol DHO900 (#38), whose descriptor uses the new types 18 times. None of it is
particular to that oscilloscope.

## Decision

The descriptor format gains three types.

| Type | Where | What it is |
|---|---|---|
| `text` | arguments and replies | ASCII text sent as it is |
| `block` | `returns` only | text that arrives as a definite-length block |
| `lines` | `returns` only | text of several lines, ended by an empty one |

- `text` refuses whatever could end the argument: quotes, commas, semicolons and control characters. So it
  cannot smuggle in a second command, which the quotes of `string` otherwise prevent.
- `block` and `lines` as the type of an argument are a mistake in the descriptor, found when it is loaded.
- A block handed on as text is cut at 64 KiB and says so. A reply of lines that does not end within 64 KiB
  is an error, and the connection is brought back in step before the next query.
- The `rigol` decoder reads the number of bytes per sample from the preamble, which has always carried it.
  Nothing changes in a descriptor.

## Does it touch the core?

Yes: `hwmcp-driver` (the types and the decoder), `hwmcp-protocol` (reading lines) and `hwmcp-session`
(choosing how to read). A descriptor cannot say it without them, and an adapter for an instrument that speaks
plain SCPI would be the second step where the first is enough (ADR 0001).

## Consequences

- Instruments with tables, file names or 12-bit samples need a descriptor and nothing else.
- Descriptors that exist keep their meaning. One that uses a new type does not load in an older server.
- There are two ways to send text. `string` stays the right one unless the instrument is known to need `text`.
- The model gets a table as text and has to read its columns itself.

## Alternatives

- **Detect a block by its `#`.** No new type, but a line may start with `#` too, and a reply would change its
  meaning with its first character. Rejected.
- **One type, `table`, for both kinds of reply.** They differ in how the end is found, and the descriptor's
  author is the one who knows. Rejected.
- **An option `quotes = false` on `string`.** The same thing in a longer form, and it hides that other
  characters are allowed. Rejected.
- **Parse tables into rows.** Every instrument has columns of its own. It can be added on top.
