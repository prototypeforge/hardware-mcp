//! A USB HID device that sends and receives fixed-size reports without report
//! ids, such as a FNIRSI FNB58, as a byte stream: what is written goes out in
//! reports of `size` bytes, and what the device sends is read as the
//! concatenation of its reports.
//!
//! Windows: the interface the HID class driver offers, opened by path, with
//! reads that give up every 200 ms so the stream can be closed while the device
//! is silent. Linux: the device's `/dev/hidraw*` node, read without blocking.
//! Both need no driver or permission beyond those of a user of the device.
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hwmcp_core::{Error, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};

use crate::BoxStream;

/// How long one read waits before it looks whether the stream was closed.
const PATIENCE: Duration = Duration::from_millis(200);

/// One end of the device, used from one thread.
trait Reports: Send + 'static {
    /// One report of `size` bytes, or `None` when none came within [`PATIENCE`].
    fn read(&mut self) -> io::Result<Option<Vec<u8>>>;
    fn write(&mut self, report: &[u8]) -> io::Result<()>;
}

/// The stream a caller holds; closing it lets the device threads end.
struct HidStream {
    inner: DuplexStream,
    closed: Arc<AtomicBool>,
}

impl Drop for HidStream {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

impl AsyncRead for HidStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for HidStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Run the two ends on threads of their own, joined to the stream by a pipe.
fn bridge(mut reader: impl Reports, mut writer: impl Reports, size: usize) -> Result<BoxStream> {
    let runtime = tokio::runtime::Handle::try_current()
        .map_err(|_| Error::Transport("a HID device is opened from within the runtime".into()))?;
    let (outside, inside) = tokio::io::duplex(64 * size);
    let (mut from_caller, mut to_caller) = tokio::io::split(inside);
    let closed = Arc::new(AtomicBool::new(false));
    let stop = closed.clone();
    let rt = runtime.clone();
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match reader.read() {
                Ok(Some(report)) => {
                    if rt.block_on(to_caller.write_all(&report)).is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                // The device is gone: the caller reads the end of the stream.
                Err(_) => break,
            }
        }
    });
    std::thread::spawn(move || {
        let mut report = vec![0u8; size];
        while runtime.block_on(from_caller.read_exact(&mut report)).is_ok() {
            if writer.write(&report).is_err() {
                break;
            }
        }
    });
    Ok(Box::new(HidStream {
        inner: outside,
        closed,
    }))
}

