//! The camera on Windows: pictures and standard controls through Media
//! Foundation, on the driver Windows itself installs, and its own reports
//! through the HID class driver. Nothing has to be installed.

use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hwmcp_core::{Error, Result};
use windows::core::{implement, Interface, HRESULT, PWSTR};
use windows::Win32::Media::DirectShow::{IAMCameraControl, IAMVideoProcAmp};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED};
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
/// The only video stream that is read.
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

fn failed(what: &str, error: windows::core::Error) -> Error {
    // What Windows says when another program has the camera depends on where it notices.
    const TAKEN: [u32; 4] = [0xC00D_3704, 0xC00D_3EA3, 0x8007_0020, 0x8007_00AA];
    let code = error.code().0 as u32;
    Error::Transport(if TAKEN.contains(&code) {
        format!("{what}: another program is using the camera")
    } else if code == 0x8007_0005 {
        format!(
            "{what}: Windows does not let desktop apps use the camera (Settings, Privacy & security, Camera)"
        )
    } else {
        format!("{what}: {} ({code:#010x})", error.message())
    })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The device instance an interface path belongs to:
/// `\\?\usb#vid_328f&pid_00c0&mi_00#6&1&0&0000#{guid}\global` → `USB\VID_328F&PID_00C0&MI_00\6&1&0&0000`.
fn instance(path: &str) -> String {
    let body = path.trim_start_matches(r"\\?\");
    let body = body.rsplit_once("#{").map_or(body, |(head, _)| head);
    body.replace('#', "\\").to_ascii_uppercase()
}

/// The instance id of the USB device an interface of it belongs to.
fn usb_device(path: &str) -> Option<String> {
    let id = wide(&instance(path));
    let mut node = 0u32;
    // SAFETY: `id` is a NUL-terminated wide string and `node` a valid out pointer.
    if unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) } != CR_SUCCESS {
        return None;
    }
    // HID function ← interface ← device, or interface ← device.
    for _ in 0..3 {
        let mut buffer = [0u16; 256];
        // SAFETY: the buffer and its length match.
        if unsafe { CM_Get_Device_IDW(node, buffer.as_mut_ptr(), buffer.len() as u32, 0) } != CR_SUCCESS {
            return None;
        }
        let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        let name = String::from_utf16_lossy(&buffer[..end]).to_ascii_uppercase();
        if name.starts_with("USB\\") && !name.contains("&MI_") {
            return Some(name);
        }
        let mut parent = 0u32;
        // SAFETY: `parent` is a valid out pointer and `node` came from the configuration manager.
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
            return None;
        }
        node = parent;
    }
    None
}

/// The serial number in a USB device's instance id. Without one Windows makes one up, with an "&" in it.
fn serial(device: &str) -> Option<&str> {
    device.rsplit('\\').next().filter(|s| !s.contains('&'))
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
            if !HidD_GetPreparsedData(handle, &mut data) {
                return Err(io::Error::last_os_error());
            }
            let known = HidP_GetCaps(data, &mut caps) == HIDP_STATUS_SUCCESS;
            HidD_FreePreparsedData(data);
            known && HidD_GetAttributes(handle, &mut about)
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

// ---- Video ---------------------------------------------------------------

/// What the thread that receives frames leaves for the one that wants them.
#[derive(Default)]
struct Arrivals {
    /// How many frames came since the video started, and the last of them.
    count: u64,
    latest: Vec<u8>,
    error: Option<windows::core::Error>,
}

type Mailbox = Arc<(Mutex<Arrivals>, Condvar)>;

/// The reader, for as long as the video runs. The thread that stops the video takes
/// it out, and so is always the one that releases it.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held(Option<IMFSourceReader>);

// SAFETY: a source reader created in the multithreaded apartment may be called from
// any of its threads, and Media Foundation's own threads belong to it.
unsafe impl Send for Held {}

impl Shared {
    fn put(&self, reader: IMFSourceReader) {
        self.0.lock().unwrap().0 = Some(reader);
    }

    fn end(&self) {
        let reader = self.0.lock().unwrap().0.take();
        drop(reader);
    }

    /// Ask for the next frame, if the video still runs.
    fn request(&self) -> windows::core::Result<()> {
        match &self.0.lock().unwrap().0 {
            // SAFETY: with a callback every out pointer must be null. The call returns at once.
            Some(reader) => unsafe { reader.ReadSample(VIDEO, 0, None, None, None, None) },
            None => Ok(()),
        }
    }
}

#[implement(IMFSourceReaderCallback)]
struct Receiver {
    mailbox: Mailbox,
    reader: Shared,
}

fn bytes(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
    // SAFETY: the buffer stays locked while its bytes are copied.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut data, mut length) = (null_mut::<u8>(), 0u32);
        buffer.Lock(&mut data, None, Some(&mut length))?;
        let copy = std::slice::from_raw_parts(data, length as usize).to_vec();
        buffer.Unlock()?;
        Ok(copy)
    }
}

