//! Cameras and capture sticks on Windows, through Media Foundation and the driver
//! Windows itself installs for USB video. Nothing has to be installed.
//!
//! A [`VideoDevice`] is one of them, found by its USB ids. Opening it leaves the
//! video off (ADR 0005). It is used from one thread, and its calls block.
//! What a frame means is the adapter's business: JPEG for most, temperatures for some.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::null_mut;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hwmcp_core::{Error, Result};
use windows::core::{implement, Interface, GUID, HRESULT, PWSTR};
use windows::Win32::Media::DirectShow::{IAMCameraControl, IAMVideoProcAmp};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;

/// The only video stream that is read.
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Which devices are meant, and what error messages call them.
#[derive(Debug, Clone, Copy)]
pub struct Model {
    pub vendor: u16,
    pub product: u16,
    /// The product, such as `EMEET PIXY`.
    pub name: &'static str,
    /// What it is, such as `camera`.
    pub kind: &'static str,
}

impl Model {
    fn failed(&self, what: &str, error: windows::core::Error) -> Error {
        // What Windows says when another program has the device depends on where it notices.
        const TAKEN: [u32; 4] = [0xC00D_3704, 0xC00D_3EA3, 0x8007_0020, 0x8007_00AA];
        let code = error.code().0 as u32;
        let kind = self.kind;
        Error::Transport(if TAKEN.contains(&code) {
            format!("{what}: another program is using the {kind}")
        } else if code == 0x8007_0005 {
            format!(
                "{what}: Windows does not let desktop apps use the {kind} (Settings, Privacy & security, Camera)"
            )
        } else {
            format!("{what}: {} ({code:#010x})", error.message())
        })
    }
}

/// One way the device can send its video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Format {
    /// The four letters of the encoding, such as `MJPG` or `YUY2`.
    pub encoding: String,
    pub width: u32,
    pub height: u32,
    /// Frames per second, rounded.
    pub rate: u32,
}

/// A standard control, by its number in the enumeration of its interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// `CameraControlProperty`: pan, tilt, zoom, exposure, focus.
    Camera(i32),
    /// `VideoProcAmpProperty`: brightness, contrast and the like.
    Picture(i32),
}

/// Where a control stands and what it takes, as the device reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting {
    pub value: i32,
    /// The device chooses the value itself.
    pub auto: bool,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
    /// The device can choose the value itself.
    pub can_auto: bool,
}

/// `..._Flags_Auto` and `..._Flags_Manual` of both interfaces.
const AUTO: i32 = 1;
const MANUAL: i32 = 2;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The device instance an interface path belongs to:
/// `\\?\usb#vid_1234&pid_abcd&mi_00#6&1&0&0000#{guid}\global` → `USB\VID_1234&PID_ABCD&MI_00\6&1&0&0000`.
fn instance(path: &str) -> String {
    let body = path.trim_start_matches(r"\\?\");
    let body = body.rsplit_once("#{").map_or(body, |(head, _)| head);
    body.replace('#', "\\").to_ascii_uppercase()
}

/// The instance id of the USB device that the interface at `path` belongs to, whatever the interface is:
/// video, or the HID reports of the same camera.
pub fn usb_device(path: &str) -> Option<String> {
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
pub fn serial(device: &str) -> Option<&str> {
    device.rsplit('\\').next().filter(|s| !s.contains('&'))
}

/// The release number in the hardware id Windows gives a USB device, `...&REV_2100`, as `21.00`.
pub fn release(device: &str) -> Option<String> {
    let id = wide(device);
    let mut node = 0u32;
    let mut buffer = [0u16; 512];
    let mut length = std::mem::size_of_val(&buffer) as u32;
    // SAFETY: valid pointers, and `length` is the size of the buffer in bytes.
    let read = unsafe {
        CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) == CR_SUCCESS
            && CM_Get_DevNode_Registry_PropertyW(
                node,
                CM_DRP_HARDWAREID,
                null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut length,
                0,
            ) == CR_SUCCESS
    };
    read.then(|| revision(&String::from_utf16_lossy(&buffer)))
        .flatten()
}

fn revision(id: &str) -> Option<String> {
    let digits = id.split_once("&REV_")?.1.get(..4)?;
    Some(format!("{}.{}", &digits[..2], &digits[2..]))
}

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
    format: Format,
    mailbox: Mailbox,
    reader: Shared,
}

