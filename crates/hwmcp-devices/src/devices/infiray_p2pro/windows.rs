//! The camera on Windows: its video through Media Foundation, on the
//! driver Windows itself installs. Nothing has to be installed.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hwmcp_core::{Error, Result};
use windows::core::{implement, HRESULT, PWSTR};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;

use super::hardware::{Hardware, HEIGHT, WIDTH};
use super::{PRODUCT, VENDOR};

/// The only video stream that is read.
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

fn failed(what: &str, error: windows::core::Error) -> Error {
    // What Windows says when another program has the camera depends on where it notices.
    const TAKEN: [u32; 4] = [0xC00D_3704, 0xC00D_3EA3, 0x8007_0020, 0x8007_00AA];
    let code = error.code().0 as u32;
    Error::Transport(if TAKEN.contains(&code) {
        format!("{what}: another program is using the thermal camera")
    } else if error.code() == MF_E_INVALIDMEDIATYPE {
        format!("{what}: it does not send temperatures the way an InfiRay P2 Pro does")
    } else if code == 0x8007_0005 {
        format!(
            "{what}: Windows does not let desktop apps use cameras (Settings, Privacy & security, Camera)"
        )
    } else {
        format!("{what}: {} ({code:#010x})", error.message())
    })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The device instance an interface path belongs to:
/// `\\?\usb#vid_0bda&pid_5830&mi_00#6&1&0&0000#{guid}\global` → `USB\VID_0BDA&PID_5830&MI_00\6&1&0&0000`.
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
    // Interface ← device.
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

/// The release number in the hardware id Windows gives a USB device, `...&REV_2100`, as `21.00`.
fn release(device: &str) -> Option<String> {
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

/// Whether this is the format that holds the temperatures below the picture.
fn is_thermal(kind: &IMFMediaType) -> bool {
    // SAFETY: plain attribute reads.
    let (subtype, size) = unsafe { (kind.GetGUID(&MF_MT_SUBTYPE), kind.GetUINT64(&MF_MT_FRAME_SIZE)) };
    let both = ((WIDTH as u64) << 32) | (2 * HEIGHT as u64);
    subtype.is_ok_and(|s| s == MFVideoFormat_YUY2) && size.is_ok_and(|s| s == both)
}

pub struct WindowsCamera {
    // Fields are dropped in this order; the runtime has to be last.
    video: Option<Video>,
    source: IMFMediaSource,
    activate: IMFActivate,
    device: String,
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
                "{} thermal cameras are plugged in; pick one by its serial number: {}",
                cameras.len(),
                serials.join(", ")
            )));
        }
        let (device, activate) = cameras.pop().ok_or_else(|| {
            Error::Transport(match wanted {
                Some(wanted) => format!("no InfiRay P2 Pro with serial number {wanted} is plugged in"),
                None => "no InfiRay P2 Pro is plugged in".into(),
            })
        })?;
        let source = Self::activate(&activate)?;
        Ok(Self {
            video: None,
            source,
            activate,
            device,
            _runtime: runtime,
        })
    }

    fn activate(activate: &IMFActivate) -> Result<IMFMediaSource> {
        // SAFETY: a live activation object.
        unsafe { activate.ActivateObject() }.map_err(|e| failed("cannot open the camera", e))
    }

    fn begin(&self) -> windows::core::Result<Video> {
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
            let kind = (0..)
                .map_while(|at| reader.GetNativeMediaType(VIDEO, at).ok())
                .find(is_thermal)
                .ok_or(MF_E_INVALIDMEDIATYPE)?;
            reader.SetCurrentMediaType(VIDEO, None, &kind)?;
            shared.put(reader);
        }
        // Dropping it on the way out ends the video.
        let video = Video {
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
    fn name(&mut self) -> String {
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

    fn firmware(&mut self) -> String {
        release(&self.device).unwrap_or_default()
    }

    fn serial(&mut self) -> String {
        serial(&self.device).unwrap_or_default().to_string()
    }

    fn start(&mut self) -> Result<()> {
        self.stop();
        match self.begin() {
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

    fn running(&self) -> bool {
        self.video.is_some()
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

    /// With a camera plugged in: frames in the file that `P2PRO_FRAMES` names.
    #[test]
    #[ignore = "needs a camera"]
    fn frames_of_a_real_camera() {
        let mut camera = WindowsCamera::open(None).unwrap();
        println!("{:?} {:?}", camera.name(), camera.firmware());
        let begun = Instant::now();
        camera.start().unwrap();
        let mut all = Vec::new();
        for at in 0..500 {
            let frame = camera.frame(Duration::from_secs(10)).unwrap().unwrap();
            if at % 100 == 0 {
                println!("{at} {:?} {}", begun.elapsed(), frame.len());
            }
            all.extend(frame);
        }
        if let Ok(path) = std::env::var("P2PRO_FRAMES") {
            std::fs::write(path, all).unwrap();
        }
    }

    #[test]
    fn interface_paths_lead_to_the_device() {
        assert_eq!(
            instance(
                r"\\?\usb#vid_0bda&pid_5830&mi_00#7&1a2b&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global"
            ),
            r"USB\VID_0BDA&PID_5830&MI_00\7&1A2B&0&0000"
        );
        assert_eq!(serial(r"USB\VID_0BDA&PID_5830\A1B2C3"), Some("A1B2C3"));
        assert_eq!(
            revision("USB\\VID_0BDA&PID_5830&REV_2100\0USB\\VID_0BDA&PID_5830\0"),
            Some("21.00".into())
        );
        assert_eq!(serial(r"USB\VID_0BDA&PID_5830\6&22&0&3"), None);
    }
}