impl IMFSourceReaderCallback_Impl for Receiver_Impl {
    fn OnReadSample(
        &self,
        status: HRESULT,
        _stream: u32,
        flags: u32,
        _time: i64,
        sample: windows::core::Ref<'_, IMFSample>,
    ) -> windows::core::Result<()> {
        let arrived = status.ok().and_then(|()| sample.as_ref().map(bytes).transpose());
        let ended = flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32 != 0;
        let (arrivals, changed) = &*self.mailbox;
        let mut go_on = !ended;
        {
            let mut arrivals = arrivals.lock().unwrap();
            match arrived {
                Ok(Some(frame)) => {
                    arrivals.count += 1;
                    arrivals.latest = frame;
                }
                Ok(None) => {}
                Err(e) => {
                    arrivals.error = Some(e);
                    go_on = false;
                }
            }
            if ended && arrivals.error.is_none() {
                arrivals.error = Some(MF_E_END_OF_STREAM.into());
            }
        }
        changed.notify_all();
        if go_on {
            if let Err(e) = self.reader.request() {
                arrivals.lock().unwrap().error = Some(e);
                changed.notify_all();
            }
        }
        Ok(())
    }

    fn OnFlush(&self, _stream: u32) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnEvent(
        &self,
        _stream: u32,
        _event: windows::core::Ref<'_, IMFMediaEvent>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

struct Video {
    size: Size,
    mailbox: Mailbox,
    reader: Shared,
}

impl Drop for Video {
    fn drop(&mut self) {
        self.reader.end();
    }
}

/// COM and Media Foundation, for as long as the camera is open. Dropped last.
struct Runtime;

impl Runtime {
    fn start() -> Result<Self> {
        // SAFETY: balanced by `drop`, on the same thread: a camera never leaves its thread.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|e| failed("cannot start COM", e))?;
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                CoUninitialize();
                return Err(failed("cannot start Media Foundation", e));
            }
        }
        Ok(Self)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: `start` succeeded on this thread.
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

/// The symbolic links of the video devices with the camera's USB ids, and what opens them.
fn video_devices() -> Result<Vec<(String, IMFActivate)>> {
    let listing = |e| failed("cannot list cameras", e);
    let wanted = format!("vid_{VENDOR:04x}&pid_{PRODUCT:04x}");
    let mut found = Vec::new();
    // SAFETY: the out pointers are valid, every entry is taken once and the array is freed once.
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1).map_err(listing)?;
        let attributes = attributes.expect("created above");
        attributes
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .map_err(listing)?;
        let (mut list, mut count) = (null_mut::<Option<IMFActivate>>(), 0u32);
        MFEnumDeviceSources(&attributes, &mut list, &mut count).map_err(listing)?;
        for at in 0..count as usize {
            let Some(activate) = (*list.add(at)).take() else {
                continue;
            };
            let (mut text, mut length) = (PWSTR::null(), 0u32);
            let link = activate.GetAllocatedString(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                &mut text,
                &mut length,
            );
            if link.is_ok() {
                let link = text.to_string().unwrap_or_default();
                CoTaskMemFree(Some(text.0 as *const c_void));
                if link.to_ascii_lowercase().contains(&wanted) {
                    found.push((link, activate));
                }
            }
        }
        if !list.is_null() {
            CoTaskMemFree(Some(list as *const c_void));
        }
    }
    Ok(found)
}