impl Drop for Video {
    fn drop(&mut self) {
        self.reader.end();
    }
}

/// COM and Media Foundation, for as long as a device is open. Dropped last.
struct Runtime {
    /// COM is started and stopped per thread, so this must stay on its own.
    _here: PhantomData<*const ()>,
}

impl Runtime {
    fn start(model: &Model) -> Result<Self> {
        // SAFETY: balanced by `drop`, on the same thread: a `VideoDevice` cannot leave its thread.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|e| model.failed("cannot start COM", e))?;
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                CoUninitialize();
                return Err(model.failed("cannot start Media Foundation", e));
            }
        }
        Ok(Self { _here: PhantomData })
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

/// The symbolic links of the video devices with the USB ids of a model, and what opens them.
fn video_devices(model: &Model) -> Result<Vec<(String, IMFActivate)>> {
    let listing = |e| model.failed("cannot list cameras", e);
    let wanted = format!("vid_{:04x}&pid_{:04x}", model.vendor, model.product);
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

/// The four letters of an encoding, which are the start of its id.
fn letters(subtype: &GUID) -> String {
    let four = subtype.data1.to_le_bytes();
    if four.iter().all(u8::is_ascii_graphic) {
        String::from_utf8_lossy(&four).into_owned()
    } else {
        format!("{:08X}", subtype.data1)
    }
}

fn format_of(kind: &IMFMediaType) -> Option<Format> {
    // SAFETY: plain attribute reads.
    let (subtype, size, rate) = unsafe {
        (
            kind.GetGUID(&MF_MT_SUBTYPE).ok()?,
            kind.GetUINT64(&MF_MT_FRAME_SIZE).ok()?,
            kind.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0),
        )
    };
    let (frames, seconds) = (rate >> 32, (rate & 0xFFFF_FFFF).max(1));
    Some(Format {
        encoding: letters(&subtype),
        width: (size >> 32) as u32,
        height: size as u32,
        rate: ((frames + seconds / 2) / seconds) as u32,
    })
}

/// Every type the device's video stream offers.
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

/// One camera or capture stick.
pub struct VideoDevice {
    // Fields are dropped in this order; the runtime has to be last.
    video: Option<Video>,
    source: IMFMediaSource,
    activate: IMFActivate,
    /// The instance id of the USB device.
    device: String,
    model: Model,
    _runtime: Runtime,
}

impl VideoDevice {
    /// Open the device with `wanted` as its USB serial number, or the only one plugged in.
    /// The video stays off.
    pub fn open(model: Model, wanted: Option<&str>) -> Result<Self> {
        let Model { name, kind, .. } = model;
        let runtime = Runtime::start(&model)?;
        let mut devices: Vec<(String, IMFActivate)> = video_devices(&model)?
            .into_iter()
            .filter_map(|(link, activate)| Some((usb_device(&link)?, activate)))
            .collect();
        if let Some(wanted) = wanted {
            devices.retain(|(device, _)| serial(device).is_some_and(|s| s.eq_ignore_ascii_case(wanted)));
        }
        if devices.len() > 1 {
            let serials: Vec<&str> = devices.iter().filter_map(|(d, _)| serial(d)).collect();
            return Err(Error::Transport(format!(
                "{} {name} {kind}s are plugged in; pick one by its serial number: {}",
                devices.len(),
                serials.join(", ")
            )));
        }
        let (device, activate) = devices.pop().ok_or_else(|| {
            Error::Transport(match wanted {
                Some(wanted) => format!("no {name} with serial number {wanted} is plugged in"),
                None => format!("no {name} is plugged in"),
            })
        })?;
        let source = Self::activate(&model, &activate)?;
        Ok(Self {
            video: None,
            source,
            activate,
            device,
            model,
            _runtime: runtime,
        })
    }

