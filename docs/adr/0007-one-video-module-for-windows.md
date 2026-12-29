# 0007. Cameras share one video module on Windows

- Status: Accepted
- Date: 2026-12-27

## Context

USB cameras and capture sticks follow the USB video class, and Windows has a driver for it. Programs reach it
through Media Foundation: list the devices, open one, choose a format, receive frames on a thread of the
system's, read and set the standard controls. That takes about 400 lines, much of it `unsafe`, and none of it
depends on which camera it is.

The EMEET PIXY brought this code into its own folder. The HAGiBiS THB03 capture stick (#39) and the InfiRay P2
Pro thermal camera (#42) need the same, and both pull requests copied it. ADR 0001 says that what two devices
share moves to the core.

## Decision

- `hwmcp-transport` has a module `video`, on Windows only. Its `VideoDevice` is one camera or capture stick,
  found by its USB ids and, if there are several, by its serial number.
- It hands over **frames as the device sent them**, and the formats and controls the device reports. What a
  frame means stays with the adapter: a JPEG for the PIXY and the THB03, temperatures for the P2 Pro.
- The adapter chooses the format, by ranking those the device offers.
- It keeps the rules of ADR 0005 that concern the video: opening a device leaves the video off, and closing
  it turns the video off.
- It is an ordinary blocking type, not a `Transport`: what the model may ask of a camera is still decided by
  the adapter's own dialect.
- The PIXY uses it from the start. What the driver does stays the same.

## Does it touch the core?

Yes: a new module in `hwmcp-transport`, and its dependency on the `windows` crate, which `hwmcp-devices`
already has. Devices do not depend on each other, so there is no other place for it. The module knows no
device: USB ids and names come from the adapter.

## Consequences

- The next USB camera on Windows is a descriptor, an adapter and a simulator, without `unsafe` code for the
  video. For the THB03 and the P2 Pro, about 400 and 350 lines go away.
- A mistake in it affects every camera, and so does its correction.
- `hwmcp-transport` takes longer to build on Windows. Other systems do not build the module.
- Linux is not part of this. Only the PIXY uses Video4Linux so far, and its code stays with it until a second
  device needs it.

## Alternatives

- **A shared folder in `hwmcp-devices`.** Smaller, but devices would then depend on a part of their own crate
  that is neither a device nor core, which ADR 0001 does not have.
- **A crate for cameras** (`nokhwa`, `opencv`). They bring much more than this, and the controls and raw
  formats needed here would still have to be reached past them.
- **One module for Windows and Linux now.** The common part would be drawn from a single Linux user. Better
  decided when there are two.
