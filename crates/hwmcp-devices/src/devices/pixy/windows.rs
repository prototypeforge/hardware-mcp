//! The camera on Windows: pictures and standard controls through the shared
//! [`VideoDevice`], and its own reports through the HID class driver. Nothing has to be installed.

use std::io;
use std::ptr::{null, null_mut};
use std::time::Duration;

use hwmcp_core::{Error, Result};
use hwmcp_transport::video::{self, usb_device, VideoDevice};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetPreparsedData, HidP_GetCaps, HIDD_ATTRIBUTES,
    HIDP_CAPS, HIDP_STATUS_SUCCESS, PHIDP_PREPARSED_DATA,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use super::hardware::{Control, Hardware, Setting, Size, REPORT};
use super::{PRODUCT, VENDOR};

/// The usage page of the interface that takes the camera's own reports.
const USAGE_PAGE: u16 = 0x83;
/// The HID device interface class.
const HID_CLASS: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x4d1e55b2_f16f_11cf_88cb_001111000030);
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

// ---- Reports -------------------------------------------------------------

/// Paths of the HID interfaces of the cameras plugged in.
fn hid_paths() -> Result<Vec<String>> {
    let failed = || Error::Transport("cannot list HID devices".into());
    let mut length = 0u32;
    // SAFETY: valid pointers; a null device id lists every interface of the class.
    let sized = unsafe {
        CM_Get_Device_Interface_List_SizeW(
            &mut length,
            &HID_CLASS,
            null(),
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if sized != CR_SUCCESS {
        return Err(failed());
    }
    let mut list = vec![0u16; length as usize];
    // SAFETY: the buffer holds `length` characters.
    let listed = unsafe {
        CM_Get_Device_Interface_ListW(
            &HID_CLASS,
            null(),
            list.as_mut_ptr(),
            length,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if listed != CR_SUCCESS {
        return Err(failed());
    }
    let wanted = format!("vid_{VENDOR:04x}&pid_{PRODUCT:04x}");
    Ok(list
        .split(|&c| c == 0)
        .map(String::from_utf16_lossy)
        .filter(|p| p.to_ascii_lowercase().contains(&wanted))
        .collect())
}

/// The interface that takes the camera's own reports.
struct Hid {
    handle: HANDLE,
    event: HANDLE,
    /// Lengths of a report in and out, id included.
    lengths: (usize, usize),
    release: u16,
}

impl Drop for Hid {
    fn drop(&mut self) {
        // SAFETY: both were opened by `open` and are closed once.
        unsafe {
            CloseHandle(self.handle);
            CloseHandle(self.event);
        }
    }
}

impl Hid {
    /// `None` when the interface is not the one for the camera's own reports.
    fn open(path: &str) -> io::Result<Option<Self>> {
        let name = wide(path);
        // SAFETY: a NUL-terminated name; no security attributes or template.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: an unnamed manual-reset event.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        let mut hid = Self {
            handle,
            event,
            lengths: (0, 0),
            release: 0,
        };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut data: PHIDP_PREPARSED_DATA = 0;
        // SAFETY: plain integers, for which zeros are valid.
        let (mut caps, mut about): (HIDP_CAPS, HIDD_ATTRIBUTES) = unsafe { std::mem::zeroed() };
        about.Size = std::mem::size_of::<HIDD_ATTRIBUTES>() as u32;
        // SAFETY: the handle is open, the out pointers are valid, and the data is freed once.
        let known = unsafe {
            if HidD_GetPreparsedData(handle, &mut data) == 0 {
                return Err(io::Error::last_os_error());
            }
            let known = HidP_GetCaps(data, &mut caps) == HIDP_STATUS_SUCCESS;
            HidD_FreePreparsedData(data);
            known && HidD_GetAttributes(handle, &mut about) != 0
        };
        hid.lengths = (
            usize::from(caps.InputReportByteLength),
            usize::from(caps.OutputReportByteLength),
        );
        hid.release = about.VersionNumber;
        let ours = known && caps.UsagePage == USAGE_PAGE && hid.lengths.0 >= 9 && hid.lengths.1 >= REPORT;
        Ok(ours.then_some(hid))
    }

    /// Read or write one report; `None` when it took longer than `patience`.
    fn transfer(&self, buffer: &mut [u8], write: bool, patience: Duration) -> io::Result<Option<usize>> {
        let patience = patience.as_millis().min(60_000) as u32;
        let length = buffer.len() as u32;
        // SAFETY: the buffer and `overlapped` outlive the operation: every way out of this
        // block has waited for it to finish or to be cancelled.
        unsafe {
            let mut overlapped: OVERLAPPED = std::mem::zeroed();
            overlapped.hEvent = self.event;
            ResetEvent(self.event);
            let started = if write {
                WriteFile(self.handle, buffer.as_ptr(), length, null_mut(), &mut overlapped)
            } else {
                ReadFile(
                    self.handle,
                    buffer.as_mut_ptr(),
                    length,
                    null_mut(),
                    &mut overlapped,
                )
            };
            if started == 0 && GetLastError() != ERROR_IO_PENDING {
                return Err(io::Error::last_os_error());
            }
            let mut done = 0u32;
            match WaitForSingleObject(self.event, patience) {
                WAIT_OBJECT_0 => {}
                waited => {
                    let error = io::Error::last_os_error();
                    CancelIoEx(self.handle, &overlapped);
                    // It may have finished just before it was cancelled.
                    if GetOverlappedResult(self.handle, &overlapped, &mut done, 1) != 0 {
                        return Ok(Some(done as usize));
                    }
                    return if waited == WAIT_TIMEOUT {
                        Ok(None)
                    } else {
                        Err(error)
                    };
                }
            }
            if GetOverlappedResult(self.handle, &overlapped, &mut done, 1) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Some(done as usize))
        }
    }
}

// ---- The camera ----------------------------------------------------------

const MODEL: video::Model = video::Model {
    vendor: VENDOR,
    product: PRODUCT,
    name: "EMEET PIXY",
    kind: "camera",
};

/// The size of a format, if it is JPEG.
fn jpeg(format: &video::Format) -> Option<Size> {
    (format.encoding == "MJPG").then_some(Size {
        width: format.width,
        height: format.height,
    })
}

/// How a control is reached: which interface, and its number there.
fn reach(control: Control) -> video::Control {
    use video::Control::{Camera, Picture};
    match control {
        Control::Pan => Camera(0),
        Control::Tilt => Camera(1),
        Control::Zoom => Camera(3),
        Control::Exposure => Camera(4),
        Control::Focus => Camera(6),
        Control::Brightness => Picture(0),
        Control::Contrast => Picture(1),
        Control::Hue => Picture(2),
        Control::Saturation => Picture(3),
        Control::Sharpness => Picture(4),
        Control::Gamma => Picture(5),
        Control::WhiteBalance => Picture(7),
        Control::BacklightCompensation => Picture(8),
        Control::Gain => Picture(9),
    }
}

pub struct WindowsCamera {
    video: VideoDevice,
    hid: Hid,
}

impl WindowsCamera {
    /// Open the camera with `wanted` as its USB serial number, or the only one plugged in.
    /// The video stays off.
    pub fn open(wanted: Option<&str>) -> Result<Self> {
        let video = VideoDevice::open(MODEL, wanted)?;
        let mut hid = None;
        for path in hid_paths()? {
            if usb_device(&path).as_deref() == Some(video.usb_device()) {
                hid = Hid::open(&path)
                    .map_err(|e| Error::Transport(format!("cannot open the PIXY's HID interface: {e}")))?;
                if hid.is_some() {
                    break;
                }
            }
        }
        let hid = hid.ok_or_else(|| {
            Error::Transport(
                "the PIXY's HID interface is missing; unplug the camera and plug it in again".into(),
            )
        })?;
        Ok(Self { video, hid })
    }
}

impl Hardware for WindowsCamera {
    fn firmware(&mut self) -> String {
        format!("{:x}.{:02x}", self.hid.release >> 8, self.hid.release & 0xFF)
    }

    fn serial(&mut self) -> String {
        self.video.serial()
    }

    fn sizes(&mut self) -> Result<Vec<Size>> {
        let mut sizes: Vec<Size> = self.video.formats()?.iter().filter_map(jpeg).collect();
        sizes.sort();
        sizes.dedup();
        Ok(sizes)
    }

    fn get(&mut self, control: Control) -> Result<Option<Setting>> {
        let setting = self.video.get(reach(control), control.name())?;
        Ok(setting.map(|s| Setting {
            value: s.value,
            auto: s.auto,
            min: s.min,
            max: s.max,
            step: s.step,
            default: s.default,
            can_auto: s.can_auto,
        }))
    }

    fn set(&mut self, control: Control, value: i32, auto: bool) -> Result<()> {
        self.video.set(reach(control), control.name(), value, auto)
    }

    fn start(&mut self, size: Size) -> Result<()> {
        // 30 frames a second: the camera is said to ignore its zoom at 60.
        self.video
            .start(|format| (jpeg(format) == Some(size)).then(|| format.rate.abs_diff(30)))
    }

    fn stop(&mut self) {
        self.video.stop();
    }

    fn running(&self) -> Option<Size> {
        self.video.running().and_then(jpeg)
    }

    fn frame(&mut self, patience: Duration) -> Result<Option<Vec<u8>>> {
        self.video.frame(patience)
    }

    fn send(&mut self, report: &[u8]) -> Result<()> {
        let mut buffer = report.to_vec();
        buffer.resize(self.hid.lengths.1, 0);
        match self.hid.transfer(&mut buffer, true, Duration::from_secs(1)) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(Error::Timeout(1000)),
            Err(e) => Err(Error::Transport(format!("cannot send to the PIXY: {e}"))),
        }
    }

    fn receive(&mut self, patience: Duration) -> Result<Option<Vec<u8>>> {
        let mut buffer = vec![0u8; self.hid.lengths.0];
        match self.hid.transfer(&mut buffer, false, patience) {
            Ok(Some(n)) => {
                buffer.truncate(n);
                Ok(Some(buffer))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(Error::Transport(format!("cannot read from the PIXY: {e}"))),
        }
    }
}
