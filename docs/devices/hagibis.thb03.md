# HAGiBiS THB03

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `hagibis.thb03` | HAGiBiS THB03 HDMI capture stick (USB 345f:2131), Windows only | **verified** on one stick (Windows 11), with an oscilloscope on its input | pictures of the HDMI input up to 2560x1440 through `screenshot`; brightness, contrast, hue, saturation. No sound, no moving pictures |

An HDMI input for the computer, which passes the signal on to a monitor. It lets the model see the screen of
anything with an HDMI output: an oscilloscope, a single-board computer, a machine that does not start.

`hagibis-thb03://` opens the only stick plugged in and `hagibis-thb03://<usb-serial>` one of several; discovery
lists each. On Windows nothing has to be installed. On Linux and macOS the address is refused with that
explanation, and `sim://hagibis-thb03` works everywhere.

## Taking pictures

`screenshot` takes a picture of what is on the input. With the video off it switches it on, waits 1.5 s and
switches it off again: about 1.7 s in all. With `video.enabled` on, a picture is there within 0.1 s, or 1.5 s
after switching the video on or changing `video.size`. The stick scales its input to `video.size`; the text on an
oscilloscope's screen was easy to read at 1920x1080.

Only one program can have the video. If that is another one, a picture fails saying so; settings still work.
Connecting leaves the video off, and disconnecting switches it off.

A picture shows whatever is on that screen, and a session recorded with `--record` holds the pictures it took.

## Which stick this is

The USB ids belong to the MS2131, a chip by MacroSilicon that other makers use too. Such a stick is listed and
opened as well, but none was tried; `status.all` says what name a stick gives itself, "Hagibis" for the THB03.

## Not covered

- Whether there is a signal on the input, and in which format. The chip knows, but the registers that say so are
  not documented for the MS2131. Nothing is sent to its HID interface, which can also overwrite its firmware.
- Sound. The computer sees the stick as a microphone as well.
- Moving pictures, and the YUY2 and NV12 encodings that `status.formats` lists.
- Linux and macOS.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-26 | THB03, firmware 31.00 | Windows 11 | every command: pictures of a Rigol DHO914's screen with the video off and on, at all 11 sizes; the four settings at 0, 50 and 100, seen in the picture; reset; a second program asking for the video; reconnecting | an input without a signal; sources other than 1080p; several sticks at once | [session](../../drivers/hagibis/sessions/thb03-31.00-oscilloscope.session) |