/// The size of a media type, if it is JPEG, and its frames per second.
fn jpeg(kind: &IMFMediaType) -> Option<(Size, u32)> {
    // SAFETY: plain attribute reads.
    let (subtype, size, rate) = unsafe {
        (
            kind.GetGUID(&MF_MT_SUBTYPE).ok()?,
            kind.GetUINT64(&MF_MT_FRAME_SIZE).ok()?,
            kind.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0),
        )
    };
    let size = Size {
        width: (size >> 32) as u32,
        height: size as u32,
    };
    let rate = (rate >> 32) as u32 / (rate as u32).max(1);
    (subtype == MFVideoFormat_MJPG).then_some((size, rate))
}

/// Every type the camera's video stream offers.
fn native_types(source: &IMFMediaSource) -> windows::core::Result<Vec<IMFMediaType>> {
    // SAFETY: plain calls on live objects.
    unsafe {
        let description = source.CreatePresentationDescriptor()?;
        let (mut selected, mut stream) = (windows::core::BOOL(0), None);
        description.GetStreamDescriptorByIndex(0, &mut selected, &mut stream)?;
        let stream: IMFStreamDescriptor = stream.ok_or(MF_E_NOT_FOUND)?;
        let handler = stream.GetMediaTypeHandler()?;
        (0..handler.GetMediaTypeCount()?)
            .map(|at| handler.GetMediaTypeByIndex(at))
            .collect()
    }
}

/// How a control is reached: which interface, and its number there.
enum Reach {
    Camera(i32),
    Picture(i32),
}

fn reach(control: Control) -> Reach {
    // The numbers of `CameraControlProperty` and `VideoProcAmpProperty`.
    match control {
        Control::Pan => Reach::Camera(0),
        Control::Tilt => Reach::Camera(1),
        Control::Zoom => Reach::Camera(3),
        Control::Exposure => Reach::Camera(4),
        Control::Focus => Reach::Camera(6),
        Control::Brightness => Reach::Picture(0),
        Control::Contrast => Reach::Picture(1),
        Control::Hue => Reach::Picture(2),
        Control::Saturation => Reach::Picture(3),
        Control::Sharpness => Reach::Picture(4),
        Control::Gamma => Reach::Picture(5),
        Control::WhiteBalance => Reach::Picture(7),
        Control::BacklightCompensation => Reach::Picture(8),
        Control::Gain => Reach::Picture(9),
    }
}

/// `..._Flags_Auto` and `..._Flags_Manual` of both interfaces.
const AUTO: i32 = 1;
const MANUAL: i32 = 2;

pub struct WindowsCamera {
    // Fields are dropped in this order; the runtime has to be last.
    video: Option<Video>,
    source: IMFMediaSource,
    activate: IMFActivate,
    hid: Hid,
    serial: String,
    _runtime: Runtime,
}