    fn activate(model: &Model, activate: &IMFActivate) -> Result<IMFMediaSource> {
        // SAFETY: a live activation object.
        unsafe { activate.ActivateObject() }
            .map_err(|e| model.failed(&format!("cannot open the {}", model.kind), e))
    }

    /// The instance id of the USB device, to find its other interfaces with [`usb_device`].
    pub fn usb_device(&self) -> &str {
        &self.device
    }

    /// The name the device gives itself.
    pub fn name(&self) -> String {
        let (mut text, mut length) = (PWSTR::null(), 0u32);
        // SAFETY: valid out pointers; the text is copied and freed once.
        unsafe {
            let read = self.activate.GetAllocatedString(
                &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
                &mut text,
                &mut length,
            );
            if read.is_err() {
                return String::new();
            }
            let name = text.to_string().unwrap_or_default();
            CoTaskMemFree(Some(text.0 as *const c_void));
            name
        }
    }

    /// Its USB serial number, or nothing.
    pub fn serial(&self) -> String {
        serial(&self.device).unwrap_or_default().to_string()
    }

    /// Its USB release number, which many devices use for the firmware version: `21.00`, or nothing.
    pub fn release(&self) -> String {
        release(&self.device).unwrap_or_default()
    }

    /// Every format it offers, in its own order.
    pub fn formats(&self) -> Result<Vec<Format>> {
        let types =
            native_types(&self.source).map_err(|e| self.model.failed("cannot list the video formats", e))?;
        Ok(types.iter().filter_map(format_of).collect())
    }

    /// Read a control; `None` when the device does not have it. `name` is for error messages.
    pub fn get(&self, control: Control, name: &str) -> Result<Option<Setting>> {
        let (mut min, mut max, mut step, mut default, mut caps) = (0, 0, 0, 0, 0);
        let (mut value, mut flags) = (0, 0);
        // SAFETY: valid out pointers on live interfaces.
        let read = unsafe {
            match control {
                Control::Camera(at) => self.source.cast::<IAMCameraControl>().and_then(|c| {
                    c.GetRange(at, &mut min, &mut max, &mut step, &mut default, &mut caps)?;
                    c.Get(at, &mut value, &mut flags)
                }),
                Control::Picture(at) => self.source.cast::<IAMVideoProcAmp>().and_then(|c| {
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
            Err(e) => Err(self.model.failed(&format!("cannot read {name}"), e)),
        }
    }

    /// Set a control, or leave it to the device with `auto`.
    pub fn set(&self, control: Control, name: &str, value: i32, auto: bool) -> Result<()> {
        let flags = if auto { AUTO } else { MANUAL };
        // SAFETY: plain calls on live interfaces.
        unsafe {
            match control {
                Control::Camera(at) => self
                    .source
                    .cast::<IAMCameraControl>()
                    .and_then(|c| c.Set(at, value, flags)),
                Control::Picture(at) => self
                    .source
                    .cast::<IAMVideoProcAmp>()
                    .and_then(|c| c.Set(at, value, flags)),
            }
        }
        .map_err(|e| self.model.failed(&format!("cannot set {name}"), e))
    }

    /// Start the video in the format with the lowest `rank`; `None` rules a format out. The light of
    /// a camera goes on, and other programs cannot use the device.
    pub fn start(&mut self, rank: impl Fn(&Format) -> Option<u32>) -> Result<()> {
        self.stop();
        match self.begin(rank) {
            Ok(Some(video)) => {
                self.video = Some(video);
                Ok(())
            }
            outcome => {
                // A reader that ended or failed may have shut the source down with it.
                self.renew()?;
                Err(match outcome {
                    Err(e) => self.model.failed("cannot start the video", e),
                    Ok(_) => Error::Unsupported(format!(
                        "the {} does not offer the video format asked for",
                        self.model.kind
                    )),
                })
            }
        }
    }

    /// `None` when no format will do.
    fn begin(&self, rank: impl Fn(&Format) -> Option<u32>) -> windows::core::Result<Option<Video>> {
        let mailbox = Mailbox::default();
        let shared = Shared::default();
        let callback: IMFSourceReaderCallback = Receiver {
            mailbox: mailbox.clone(),
            reader: shared.clone(),
        }
        .into();
        // SAFETY: live objects and valid out pointers throughout.
        let format = unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes = attributes.expect("created above");
            attributes.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback)?;
            let reader = MFCreateSourceReaderFromMediaSource(&self.source, &attributes)?;
            let best = (0..)
                .map_while(|at| reader.GetNativeMediaType(VIDEO, at).ok())
                .filter_map(|kind| {
                    let format = format_of(&kind)?;
                    Some((rank(&format)?, format, kind))
                })
                .min_by_key(|(rank, ..)| *rank);
            let Some((_, format, kind)) = best else {
                return Ok(None);
            };
            reader.SetCurrentMediaType(VIDEO, None, &kind)?;
            shared.put(reader);
            format
        };
        // Dropping it on the way out ends the video.
        let video = Video {
            format,
            mailbox,
            reader: shared,
        };
        video.reader.request()?;
        Ok(Some(video))
    }

    /// Stop the video. Does nothing when it is not running.
    pub fn stop(&mut self) {
        if self.video.take().is_some() {
            // Failing here shows at the next call, which finds the source shut down.
            let _ = self.renew();
        }
    }

    /// The format of the running video.
    pub fn running(&self) -> Option<&Format> {
        self.video.as_ref().map(|v| &v.format)
    }

    /// The next frame to arrive from now on, as the device sent it; `None` when none came in time.
    pub fn frame(&mut self, patience: Duration) -> Result<Option<Vec<u8>>> {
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
                return Err(self.model.failed("the video stopped", e.clone()));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            arrivals = changed.wait_timeout(arrivals, left).unwrap().0;
        }
    }

