# EMEET PIXY

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `emeet.pixy` | EMEET PIXY webcam (USB 328f:00c0), Windows and Linux | **partly verified** on one camera (Windows 11, and Linux in WSL 2 with pictures up to 1280x720): pictures, motion and settings; tracking only switched on and off | pictures up to 3840x2160 through `screenshot`; pan, tilt, zoom, presets, tracking, privacy mode, focus, exposure, white balance, picture settings, orientation, gestures, microphone mode |

`pixy://` opens the only PIXY plugged in and `pixy://<usb-serial>` one of several; discovery lists each. On
Windows nothing has to be installed: pictures and the standard controls go through Media Foundation, the
camera's own reports through the HID class driver. On Linux they go through Video4Linux, on the kernel's
`uvcvideo` driver, and `/dev/hidraw*`. On macOS the address is refused with that explanation, and `sim://pixy`
works everywhere.

## Access on Linux

Usually only root may open `/dev/hidraw*`. Save this as `/etc/udev/rules.d/70-emeet-pixy.rules`:

```
SUBSYSTEM=="video4linux", ATTRS{idVendor}=="328f", ATTRS{idProduct}=="00c0", MODE="0660", GROUP="plugdev", TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="328f", ATTRS{idProduct}=="00c0", MODE="0660", GROUP="plugdev", TAG+="uaccess"
```

Then run `sudo udevadm control --reload` and plug the camera in again. It gives access to members of `plugdev`
and to whoever is logged in at the computer; where that group does not exist, name another one.

In WSL 2 the camera has to be passed on with [usbipd-win](https://github.com/dorssel/usbipd-win), and the
modules loaded with `sudo modprobe -a vhci-hcd uvcvideo usbhid hid-generic`. Pictures up to 1280x720 came
through that way; at 1920x1080 and above no frame arrived, also in a small program without this driver. So set `video.size` to 1280x720 there: the default of 1920x1080 times out.

## Looking around

`screenshot` takes a picture. With the video off it switches it on, waits 2.5 s until exposure and focus have
settled, and switches it off again: about 3 s in all. With `video.enabled` on, a picture is there within a
second or so. `aim.pan`, `aim.tilt` and `aim.home` return when the camera has arrived, and the next picture
waits a further second for the focus. Without zoom the picture is about 62 degrees wide, measured by matching
39 pictures taken all around. Positive is to the left (as seen in the picture) and up.

Only one program can have the video. If that is another one, a picture fails saying so; aiming and settings
still work.

## Privacy

Nothing opens the camera before it is connected by its address, and connecting leaves the video off.
`privacy.begin` folds the lens into the base and is always allowed. While it is folded, pictures, video, motion
and tracking are refused, and `privacy.end` is classed `actuate`, so a model can end the privacy mode only if
the operator allows it (`--allow-actuate`, or `--allow-actuate=confirm` to be asked). Any other program on the
computer can still end it. Disconnecting switches the video off and leaves the mode as it is.

A session recorded with `--record` holds the pictures it took.

## The protocol

Reports are 32 bytes: `09 GROUP A B 00 LEN 00 LEN DATA`, with the length given twice; a question without data
is only the first four bytes. Answers repeat the head, and those about the motors come with 0x60 added to the
group. It was written from the notes of three MIT-licensed projects:
[omarchy-pixy-webcam](https://github.com/osszoi/omarchy-pixy-webcam),
[emeet-pixyd](https://github.com/LarsArtmann/emeet-pixyd) and
[pixy-control](https://github.com/aronpc/pixy-control). No code was taken. Where they disagree, one camera with
firmware 20.04 decided:

- The byte that turns gestures on or off is the second of the answer, not the last.
- Modes: 0 standing still, 1 tracking, 2 privacy, and 3 for the first two while nobody watches the video.
- A changed mode and a saved preset can show only at the second look, and some answers get lost. So every
  setting is read back, and sent again if it did not take.
- The motors report the angle they are told and the one they are at. The standard controls only repeat what
  they were last told, so the angles here come from the motors.
- A preset keeps the angle the camera is at, which can be a degree beside the one asked for.
- Tilting below about -52 degrees folds the camera into its base, so the driver stops there.

The projects also list reports that reset, pair, rename or update the camera. None is sent, and the simulated
camera fails a test that sends anything it does not know.

## Not covered

- macOS.
- The position the camera takes at power-on: it can be read, but no way to undo setting it is known.
- The PIXY 2K (328f:0118), described as speaking the same protocol. Not tried, and not recognized.
- Sound, and moving pictures.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-26 | PIXY, firmware 20.04 | Windows 11 | pictures at 1920x1080 with the video off and on; pan -150 to 150, tilt -52 to 30; zoom; presets; privacy mode, its refusals and its end; a second program asking for the camera; settings written, read back and put back | whether tracking follows someone; what the microphone modes, gestures, framing and most picture settings change; tilt above 30 | none kept: a recording holds the pictures, which show a private room |
| 2026-12-26 | PIXY, firmware 20.04 | Linux 6.6 in WSL 2 (Ubuntu 24.04), the camera passed on by usbipd-win 5.3.0 | pictures at 640x360 and 1280x720 with the video off and on; pan -10 to 60, tilt -52 to 20; zoom; presets; privacy mode, its refusals and its end; a second program holding the camera; settings written, read back and put back | pictures above 1280x720, which did not get through to WSL; Linux without WSL in between; whether tracking follows someone; what most settings change | none kept, for the same reason |

In the pictures, pan, tilt, zoom and mirroring were seen to work.
