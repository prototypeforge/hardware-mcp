# 0005. Cameras take pictures through `screenshot`

- Status: Accepted
- Date: 2026-12-26

## Context

Much on a bench can only be seen: the display of a meter without an interface, an LED, whether a wire is
where it should be. A camera lets the model look, and one with motors can look at several things in turn.

The core already has a way to hand over an image, the `screenshot` tool: one query, one binary block, saved
as a file and shown to the model. But the descriptor format allows it for SCPI instruments only, because
nothing else had blocks. Adapters answer in text and may also answer in blocks (`Transport::read_block`), yet
a descriptor for one cannot declare a picture.

A camera is also different from every other device here: it sees people.

## Decision

- A camera is a device like any other, with the new class `camera`.
- `[capability.screenshot]` is allowed for devices with an adapter. The query and the block stay as they are.
- There is no new tool. `screenshot` is "the display of an instrument, or what a camera sees".
- Taking a picture is a `read`, like every screenshot. What protects people is this, and an adapter for a
  camera must keep to it:
  - discovery only lists a camera. It is opened when the user connects it, by its address;
  - connecting does not switch the video on. A picture switches it on for as long as it takes;
  - a camera in its privacy mode refuses pictures and motion, and the command that ends the privacy mode is
    `actuate`, so by default the model cannot end it.
- The tool tells the model to take pictures only when asked, and that numbers read off a picture may be wrong.

## Does it touch the core?

Yes: the class in `hwmcp-core`, one condition in `hwmcp-driver`, and words in `hwmcp-server`. An adapter
cannot do it alone, because the descriptor format is what refuses. It makes sense without any particular
camera: an adapter for an instrument with a display of its own can now hand over a screenshot too.

## Consequences

- A camera needs a descriptor and an adapter and no other change.
- Pictures are files in the data directory, and in a transcript when the operator records sessions
  (`--record`). Whoever records a session with a camera should look at it before sharing it.
- A picture over 1 MB is saved and not shown to the model. Cameras choose a default size below that.
- Moving pictures are not part of this.

## Alternatives

- **A `snapshot` or `photo` tool.** `snapshot` already means the settings of an instrument, and a second tool
  that does what `screenshot` does would have to be chosen between on every call. Rejected.
- **Pictures as `actuate`.** Safer by default, but the same query is a harmless read on an oscilloscope, and
  the operator would have to allow every actuation to be allowed one picture. Rejected in favour of the
  privacy mode; a safety class per capability can be added if this proves too open.
- **Return pictures as text from an ordinary command.** They would fill the conversation. Rejected.
