# InfiRay P2 Pro

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `infiray.p2pro` | InfiRay P2 Pro thermal camera (USB 0bda:5830), Windows only | **verified** on one camera (Windows 11), at 18 to 36 °C | temperatures of points, areas and a grid, hottest and coldest point; pictures in false colours through `screenshot`. No emissivity, high-temperature range or shutter control |

A thermal camera of 256 by 192 pixels for the USB-C socket of a phone or computer. It lets the model find the
part of a board that gets hot, and say how hot.

`infiray-p2pro://` opens the only camera plugged in and `infiray-p2pro://<usb-serial>` one of several;
discovery lists each. On Windows nothing has to be installed. On Linux and macOS the address is refused with
that explanation, and `sim://infiray-p2pro` works everywhere.

## Measuring

`thermal.summary` gives the hottest and coldest point with their places, the mean and the centre, all from one
frame. `thermal.spot`, `thermal.area` and `thermal.map` look at a part or lay a grid over the whole. Places are
pixels of the sensor from its top left corner.

`screenshot` draws the temperatures in false colours, with a scale beside them, an upright cross on the hottest
point and a slanted one on the coldest. Three of its pixels are one of the sensor. `picture.range` fixes the
scale, so that pictures can be compared.

Connecting leaves the video off. A reading or picture switches it on for about 1.6 s; with `video.enabled` on it
takes 0.05 s, a picture 0.15 s. Only one program can have the video, and a reading fails saying so if that is
another one. Disconnecting switches it off.

## How far to trust a reading

- **Shiny metal** shows the temperature of what it reflects. Put tape or paint on it. The camera computes with
  the emissivity stored in it, which cannot be read here.
- **Drift.** After switching the video on, all readings fell by up to 1.5 °C within 20 s, until the camera
  covered its sensor for half a second and calibrated itself. It decides when. Compare points of one frame
  rather than readings minutes apart.
- **Hot things.** Nothing above 36 °C was tried. The camera has two ranges, and which one it uses is not known
  here; a reading that stops rising is a sign of the end of one.
- No reading was compared with a thermometer.

The pictures show people, and a session recorded with `--record` holds the pictures and maps it took.

## Protocol

The video has one format that matters: YUY2, 256 by 384 pixels, 25 frames a second. The upper half is a grey
picture; the lower half holds a little-endian 16-bit word for each pixel, its temperature in 1/64 K. The words of
the camera tested went in steps of four, so 1/16 K. The facts came from
[P2Pro-Viewer](https://github.com/LeoDJ/P2Pro-Viewer) and
[a script by ks00x](https://gist.github.com/ks00x/af520dbba1ada0fbdc5e5d6582b22e55); no code was taken.

Other cameras share the USB ids, reportedly the Topdon TC001. They are listed and opened too, but none was tried.

## Not covered

- Emissivity, distance, reflected temperature, the high-temperature range, the shutter and the camera's own
  colours. They are USB vendor requests, which Windows' camera driver does not let through; other programs
  install a filter driver for them.
- Linux and macOS.
- Moving pictures.

## Tested on hardware

| Date | Product and firmware | System | Worked | Not tested | Evidence |
|---|---|---|---|---|---|
| 2026-12-27 | P2 Pro, USB release 11.01 | Windows 11 | every command: readings and pictures with the video off and on, all palettes, a fixed range, marks; an area outside the picture; a second program asking for the video; reconnecting; 20 s of frames twice | above 36 °C; comparison with a thermometer; several cameras at once | [session](../../drivers/infiray/sessions/p2pro-11.01.session), without pictures and maps, which showed a person |