impl WindowsCamera {
    /// Open the camera with `wanted` as its USB serial number, or the only one plugged in.
    /// The video stays off.
    pub fn open(wanted: Option<&str>) -> Result<Self> {
        let runtime = Runtime::start()?;
        let mut cameras: Vec<(String, IMFActivate)> = video_devices()?
            .into_iter()
            .filter_map(|(link, activate)| Some((usb_device(&link)?, activate)))
            .collect();
        if let Some(wanted) = wanted {
            cameras.retain(|(device, _)| serial(device).is_some_and(|s| s.eq_ignore_ascii_case(wanted)));
        }
        if cameras.len() > 1 {
            let serials: Vec<&str> = cameras.iter().filter_map(|(d, _)| serial(d)).collect();
            return Err(Error::Transport(format!(
                "{} EMEET PIXY cameras are plugged in; pick one by its serial number: {}",
                cameras.len(),
                serials.join(", ")
            )));
        }
        let (device, activate) = cameras.pop().ok_or_else(|| {
            Error::Transport(match wanted {
                Some(wanted) => format!("no EMEET PIXY with serial number {wanted} is plugged in"),
                None => "no EMEET PIXY is plugged in".into(),
            })
        })?;
        let mut hid = None;
        for path in hid_paths()? {
            if usb_device(&path).as_deref() == Some(&device) {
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
        let source = Self::activate(&activate)?;
        Ok(Self {
            video: None,
            source,
            activate,
            hid,
            serial: serial(&device).unwrap_or_default().to_string(),
            _runtime: runtime,
        })
    }

    fn activate(activate: &IMFActivate) -> Result<IMFMediaSource> {
        // SAFETY: a live activation object.
        unsafe { activate.ActivateObject() }.map_err(|e| failed("cannot open the camera", e))
    }

    fn begin(&self, size: Size) -> windows::core::Result<Video> {
        let mailbox = Mailbox::default();
        let shared = Shared::default();
        let callback: IMFSourceReaderCallback = Receiver {
            mailbox: mailbox.clone(),
            reader: shared.clone(),
        }
        .into();
        // SAFETY: live objects and valid out pointers throughout.
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes = attributes.expect("created above");
            attributes.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback)?;
            let reader = MFCreateSourceReaderFromMediaSource(&self.source, &attributes)?;
            // 30 frames a second: the camera is said to ignore its zoom at 60.
            let mut best: Option<(u32, IMFMediaType)> = None;
            for at in 0.. {
                let Ok(kind) = reader.GetNativeMediaType(VIDEO, at) else {
                    break;
                };
                if let Some((s, rate)) = jpeg(&kind) {
                    let better = best
                        .as_ref()
                        .is_none_or(|(r, _)| rate.abs_diff(30) < r.abs_diff(30));
                    if s == size && better {
                        best = Some((rate, kind));
                    }
                }
            }
            let (_, kind) = best.ok_or(MF_E_INVALIDMEDIATYPE)?;
            reader.SetCurrentMediaType(VIDEO, None, &kind)?;
            shared.put(reader);
        }
        // Dropping it on the way out ends the video.
        let video = Video {
            size,
            mailbox,
            reader: shared,
        };
        video.reader.request()?;
        Ok(video)
    }
}

impl Drop for WindowsCamera {
    fn drop(&mut self) {
        drop(self.video.take());
        // SAFETY: the source is not used afterwards.
        unsafe {
            let _ = self.source.Shutdown();
            let _ = self.activate.ShutdownObject();
        }
    }
}

impl Hardware for WindowsCamera {
    fn firmware(&mut self) -> String {
        format!("{:x}.{:02x}", self.hid.release >> 8, self.hid.release & 0xFF)
    }

    fn serial(&mut self) -> String {
        self.serial.clone()
    }

    fn sizes(&mut self) -> Result<Vec<Size>> {
        let types = native_types(&self.source).map_err(|e| failed("cannot list picture sizes", e))?;
        let mut sizes: Vec<Size> = types.iter().filter_map(jpeg).map(|(size, _)| size).collect();
        sizes.sort();
        sizes.dedup();
        Ok(sizes)
    }

