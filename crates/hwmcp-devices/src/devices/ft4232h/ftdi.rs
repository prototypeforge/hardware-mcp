//! One channel of an FTDI FT4232H, below the level of any bus: its bit modes,
//! its pins, its UART line settings and its byte pipe.
//!
//! Windows: through FTDI's own D2XX library, `ftd2xx.dll`, which their driver
//! installs with the COM ports. It is loaded when a channel is opened, from the
//! system directory only. A channel and its COM port cannot be open at once.
//! Other systems: not yet; the channels are ordinary serial ports there.
use std::time::Duration;

use hwmcp_core::Result;

/// What the channel's pins are wired to inside the chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitMode {
    /// The UART, as after power-up.
    Uart = 0x00,
    /// Every byte written is put on the pins.
    Bitbang = 0x01,
    /// The serial engine for I2C, SPI and JTAG; channels A and B only.
    Mpsse = 0x02,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parity {
    None = 0,
    Odd = 1,
    Even = 2,
}

/// UART line settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Line {
    pub baud: u32,
    pub data_bits: u8,
    pub parity: Parity,
    pub two_stop_bits: bool,
}

/// An open channel. Dropping it returns the pins to the UART if that was changed.
pub trait FtdiPort: Send {
    /// The chip's serial number, empty if it has none.
    fn serial(&self) -> String;
    /// `outputs`: a mask of the pins that drive, in the bit modes.
    fn set_mode(&mut self, mode: BitMode, outputs: u8) -> Result<()>;
    /// The levels on the eight pins, outside the MPSSE.
    fn pins(&mut self) -> Result<u8>;
    fn set_line(&mut self, line: Line) -> Result<()>;
    /// Discard what is waiting in both directions.
    fn purge(&mut self) -> Result<()>;
    fn write(&mut self, bytes: &[u8]) -> Result<()>;
    /// Up to `count` bytes; fewer if no more came within `patience`.
    fn read(&mut self, count: usize, patience: Duration) -> Result<Vec<u8>>;
}

/// Open channel `A` to `D` of the FT4232H with `serial`, or of the only one plugged in.
pub fn open(channel: char, serial: Option<&str>) -> Result<Box<dyn FtdiPort>> {
    platform::open(channel, serial)
}

#[cfg(not(windows))]
mod platform {
    use super::*;
    use hwmcp_core::Error;

    pub fn open(_: char, _: Option<&str>) -> Result<Box<dyn FtdiPort>> {
        Err(Error::Unsupported(
            "ft4232h:// works on Windows only so far; for a UART use serial:// with the channel's port"
                .into(),
        ))
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::{c_char, c_void, CStr};
    use std::sync::OnceLock;

    use hwmcp_core::Error;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    use super::*;

    type Handle = *mut c_void;
    type Status = u32;
    type DetailFn = unsafe extern "system" fn(
        u32,
        *mut u32,
        *mut u32,
        *mut u32,
        *mut u32,
        *mut c_char,
        *mut c_char,
        *mut Handle,
    ) -> Status;
    const TYPE_4232H: u32 = 7;
    const FLAG_OPEN: u32 = 1;

    /// The D2XX functions used here, as `ftd2xx.h` declares them.
    struct D2xx {
        create_list: unsafe extern "system" fn(*mut u32) -> Status,
        detail: DetailFn,
        open: unsafe extern "system" fn(i32, *mut Handle) -> Status,
        close: unsafe extern "system" fn(Handle) -> Status,
        read: unsafe extern "system" fn(Handle, *mut c_void, u32, *mut u32) -> Status,
        write: unsafe extern "system" fn(Handle, *const c_void, u32, *mut u32) -> Status,
        set_bit_mode: unsafe extern "system" fn(Handle, u8, u8) -> Status,
        get_bit_mode: unsafe extern "system" fn(Handle, *mut u8) -> Status,
        set_baud: unsafe extern "system" fn(Handle, u32) -> Status,
        set_data: unsafe extern "system" fn(Handle, u8, u8, u8) -> Status,
        set_flow: unsafe extern "system" fn(Handle, u16, u8, u8) -> Status,
        set_timeouts: unsafe extern "system" fn(Handle, u32, u32) -> Status,
        set_latency: unsafe extern "system" fn(Handle, u8) -> Status,
        purge: unsafe extern "system" fn(Handle, u32) -> Status,
    }

    fn library() -> Result<&'static D2xx> {
        static LIBRARY: OnceLock<std::result::Result<D2xx, String>> = OnceLock::new();
        LIBRARY
            .get_or_init(load)
            .as_ref()
            .map_err(|why| Error::Transport(why.clone()))
    }