    /// Open the source again: a reader shuts it down when it ends.
    fn renew(&mut self) -> Result<()> {
        self.close();
        self.source = Self::activate(&self.model, &self.activate)?;
        Ok(())
    }

    /// The source is not used after this.
    fn close(&self) {
        // SAFETY: plain calls on live objects.
        unsafe {
            let _ = self.source.Shutdown();
            let _ = self.activate.ShutdownObject();
        }
    }
}

impl Drop for VideoDevice {
    fn drop(&mut self) {
        drop(self.video.take());
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_paths_lead_to_the_device() {
        assert_eq!(
            instance(
                r"\\?\usb#vid_1234&pid_abcd&mi_00#7&1a2b&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global"
            ),
            r"USB\VID_1234&PID_ABCD&MI_00\7&1A2B&0&0000"
        );
        assert_eq!(
            instance(r"\\?\HID#VID_1234&PID_ABCD&MI_04#8&3c&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"),
            r"HID\VID_1234&PID_ABCD&MI_04\8&3C&0&0000"
        );
        assert_eq!(serial(r"USB\VID_1234&PID_ABCD\A1B2C3"), Some("A1B2C3"));
        assert_eq!(serial(r"USB\VID_1234&PID_ABCD\6&22&0&3"), None);
        assert_eq!(
            revision("USB\\VID_1234&PID_ABCD&REV_2100\0USB\\VID_1234&PID_ABCD\0"),
            Some("21.00".into())
        );
        assert_eq!(revision("USB\\VID_1234&PID_ABCD"), None);
    }

    #[test]
    fn encodings_are_named_by_their_letters() {
        assert_eq!(letters(&MFVideoFormat_MJPG), "MJPG");
        assert_eq!(letters(&MFVideoFormat_YUY2), "YUY2");
        // RGB24 has a number instead.
        assert_eq!(letters(&MFVideoFormat_RGB24), "00000014");
    }

    #[test]
    fn a_missing_device_is_named() {
        let model = Model {
            vendor: 0xFFFF,
            product: 0xFFFF,
            name: "ACME Eye",
            kind: "camera",
        };
        let error = VideoDevice::open(model, Some("A1")).err().unwrap().to_string();
        assert!(
            error.contains("no ACME Eye with serial number A1 is plugged in"),
            "{error}"
        );
    }
}
