//! The camera on Linux: pictures and standard controls through Video4Linux, on
//! the kernel's `uvcvideo` driver, and its own reports through `/dev/hidraw*`.
//! Nothing has to be installed, but the user needs access to both nodes.
//!
//! The structures and numbers are those of `linux/videodev2.h`. They are written
//! out here because the `libc` crate does not have them.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use hwmcp_core::{Error, Result};

use super::hardware::{Control, Hardware, Setting, Size, REPORT};
use super::{PRODUCT, VENDOR};

fn failed(what: &str, error: &io::Error) -> Error {
    Error::Transport(match error.raw_os_error() {
        Some(libc::EBUSY) => format!("{what}: another program is using the camera"),
        Some(libc::ENODEV) => format!("{what}: the camera was unplugged"),
        _ => format!("{what}: {error}"),
    })
}

// ---- Finding it ------------------------------------------------------------

/// One camera plugged in, as sysfs shows it.
#[derive(Debug, PartialEq)]
struct Found {
    serial: String,
    firmware: String,
    video: Option<PathBuf>,
    hidraw: Option<PathBuf>,
}

fn entries(folder: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}

fn attribute(folder: &Path, name: &str) -> String {
    let text = std::fs::read_to_string(folder.join(name)).unwrap_or_default();
    text.trim().to_string()
}

/// `/dev/<name>` for the first entry of `class` below an interface that `fits`.
fn node(below: &Path, class: &str, fits: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let entry = entries(&below.join(class)).into_iter().find(|e| fits(e))?;
    Some(Path::new("/dev").join(entry.file_name()?))
}

/// The cameras below `devices`, which is `/sys/bus/usb/devices`.
fn cameras(devices: &Path) -> Vec<Found> {
    let ids = (format!("{VENDOR:04x}"), format!("{PRODUCT:04x}"));
    entries(devices)
        .into_iter()
        .filter(|d| (attribute(d, "idVendor"), attribute(d, "idProduct")) == ids)
        .map(|device| {
            // Its interfaces are the folders `1-2:1.0`, `1-2:1.1` and so on inside it.
            let interfaces: Vec<PathBuf> = entries(&device)
                .into_iter()
                .filter(|p| p.join("bInterfaceNumber").exists())
                .collect();
            let release = attribute(&device, "bcdDevice");
            Found {
                serial: attribute(&device, "serial"),
                firmware: match release.split_at_checked(2) {
                    Some((major, minor)) => format!("{}.{minor}", major.trim_start_matches('0')),
                    None => release,
                },
                // The second node, with index 1, has only the frames' metadata.
                video: interfaces
                    .iter()
                    .find_map(|i| node(i, "video4linux", |v| attribute(v, "index") == "0")),
                hidraw: interfaces
                    .iter()
                    .flat_map(|i| entries(i))
                    .find_map(|hid| node(&hid, "hidraw", |_| true)),
            }
        })
        .collect()
}

fn open_node(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| {
            let path = path.display();
            Error::Transport(if e.kind() == io::ErrorKind::PermissionDenied {
                format!(
                    "no permission to open {path} of the PIXY; add the udev rule from \
                     docs/devices/emeet.pixy.md and plug the camera in again"
                )
            } else {
                format!("cannot open {path} of the PIXY: {e}")
            })
        })
}