/// Open the HID interface of USB device `vendor:product`, the one with `serial`
/// if given, else the only one plugged in. Reports are `size` bytes.
pub fn open(vendor: u16, product: u16, serial: Option<&str>, size: usize) -> Result<BoxStream> {
    let what = format!("{vendor:04x}:{product:04x}");
    let mut found = platform::find(vendor, product)?;
    if let Some(serial) = serial {
        found.retain(|(_, s)| s.eq_ignore_ascii_case(serial));
    }
    let path = match found.as_slice() {
        [(path, _)] => path.clone(),
        [] => {
            return Err(Error::Transport(match serial {
                Some(serial) => format!("no HID device {what} with serial number {serial} is plugged in"),
                None => format!("no HID device {what} is plugged in"),
            }))
        }
        several => {
            let serials: Vec<&str> = several.iter().map(|(_, s)| s.as_str()).collect();
            return Err(Error::Transport(format!(
                "{} HID devices {what} are plugged in; pick one by its serial number: {}",
                several.len(),
                serials.join(", ")
            )));
        }
    };
    let (reader, writer) = platform::open(&path, size)
        .map_err(|e| Error::Transport(format!("cannot open HID device {what} ({path}): {e}")))?;
    bridge(reader, writer, size)
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::ptr::{null, null_mut};

    use hwmcp_core::{Error, Result};
    use windows_sys::core::GUID;
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_Device_IDW, CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW, CM_Get_Parent,
        CM_Locate_DevNodeW, CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    use super::{Reports, PATIENCE};

    /// The HID device interface class.
    const HID: GUID = GUID::from_u128(0x4d1e55b2_f16f_11cf_88cb_001111000030);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    /// The device instance an interface path belongs to:
    /// `\\?\HID#VID_2E3C&PID_5558&MI_03#9&33e2e833&0&0000#{guid}` → `HID\VID_2E3C&PID_5558&MI_03\9&33e2e833&0&0000`.
    pub(super) fn instance(path: &str) -> String {
        let body = path.trim_start_matches(r"\\?\");
        let body = body.rsplit_once('#').map_or(body, |(head, _)| head);
        body.replace('#', "\\")
    }

    /// The USB serial number of the device an interface belongs to: the last part of the
    /// instance id of the composite USB device two levels up (HID ← interface ← device).
    fn serial(path: &str) -> String {
        let id = wide(&instance(path));
        let mut node = 0u32;
        // SAFETY: `id` is a NUL-terminated wide string and `node` a valid out pointer.
        if unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) } != CR_SUCCESS {
            return String::new();
        }
        let mut device = String::new();
        for _ in 0..2 {
            let mut parent = 0u32;
            // SAFETY: `parent` is a valid out pointer and `node` came from configuration manager.
            if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
                return String::new();
            }
            node = parent;
            let mut buffer = [0u16; 256];
            // SAFETY: the buffer and its length match.
            if unsafe { CM_Get_Device_IDW(node, buffer.as_mut_ptr(), buffer.len() as u32, 0) } != CR_SUCCESS {
                return String::new();
            }
            let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
            device = String::from_utf16_lossy(&buffer[..end]);
            // A device that is not composite is the HID function's direct parent.
            if !device.contains("&MI_") {
                break;
            }
        }
        // Without a serial number Windows makes one up, with an "&" in it.
        let last = device.rsplit('\\').next().unwrap_or_default();
        if last.contains('&') {
            String::new()
        } else {
            last.to_string()
        }
    }

    /// Interface paths of the HID functions of `vendor:product` plugged in, with their serial numbers.
    pub(super) fn find(vendor: u16, product: u16) -> Result<Vec<(String, String)>> {
        let failed = |what: &str| Error::Transport(format!("cannot list HID devices: {what}"));
        let mut length = 0u32;
        // SAFETY: valid pointers; a null device id lists every interface of the class.
        if unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut length,
                &HID,
                null(),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        } != CR_SUCCESS
        {
            return Err(failed("size"));
        }
        let mut list = vec![0u16; length as usize];
        // SAFETY: the buffer holds `length` characters.
        if unsafe {
            CM_Get_Device_Interface_ListW(
                &HID,
                null(),
                list.as_mut_ptr(),
                length,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        } != CR_SUCCESS
        {
            return Err(failed("list"));
        }
        let wanted = format!("vid_{vendor:04x}&pid_{product:04x}");
        Ok(list
            .split(|&c| c == 0)
            .filter(|p| !p.is_empty())
            .map(String::from_utf16_lossy)
            .filter(|p| p.to_ascii_lowercase().contains(&wanted))
            .map(|p| {
                let serial = serial(&p);
                (p, serial)
            })
            .collect())
    }

    struct Handle {
        handle: HANDLE,
        event: HANDLE,
        size: usize,
    }

    // SAFETY: the handles are used by one thread at a time; each end has its own.
    unsafe impl Send for Handle {}

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: both were opened by `connect` and are closed once.
            unsafe {
                CloseHandle(self.handle);
                CloseHandle(self.event);
            }
        }
    }

    impl Handle {
        fn connect(path: &str, size: usize) -> io::Result<Self> {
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
            // SAFETY: a manual-reset event, unnamed.
            let event = unsafe { CreateEventW(null(), 1, 0, null()) };
            if event.is_null() {
                let e = io::Error::last_os_error();
                // SAFETY: opened above.
                unsafe { CloseHandle(handle) };
                return Err(e);
            }
            Ok(Self { handle, event, size })
        }

        /// Start an overlapped transfer and wait for it, up to `patience` if given.
        /// `None`: it did not finish in time and was cancelled.
        fn transfer(
            &mut self,
            buffer: &mut [u8],
            write: bool,
            patience: Option<u32>,
        ) -> io::Result<Option<usize>> {
            // SAFETY: OVERLAPPED is plain data, valid when zeroed.
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = self.event;
            // SAFETY: the buffer and the OVERLAPPED outlive the transfer: it is waited for,
            // or cancelled and then waited for, before this returns.
            unsafe {
                ResetEvent(self.event);
                let started = if write {
                    WriteFile(
                        self.handle,
                        buffer.as_ptr(),
                        buffer.len() as u32,
                        null_mut(),
                        &mut overlapped,
                    )
                } else {
                    ReadFile(
                        self.handle,
                        buffer.as_mut_ptr(),
                        buffer.len() as u32,
                        null_mut(),
                        &mut overlapped,
                    )
                };
                if started == 0 && GetLastError() != ERROR_IO_PENDING {
                    return Err(io::Error::last_os_error());
                }
                let waited = WaitForSingleObject(self.event, patience.unwrap_or(u32::MAX));
                let mut done = 0u32;
                if waited == WAIT_TIMEOUT {
                    CancelIoEx(self.handle, &overlapped);
                    GetOverlappedResult(self.handle, &overlapped, &mut done, 1);
                    return Ok(None);
                }
                if waited != WAIT_OBJECT_0 {
                    return Err(io::Error::last_os_error());
                }
                if GetOverlappedResult(self.handle, &overlapped, &mut done, 1) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(done as usize))
            }
        }
    }

    impl Reports for Handle {
        fn read(&mut self) -> io::Result<Option<Vec<u8>>> {
            // Report id 0 comes first.
            let mut buffer = vec![0u8; self.size + 1];
            match self.transfer(&mut buffer, false, Some(PATIENCE.as_millis() as u32))? {
                None => Ok(None),
                Some(n) if n == buffer.len() => Ok(Some(buffer.split_off(1))),
                Some(n) => Err(io::Error::other(format!(
                    "a report of {n} bytes instead of {}",
                    buffer.len()
                ))),
            }
        }

        fn write(&mut self, report: &[u8]) -> io::Result<()> {
            let mut buffer = Vec::with_capacity(report.len() + 1);
            buffer.push(0);
            buffer.extend_from_slice(report);
            match self.transfer(&mut buffer, true, Some(1000))? {
                Some(_) => Ok(()),
                None => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the device took no report for 1 s",
                )),
            }
        }
    }

    /// One handle for reading and one for writing, so neither waits for the other.
    pub(super) fn open(path: &str, size: usize) -> io::Result<(impl Reports, impl Reports)> {
        Ok((Handle::connect(path, size)?, Handle::connect(path, size)?))
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::unix::fs::OpenOptionsExt;

    use hwmcp_core::Result;

    use super::{Reports, PATIENCE};

    const O_NONBLOCK: i32 = 0o4000;

    /// `/dev/hidraw*` nodes of `vendor:product`, with their serial numbers.
    pub(super) fn find(vendor: u16, product: u16) -> Result<Vec<(String, String)>> {
        let wanted = format!(":{vendor:08X}:{product:08X}");
        let mut found = Vec::new();
        for entry in std::fs::read_dir("/sys/class/hidraw")
            .into_iter()
            .flatten()
            .flatten()
        {
            let Ok(uevent) = std::fs::read_to_string(entry.path().join("device/uevent")) else {
                continue;
            };
            let field = |key: &str| {
                uevent
                    .lines()
                    .find_map(|l| l.strip_prefix(key))
                    .unwrap_or_default()
                    .to_string()
            };
            if field("HID_ID=").to_ascii_uppercase().ends_with(&wanted) {
                let node = format!("/dev/{}", entry.file_name().to_string_lossy());
                found.push((node, field("HID_UNIQ=")));
            }
        }
        found.sort();
        Ok(found)
    }

    struct Node {
        file: File,
        size: usize,
    }

    impl Reports for Node {
        fn read(&mut self) -> io::Result<Option<Vec<u8>>> {
            let mut buffer = vec![0u8; self.size];
            let step = std::time::Duration::from_millis(5);
            for _ in 0..PATIENCE.as_millis() / step.as_millis() {
                match self.file.read(&mut buffer) {
                    Ok(n) if n == self.size => return Ok(Some(buffer)),
                    Ok(n) => {
                        return Err(io::Error::other(format!(
                            "a report of {n} bytes instead of {}",
                            self.size
                        )))
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(step),
                    Err(e) => return Err(e),
                }
            }
            Ok(None)
        }

        fn write(&mut self, report: &[u8]) -> io::Result<()> {
            // Report number 0 first, for a device without report ids.
            let mut buffer = Vec::with_capacity(report.len() + 1);
            buffer.push(0);
            buffer.extend_from_slice(report);
            self.file.write_all(&buffer)
        }
    }

    pub(super) fn open(path: &str, size: usize) -> io::Result<(impl Reports, impl Reports)> {
        let open = || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(O_NONBLOCK)
                .open(path)
        };
        Ok((Node { file: open()?, size }, Node { file: open()?, size }))
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use std::io;

    use hwmcp_core::{Error, Result};

    use super::Reports;

    struct Never;

    impl Reports for Never {
        fn read(&mut self) -> io::Result<Option<Vec<u8>>> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn write(&mut self, _report: &[u8]) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    pub(super) fn find(_vendor: u16, _product: u16) -> Result<Vec<(String, String)>> {
        Err(Error::Unsupported(
            "HID devices are supported on Windows and Linux only".into(),
        ))
    }

    pub(super) fn open(_path: &str, _size: usize) -> io::Result<(impl Reports, impl Reports)> {
        Err::<(Never, Never), _>(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// A device that echoes each report back with its first byte incremented.
    #[derive(Clone, Default)]
    struct Echo(Arc<Mutex<VecDeque<Vec<u8>>>>);

    impl Reports for Echo {
        fn read(&mut self) -> io::Result<Option<Vec<u8>>> {
            let next = self.0.lock().unwrap().pop_front();
            if next.is_none() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(next)
        }
        fn write(&mut self, report: &[u8]) -> io::Result<()> {
            let mut back = report.to_vec();
            back[0] += 1;
            self.0.lock().unwrap().push_back(back);
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reports_pass_both_ways_as_bytes() {
        let device = Echo::default();
        let mut stream = bridge(device.clone(), device, 4).unwrap();
        // Two reports written in pieces come back whole.
        stream.write_all(&[1, 2]).await.unwrap();
        stream.write_all(&[3, 4, 10, 20, 30, 40]).await.unwrap();
        let mut back = [0u8; 8];
        tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut back))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(back, [2, 2, 3, 4, 11, 20, 30, 40]);
    }

    #[cfg(windows)]
    #[test]
    fn interface_paths_name_their_device() {
        assert_eq!(
            platform::instance(
                r"\\?\HID#VID_2E3C&PID_5558&MI_03#9&33e2e833&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"
            ),
            r"HID\VID_2E3C&PID_5558&MI_03\9&33e2e833&0&0000"
        );
    }
}