    fn load() -> std::result::Result<D2xx, String> {
        let name: Vec<u16> = "ftd2xx.dll\0".encode_utf16().collect();
        // SAFETY: `name` ends in NUL; only the system directory is searched.
        let module =
            unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return Err("ftd2xx.dll is not installed; it comes with FTDI's driver for the chip".into());
        }
        macro_rules! function {
            ($name:literal as $kind:ty) => {{
                // SAFETY: the name ends in NUL and the library is never unloaded.
                let found = unsafe { GetProcAddress(module, concat!($name, "\0").as_ptr()) }
                    .ok_or(concat!("ftd2xx.dll has no ", $name))?;
                // SAFETY: `$kind` is the function's declaration in ftd2xx.h.
                unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $kind>(found) }
            }};
        }
        Ok(D2xx {
            create_list: function!(
                "FT_CreateDeviceInfoList" as unsafe extern "system" fn(*mut u32) -> Status
            ),
            detail: function!("FT_GetDeviceInfoDetail" as DetailFn),
            open: function!("FT_Open" as unsafe extern "system" fn(i32, *mut Handle) -> Status),
            close: function!("FT_Close" as unsafe extern "system" fn(Handle) -> Status),
            read: function!(
                "FT_Read" as unsafe extern "system" fn(Handle, *mut c_void, u32, *mut u32) -> Status
            ),
            write: function!(
                "FT_Write" as unsafe extern "system" fn(Handle, *const c_void, u32, *mut u32) -> Status
            ),
            set_bit_mode: function!("FT_SetBitMode" as unsafe extern "system" fn(Handle, u8, u8) -> Status),
            get_bit_mode: function!("FT_GetBitMode" as unsafe extern "system" fn(Handle, *mut u8) -> Status),
            set_baud: function!("FT_SetBaudRate" as unsafe extern "system" fn(Handle, u32) -> Status),
            set_data: function!(
                "FT_SetDataCharacteristics" as unsafe extern "system" fn(Handle, u8, u8, u8) -> Status
            ),
            set_flow: function!(
                "FT_SetFlowControl" as unsafe extern "system" fn(Handle, u16, u8, u8) -> Status
            ),
            set_timeouts: function!(
                "FT_SetTimeouts" as unsafe extern "system" fn(Handle, u32, u32) -> Status
            ),
            set_latency: function!("FT_SetLatencyTimer" as unsafe extern "system" fn(Handle, u8) -> Status),
            purge: function!("FT_Purge" as unsafe extern "system" fn(Handle, u32) -> Status),
        })
    }

    fn check(what: &str, status: Status) -> Result<()> {
        let why = match status {
            0 => return Ok(()),
            1 => "invalid handle",
            2 => "device not found",
            3 => "the channel is in use; close the program that holds its COM port",
            4 => "input or output error; is it still plugged in?",
            _ => "failed",
        };
        Err(Error::Transport(format!(
            "FT4232H {what}: {why} (D2XX status {status})"
        )))
    }

    struct Channel {
        d2xx: &'static D2xx,
        handle: Handle,
        serial: String,
        changed: bool,
    }

    // SAFETY: a D2XX handle may be used from any thread; `Channel` is used by one at a time.
    unsafe impl Send for Channel {}

    /// A channel's own letter: the last one of its description, "Quad RS232-HS A".
    pub(super) fn letter(description: &str) -> Option<char> {
        let (_, last) = description.rsplit_once(' ')?;
        let mut chars = last.chars();
        chars
            .next()
            .filter(|c| ('A'..='D').contains(c) && chars.next().is_none())
    }

    pub fn open(channel: char, serial: Option<&str>) -> Result<Box<dyn FtdiPort>> {
        let d2xx = library()?;
        let mut count = 0;
        // SAFETY: `count` is written.
        check("listing", unsafe { (d2xx.create_list)(&mut count) })?;
        let (mut found, mut busy) = (Vec::new(), 0);
        for index in 0..count {
            let (mut flags, mut kind, mut id, mut location) = (0, 0, 0, 0);
            let mut sn = [0 as c_char; 16];
            let mut text = [0 as c_char; 64];
            let mut handle = std::ptr::null_mut();
            // SAFETY: every pointer is to a live value; D2XX fills at most 16 and 64 characters.
            let status = unsafe {
                (d2xx.detail)(
                    index,
                    &mut flags,
                    &mut kind,
                    &mut id,
                    &mut location,
                    sn.as_mut_ptr(),
                    text.as_mut_ptr(),
                    &mut handle,
                )
            };
            if status != 0 {
                continue;
            }
            if flags & FLAG_OPEN != 0 {
                // Nothing else is told about a channel somebody has open.
                busy += 1;
                continue;
            }
            (sn[15], text[63]) = (0, 0);
            // SAFETY: both arrays end in NUL.
            let (sn, text) = unsafe { (CStr::from_ptr(sn.as_ptr()), CStr::from_ptr(text.as_ptr())) };
            let (sn, text) = (sn.to_string_lossy(), text.to_string_lossy());
            if kind != TYPE_4232H || letter(&text) != Some(channel) {
                continue;
            }
            // D2XX adds the channel's letter to the chip's serial number.
            let sn = sn.strip_suffix(channel).unwrap_or(&sn).to_string();
            if serial.is_none_or(|s| s.eq_ignore_ascii_case(&sn)) {
                found.push((index, sn));
            }
        }
        let (index, serial) = match found.as_slice() {
            [one] => one.clone(),
            [] => {
                let used = if busy > 0 {
                    format!("; {busy} FTDI channel(s) are in use, maybe through their COM port")
                } else {
                    String::new()
                };
                return Err(Error::Transport(format!(
                    "no free FT4232H channel {channel} was found{used}"
                )));
            }
            several => {
                let serials: Vec<&str> = several.iter().map(|(_, s)| s.as_str()).collect();
                return Err(Error::Transport(format!(
                    "{} FT4232H are plugged in; pick one with ?serial=: {}",
                    several.len(),
                    serials.join(", ")
                )));
            }
        };
        let mut handle = std::ptr::null_mut();
        // SAFETY: `handle` is written on success.
        check("open", unsafe { (d2xx.open)(index as i32, &mut handle) })?;
        let port = Channel {
            d2xx,
            handle,
            serial,
            changed: false,
        };
        // Hand over what came in after 2 ms instead of 16.
        // SAFETY: `handle` is open.
        check("latency", unsafe { (d2xx.set_latency)(handle, 2) })?;
        Ok(Box::new(port))
    }

    impl Drop for Channel {
        fn drop(&mut self) {
            // SAFETY: `handle` is open until here.
            unsafe {
                if self.changed {
                    (self.d2xx.set_bit_mode)(self.handle, 0, BitMode::Uart as u8);
                }
                (self.d2xx.close)(self.handle);
            }
        }
    }

    impl FtdiPort for Channel {
        fn serial(&self) -> String {
            self.serial.clone()
        }

        fn set_mode(&mut self, mode: BitMode, outputs: u8) -> Result<()> {
            self.changed = true;
            // SAFETY: `handle` is open.
            check("mode", unsafe {
                (self.d2xx.set_bit_mode)(self.handle, outputs, mode as u8)
            })
        }

        fn pins(&mut self) -> Result<u8> {
            let mut pins = 0;
            // SAFETY: `handle` is open and `pins` is written.
            check("pins", unsafe {
                (self.d2xx.get_bit_mode)(self.handle, &mut pins)
            })?;
            Ok(pins)
        }

        fn set_line(&mut self, line: Line) -> Result<()> {
            let stop = if line.two_stop_bits { 2 } else { 0 };
            // SAFETY: `handle` is open.
            unsafe {
                check("baud rate", (self.d2xx.set_baud)(self.handle, line.baud))?;
                check(
                    "line settings",
                    (self.d2xx.set_data)(self.handle, line.data_bits, stop, line.parity as u8),
                )?;
                check("flow control", (self.d2xx.set_flow)(self.handle, 0, 0, 0))
            }
        }

        fn purge(&mut self) -> Result<()> {
            // SAFETY: `handle` is open; 1 is receive, 2 transmit.
            check("purge", unsafe { (self.d2xx.purge)(self.handle, 3) })
        }

        fn write(&mut self, bytes: &[u8]) -> Result<()> {
            let mut done = 0;
            // SAFETY: `handle` is open; `bytes` is live and as long as told.
            unsafe {
                check("timeout", (self.d2xx.set_timeouts)(self.handle, 1000, 3000))?;
                check(
                    "write",
                    (self.d2xx.write)(self.handle, bytes.as_ptr().cast(), bytes.len() as u32, &mut done),
                )?;
            }
            if done as usize == bytes.len() {
                Ok(())
            } else {
                Err(Error::Transport(format!(
                    "the FT4232H took {done} of {} bytes",
                    bytes.len()
                )))
            }
        }

        fn read(&mut self, count: usize, patience: Duration) -> Result<Vec<u8>> {
            let mut bytes = vec![0u8; count];
            let mut done = 0;
            // 0 would mean to wait for ever.
            let ms = patience.as_millis().clamp(1, 60_000) as u32;
            // SAFETY: `handle` is open; `bytes` is live and as long as told.
            unsafe {
                check("timeout", (self.d2xx.set_timeouts)(self.handle, ms, 3000))?;
                check(
                    "read",
                    (self.d2xx.read)(self.handle, bytes.as_mut_ptr().cast(), count as u32, &mut done),
                )?;
            }
            bytes.truncate(done as usize);
            Ok(bytes)
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn a_channel_is_known_by_the_end_of_its_description() {
        use super::platform::letter;
        assert_eq!(letter("Quad RS232-HS A"), Some('A'));
        assert_eq!(letter("My board D"), Some('D'));
        assert_eq!(letter("Quad RS232-HS"), None);
        assert_eq!(letter("Quad RS232-HS E"), None);
    }
}