/// Wait until there is something to read. `false`: not in time.
fn readable(file: &File, patience: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + patience;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // Rounded up, so that it does not spin through the last millisecond.
        let left = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        let mut poll = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        match unsafe { libc::poll(&mut poll, 1, left) } {
            0 => return Ok(false),
            n if n > 0 && poll.revents & libc::POLLIN != 0 => return Ok(true),
            n if n > 0 => return Err(io::Error::from_raw_os_error(libc::ENODEV)),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

// ---- Video4Linux -------------------------------------------------------------

const CAPTURE: u32 = 1;
const MMAP: u32 = 1;
const MJPG: u32 = u32::from_le_bytes(*b"MJPG");
const DISCRETE: u32 = 1;
/// `V4L2_CAP_VIDEO_CAPTURE` and `V4L2_CAP_STREAMING`.
const NEEDED: u32 = 0x0400_0001;
const DISABLED: u32 = 0x0001;
/// `V4L2_BUF_FLAG_ERROR`: part of the frame was lost on the way.
const DAMAGED: u32 = 0x0040;
const BUFFERS: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus: [u8; 32],
    version: u32,
    capabilities: u32,
    device: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Picture {
    width: u32,
    height: u32,
    format: u32,
    rest: [u32; 9],
}

/// 200 bytes, aligned like the pointers some of its other uses have.
#[repr(C)]
#[derive(Clone, Copy)]
union Layout {
    picture: Picture,
    bytes: [u8; 200],
    pointer: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Format {
    kind: u32,
    layout: Layout,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Request {
    count: u32,
    kind: u32,
    memory: u32,
    capabilities: u32,
    flags: u32,
}

/// With the 64-bit times that 32-bit kernels take as well.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Buffer {
    index: u32,
    kind: u32,
    used: u32,
    flags: u32,
    field: u32,
    time: [i64; 2],
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    /// `m.offset`, in the first four bytes of a union with pointers.
    offset: Offset,
    length: u32,
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
union Offset {
    offset: u32,
    pointer: usize,
}

impl Default for Offset {
    fn default() -> Self {
        Self { pointer: 0 }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Query {
    id: u32,
    kind: u32,
    name: [u8; 32],
    min: i32,
    max: i32,
    step: i32,
    default: i32,
    flags: u32,
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Value {
    id: u32,
    value: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FrameSize {
    index: u32,
    format: u32,
    kind: u32,
    width: u32,
    height: u32,
    rest: [u32; 6],
}

// The kernel's sizes. Of these two they depend on the processor.
const _: () = {
    let wide = cfg!(target_pointer_width = "64");
    // 32-bit x86 aligns 64-bit numbers to four bytes, ARM to eight.
    let narrow = 72 + std::mem::align_of::<i64>();
    assert!(std::mem::size_of::<Buffer>() == if wide { 88 } else { narrow });
    assert!(std::mem::size_of::<Format>() == if wide { 208 } else { 204 });
};

/// `_IOR` (2), `_IOW` (1) and `_IOWR` (3) of the letter `V`.
const fn request<T>(direction: u32, number: u32) -> u32 {
    direction << 30 | (std::mem::size_of::<T>() as u32) << 16 | (b'V' as u32) << 8 | number
}

const QUERYCAP: u32 = request::<Capability>(2, 0);
const S_FMT: u32 = request::<Format>(3, 5);
const REQBUFS: u32 = request::<Request>(3, 8);
const QUERYBUF: u32 = request::<Buffer>(3, 9);
const QBUF: u32 = request::<Buffer>(3, 15);
const DQBUF: u32 = request::<Buffer>(3, 17);
const STREAMON: u32 = request::<u32>(1, 18);
const STREAMOFF: u32 = request::<u32>(1, 19);
const G_CTRL: u32 = request::<Value>(3, 27);
const S_CTRL: u32 = request::<Value>(3, 28);
const QUERYCTRL: u32 = request::<Query>(3, 36);
const ENUM_FRAMESIZES: u32 = request::<FrameSize>(3, 74);

/// One of the calls above. `data` has to be the type its number was made from.
fn ioctl<T>(file: &File, number: u32, data: &mut T) -> io::Result<()> {
    debug_assert_eq!(number >> 16 & 0x3FFF, std::mem::size_of::<T>() as u32);
    loop {
        // SAFETY: the number carries the size of `T`, which the kernel reads and writes no further
        // than; `T` is plain data for which every bit pattern is valid.
        if unsafe { libc::ioctl(file.as_raw_fd(), number as _, data as *mut T) } >= 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// The number of a control, and of the one that switches it to automatic.
fn ids(control: Control) -> (u32, Option<u32>) {
    const USER: u32 = 0x0098_0900;
    const CAMERA: u32 = 0x009A_0900;
    match control {
        Control::Brightness => (USER, None),
        Control::Contrast => (USER + 1, None),
        Control::Saturation => (USER + 2, None),
        Control::Hue => (USER + 3, None),
        Control::Gamma => (USER + 16, None),
        Control::Gain => (USER + 19, None),
        Control::WhiteBalance => (USER + 26, Some(USER + 12)),
        Control::Sharpness => (USER + 27, None),
        Control::BacklightCompensation => (USER + 28, None),
        Control::Exposure => (CAMERA + 2, Some(CAMERA + 1)),
        Control::Pan => (CAMERA + 8, None),
        Control::Tilt => (CAMERA + 9, None),
        Control::Focus => (CAMERA + 10, Some(CAMERA + 12)),
        Control::Zoom => (CAMERA + 13, None),
    }
}

/// `V4L2_EXPOSURE_AUTO`, `..._MANUAL` and `..._APERTURE_PRIORITY`: the last is what
/// cameras without an iris call automatic.
const EXPOSURE_AUTO: i32 = 0;
const EXPOSURE_MANUAL: i32 = 1;
const EXPOSURE_BY_TIME: i32 = 3;

/// From the kernel's units to the façade's, which are those of Windows: degrees
/// instead of arc seconds, and powers of two of a second instead of 100 µs.
fn from_kernel(control: Control, value: i32) -> i32 {
    match control {
        Control::Pan | Control::Tilt => (f64::from(value) / 3600.0).round() as i32,
        Control::Exposure => (f64::from(value.max(1)) / 10_000.0).log2().round() as i32,
        _ => value,
    }
}

fn to_kernel(control: Control, value: i32) -> i32 {
    match control {
        Control::Pan | Control::Tilt => value.saturating_mul(3600),
        Control::Exposure => (f64::from(value).exp2() * 10_000.0).round() as i32,
        _ => value,
    }
}

/// A buffer the driver fills, mapped into this process.
struct Mapped {
    start: *mut c_void,
    length: usize,
}

impl Mapped {
    fn new(file: &File, buffer: &Buffer) -> io::Result<Self> {
        let length = buffer.length as usize;
        // SAFETY: the driver filled in the offset; any four bytes are a valid one.
        let offset = unsafe { buffer.offset.offset };
        // SAFETY: a new mapping of the length and offset the driver gave for this buffer.
        let start = unsafe {
            libc::mmap(
                null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                offset as _,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { start, length })
    }

    fn copy(&self, used: u32) -> Vec<u8> {
        let used = (used as usize).min(self.length);
        // SAFETY: the mapping holds `length` bytes, and while the buffer is not queued the driver
        // does not write to it.
        unsafe { std::slice::from_raw_parts(self.start as *const u8, used) }.to_vec()
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: mapped by `new` and unmapped once.
        unsafe { libc::munmap(self.start, self.length) };
    }
}

struct Video {
    size: Size,
    buffers: Vec<Mapped>,
}

pub struct LinuxCamera {
    video: Option<Video>,
    camera: File,
    hid: File,
    serial: String,
    firmware: String,
}

impl LinuxCamera {
    /// Open the camera with `wanted` as its USB serial number, or the only one plugged in.
    /// The video stays off.
    pub fn open(wanted: Option<&str>) -> Result<Self> {
        let mut found = cameras(Path::new("/sys/bus/usb/devices"));
        if let Some(wanted) = wanted {
            found.retain(|c| c.serial.eq_ignore_ascii_case(wanted));
        }
        if found.len() > 1 {
            let serials: Vec<&str> = found.iter().map(|c| c.serial.as_str()).collect();
            return Err(Error::Transport(format!(
                "{} EMEET PIXY cameras are plugged in; pick one by its serial number: {}",
                found.len(),
                serials.join(", ")
            )));
        }
        let found = found.pop().ok_or_else(|| {
            Error::Transport(match wanted {
                Some(wanted) => format!("no EMEET PIXY with serial number {wanted} is plugged in"),
                None => "no EMEET PIXY is plugged in".into(),
            })
        })?;
        let missing = |what: &str| {
            Error::Transport(format!(
                "the PIXY is plugged in, but the kernel offers no {what} for it"
            ))
        };
        let camera = open_node(&found.video.ok_or_else(|| missing("video device (uvcvideo)"))?)?;
        let hid = open_node(&found.hidraw.ok_or_else(|| missing("hidraw device"))?)?;
        let mut about = Capability::default();
        ioctl(&camera, QUERYCAP, &mut about).map_err(|e| failed("cannot ask the camera what it is", &e))?;
        if about.device & NEEDED != NEEDED {
            return Err(missing("video device that captures"));
        }
        Ok(Self {
            video: None,
            camera,
            hid,
            serial: found.serial,
            firmware: found.firmware,
        })
    }

    fn query(&self, id: u32) -> io::Result<Option<Query>> {
        let mut query = Query {
            id,
            ..Query::default()
        };
        match ioctl(&self.camera, QUERYCTRL, &mut query) {
            Ok(()) if query.flags & DISABLED != 0 => Ok(None),
            Ok(()) => Ok(Some(query)),
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn read_value(&self, id: u32) -> io::Result<i32> {
        let mut value = Value { id, value: 0 };
        ioctl(&self.camera, G_CTRL, &mut value)?;
        Ok(value.value)
    }

    fn write_value(&self, id: u32, value: i32) -> io::Result<()> {
        ioctl(&self.camera, S_CTRL, &mut Value { id, value })
    }

    fn read_setting(&self, control: Control) -> io::Result<Option<Setting>> {
        let (id, switch) = ids(control);
        let Some(about) = self.query(id)? else {
            return Ok(None);
        };
        let switch = match switch {
            Some(switch) => self.query(switch)?.map(|_| switch),
            None => None,
        };
        let auto = match switch {
            Some(switch) if control == Control::Exposure => self.read_value(switch)? != EXPOSURE_MANUAL,
            Some(switch) => self.read_value(switch)? != 0,
            None => false,
        };
        let step = match control {
            Control::Exposure => 1,
            _ => from_kernel(control, about.step).max(1),
        };
        Ok(Some(Setting {
            value: from_kernel(control, self.read_value(id)?),
            auto,
            min: from_kernel(control, about.min),
            max: from_kernel(control, about.max),
            step,
            default: from_kernel(control, about.default),
            can_auto: switch.is_some(),
        }))
    }

    fn write_setting(&self, control: Control, value: i32, auto: bool) -> io::Result<()> {
        let (id, switch) = ids(control);
        if let Some(switch) = switch {
            match (control, auto) {
                (Control::Exposure, true) => self
                    .write_value(switch, EXPOSURE_BY_TIME)
                    .or_else(|_| self.write_value(switch, EXPOSURE_AUTO))?,
                (Control::Exposure, false) => self.write_value(switch, EXPOSURE_MANUAL)?,
                _ => self.write_value(switch, i32::from(auto))?,
            }
        }
        if auto {
            return Ok(());
        }
        let mut value = to_kernel(control, value);
        if control == Control::Exposure {
            // The ends are not powers of two exactly.
            if let Some(about) = self.query(id)? {
                value = value.clamp(about.min, about.max.max(about.min));
            }
        }
        self.write_value(id, value)
    }

    fn begin(&self, size: Size) -> io::Result<Video> {
        let mut format = Format {
            kind: CAPTURE,
            layout: Layout { bytes: [0; 200] },
        };
        format.layout.picture = Picture {
            width: size.width,
            height: size.height,
            format: MJPG,
            rest: [0; 9],
        };
        ioctl(&self.camera, S_FMT, &mut format)?;
        // SAFETY: plain numbers, filled in by the driver.
        let taken = unsafe { format.layout.picture };
        if (taken.width, taken.height, taken.format) != (size.width, size.height, MJPG) {
            return Err(io::Error::other(format!(
                "the camera does not send JPEG at {size}"
            )));
        }
        let mut wanted = Request {
            count: BUFFERS,
            kind: CAPTURE,
            memory: MMAP,
            ..Request::default()
        };
        ioctl(&self.camera, REQBUFS, &mut wanted)?;
        let mut buffers = Vec::new();
        for index in 0..wanted.count {
            let mut buffer = self.buffer(index);
            ioctl(&self.camera, QUERYBUF, &mut buffer)?;
            buffers.push(Mapped::new(&self.camera, &buffer)?);
            ioctl(&self.camera, QBUF, &mut self.buffer(index))?;
        }
        ioctl(&self.camera, STREAMON, &mut { CAPTURE })?;
        Ok(Video { size, buffers })
    }

    /// Stop the stream and give the buffers back: until then no other program gets the camera.
    fn end(&self) {
        // Failing here means that the camera is gone, which shows at the next call.
        let _ = ioctl(&self.camera, STREAMOFF, &mut { CAPTURE });
        let mut none = Request {
            kind: CAPTURE,
            memory: MMAP,
            ..Request::default()
        };
        let _ = ioctl(&self.camera, REQBUFS, &mut none);
    }

    fn buffer(&self, index: u32) -> Buffer {
        Buffer {
            index,
            kind: CAPTURE,
            memory: MMAP,
            ..Buffer::default()
        }
    }

    /// A buffer the driver has filled, or `None` when there is none yet.
    fn filled(&self) -> io::Result<Option<Buffer>> {
        let mut buffer = self.buffer(0);
        match ioctl(&self.camera, DQBUF, &mut buffer) {
            Ok(()) => Ok(Some(buffer)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn next(&self, video: &Video, patience: Duration) -> io::Result<Option<Vec<u8>>> {
        let deadline = Instant::now() + patience;
        // What waits here was taken before; once all buffers are full the driver drops frames.
        for _ in 0..video.buffers.len() {
            match self.filled()? {
                Some(old) => ioctl(&self.camera, QBUF, &mut self.buffer(old.index))?,
                None => break,
            }
        }
        while readable(&self.camera, deadline.saturating_duration_since(Instant::now()))? {
            let Some(buffer) = self.filled()? else {
                continue;
            };
            let whole = buffer.flags & DAMAGED == 0 && buffer.used > 0;
            let frame = video
                .buffers
                .get(buffer.index as usize)
                .filter(|_| whole)
                .map(|mapped| mapped.copy(buffer.used));
            ioctl(&self.camera, QBUF, &mut self.buffer(buffer.index))?;
            if frame.is_some() {
                return Ok(frame);
            }
        }
        Ok(None)
    }
}

impl Drop for LinuxCamera {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Hardware for LinuxCamera {
    fn firmware(&mut self) -> String {
        self.firmware.clone()
    }

    fn serial(&mut self) -> String {
        self.serial.clone()
    }

    fn sizes(&mut self) -> Result<Vec<Size>> {
        let mut sizes = Vec::new();
        for index in 0.. {
            let mut size = FrameSize {
                index,
                format: MJPG,
                ..FrameSize::default()
            };
            match ioctl(&self.camera, ENUM_FRAMESIZES, &mut size) {
                Ok(()) if size.kind == DISCRETE => sizes.push(Size {
                    width: size.width,
                    height: size.height,
                }),
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => break,
                Err(e) => return Err(failed("cannot list the picture sizes", &e)),
            }
        }
        sizes.sort_unstable();
        sizes.dedup();
        Ok(sizes)
    }

    fn get(&mut self, control: Control) -> Result<Option<Setting>> {
        self.read_setting(control)
            .map_err(|e| failed(&format!("cannot read {}", control.name()), &e))
    }

    fn set(&mut self, control: Control, value: i32, auto: bool) -> Result<()> {
        self.write_setting(control, value, auto)
            .map_err(|e| failed(&format!("cannot set {}", control.name()), &e))
    }

    fn start(&mut self, size: Size) -> Result<()> {
        self.stop();
        match self.begin(size) {
            Ok(video) => {
                self.video = Some(video);
                Ok(())
            }
            Err(e) => {
                self.end();
                Err(failed("cannot start the video", &e))
            }
        }
    }

    fn stop(&mut self) {
        // Unmapped first: the driver keeps buffers that are still mapped.
        if self.video.take().is_some() {
            self.end();
        }
    }

    fn running(&self) -> Option<Size> {
        self.video.as_ref().map(|v| v.size)
    }

    fn frame(&mut self, patience: Duration) -> Result<Option<Vec<u8>>> {
        let Some(video) = &self.video else {
            return Err(Error::Transport("the video is not running".into()));
        };
        self.next(video, patience)
            .map_err(|e| failed("the video stopped", &e))
    }

    fn send(&mut self, report: &[u8]) -> Result<()> {
        let mut buffer = report.to_vec();
        buffer.resize(REPORT, 0);
        // The first byte is the report's id, as hidraw wants it.
        self.hid
            .write_all(&buffer)
            .map_err(|e| failed("cannot send to the PIXY", &e))
    }

    fn receive(&mut self, patience: Duration) -> Result<Option<Vec<u8>>> {
        let mut read = || -> io::Result<Option<Vec<u8>>> {
            if !readable(&self.hid, patience)? {
                return Ok(None);
            }
            let mut buffer = vec![0u8; 64];
            match self.hid.read(&mut buffer) {
                Ok(n) => {
                    buffer.truncate(n);
                    Ok(Some(buffer))
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                Err(e) => Err(e),
            }
        };
        read().map_err(|e| failed("cannot read from the PIXY", &e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel finds the call by its number, which holds the structure's size.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn calls_have_the_kernels_numbers() {
        for (ours, kernel) in [
            (QUERYCAP, 0x8068_5600),
            (S_FMT, 0xC0D0_5605),
            (REQBUFS, 0xC014_5608),
            (QUERYBUF, 0xC058_5609),
            (QBUF, 0xC058_560F),
            (DQBUF, 0xC058_5611),
            (STREAMON, 0x4004_5612),
            (STREAMOFF, 0x4004_5613),
            (G_CTRL, 0xC008_561B),
            (S_CTRL, 0xC008_561C),
            (QUERYCTRL, 0xC044_5624),
            (ENUM_FRAMESIZES, 0xC02C_564A),
        ] {
            assert_eq!(ours, kernel, "{kernel:#010x}");
        }
    }

    #[test]
    fn units_are_those_of_the_facade() {
        assert_eq!(from_kernel(Control::Pan, -540_000), -150);
        assert_eq!(to_kernel(Control::Tilt, 20), 72_000);
        assert_eq!(from_kernel(Control::Exposure, 312), -5);
        assert_eq!(to_kernel(Control::Exposure, -9), 20);
        for value in -13..=-1 {
            let there = to_kernel(Control::Exposure, value);
            assert_eq!(from_kernel(Control::Exposure, there), value);
        }
        assert_eq!(to_kernel(Control::Focus, 700), 700);
    }

    #[test]
    fn finds_the_camera_and_its_nodes() {
        let root = std::env::temp_dir().join(format!("hwmcp-pixy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("1-1/idVendor", "1d6b\n");
        write("1-1/idProduct", "0002\n");
        write("1-2/idVendor", "328f\n");
        write("1-2/idProduct", "00c0\n");
        write("1-2/serial", "ABC123\n");
        write("1-2/bcdDevice", "2004\n");
        write("1-2/1-2:1.0/bInterfaceNumber", "00\n");
        write("1-2/1-2:1.0/video4linux/video1/index", "1\n");
        write("1-2/1-2:1.0/video4linux/video2/index", "0\n");
        write("1-2/1-2:1.4/bInterfaceNumber", "04\n");
        write("1-2/1-2:1.4/0003:328F:00C0.0007/hidraw/hidraw3/dev", "\n");
        let found = cameras(&root);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            found,
            [Found {
                serial: "ABC123".into(),
                firmware: "20.04".into(),
                video: Some("/dev/video2".into()),
                hidraw: Some("/dev/hidraw3".into()),
            }]
        );
    }
}