    fn get(&mut self, control: Control) -> Result<Option<Setting>> {
        let (mut min, mut max, mut step, mut default, mut caps) = (0, 0, 0, 0, 0);
        let (mut value, mut flags) = (0, 0);
        // SAFETY: valid out pointers on live interfaces.
        let read = unsafe {
            match reach(control) {
                Reach::Camera(at) => self.source.cast::<IAMCameraControl>().and_then(|c| {
                    c.GetRange(at, &mut min, &mut max, &mut step, &mut default, &mut caps)?;
                    c.Get(at, &mut value, &mut flags)
                }),
                Reach::Picture(at) => self.source.cast::<IAMVideoProcAmp>().and_then(|c| {
                    c.GetRange(at, &mut min, &mut max, &mut step, &mut default, &mut caps)?;
                    c.Get(at, &mut value, &mut flags)
                }),
            }
        };
        match read {
            Ok(()) => Ok(Some(Setting {
                value,
                auto: flags & AUTO != 0,
                min,
                max,
                step,
                default,
                can_auto: caps & AUTO != 0,
            })),
            // ERROR_NOT_FOUND, ERROR_SET_NOT_FOUND and E_PROP_ID_UNSUPPORTED: it has no such control.
            Err(e) if [0x8007_0490, 0x8007_0492, 0x8007_0057].contains(&(e.code().0 as u32)) => Ok(None),
            Err(e) => Err(failed(&format!("cannot read {}", control.name()), e)),
        }
    }

    fn set(&mut self, control: Control, value: i32, auto: bool) -> Result<()> {
        let flags = if auto { AUTO } else { MANUAL };
        // SAFETY: plain calls on live interfaces.
        unsafe {
            match reach(control) {
                Reach::Camera(at) => self
                    .source
                    .cast::<IAMCameraControl>()
                    .and_then(|c| c.Set(at, value, flags)),
                Reach::Picture(at) => self
                    .source
                    .cast::<IAMVideoProcAmp>()
                    .and_then(|c| c.Set(at, value, flags)),
            }
        }
        .map_err(|e| failed(&format!("cannot set {}", control.name()), e))
    }

    fn start(&mut self, size: Size) -> Result<()> {
        self.stop();
        match self.begin(size) {
            Ok(video) => {
                self.video = Some(video);
                Ok(())
            }
            Err(e) => {
                let error = failed("cannot start the video", e);
                // A reader that failed may have shut the source down with it.
                self.renew()?;
                Err(error)
            }
        }
    }

    fn stop(&mut self) {
        if self.video.take().is_some() {
            // Failing here shows at the next call, which finds the source shut down.
            let _ = self.renew();
        }
    }

    fn running(&self) -> Option<Size> {
        self.video.as_ref().map(|v| v.size)
    }

    fn frame(&mut self, patience: Duration) -> Result<Option<Vec<u8>>> {
        let Some(video) = &self.video else {
            return Err(Error::Transport("the video is not running".into()));
        };
        let deadline = Instant::now() + patience;
        let (arrivals, changed) = &*video.mailbox;
        let mut arrivals = arrivals.lock().unwrap();
        let seen = arrivals.count;
        loop {
            if arrivals.count > seen {
                return Ok(Some(std::mem::take(&mut arrivals.latest)));
            }
            if let Some(e) = &arrivals.error {
                return Err(failed("the video stopped", e.clone()));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            arrivals = changed.wait_timeout(arrivals, left).unwrap().0;
        }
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

impl WindowsCamera {
    /// Open the source again: a reader shuts it down when it ends.
    fn renew(&mut self) -> Result<()> {
        // SAFETY: the old source is not used afterwards.
        unsafe {
            let _ = self.source.Shutdown();
            let _ = self.activate.ShutdownObject();
        }
        self.source = Self::activate(&self.activate)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_paths_lead_to_the_device() {
        assert_eq!(
            instance(
                r"\\?\usb#vid_328f&pid_00c0&mi_00#7&1a2b&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global"
            ),
            r"USB\VID_328F&PID_00C0&MI_00\7&1A2B&0&0000"
        );
        assert_eq!(
            instance(r"\\?\HID#VID_328F&PID_00C0&MI_04#8&3c&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"),
            r"HID\VID_328F&PID_00C0&MI_04\8&3C&0&0000"
        );
        assert_eq!(serial(r"USB\VID_328F&PID_00C0\A1B2C3"), Some("A1B2C3"));
        assert_eq!(serial(r"USB\VID_328F&PID_00C0\6&22&0&3"), None);
    }
}
