//! A serial port read with blocking calls, for short request/response protocols on Windows.
//!
//! The asynchronous port rounds every wait up to the 15.6 ms system timer tick
//! there. A blocking read returns as soon as bytes arrive.

use std::io::{self, Read, Write};
use std::time::Duration;

use hwmcp_core::{Error, Result};
use tokio_serial::{ClearBuffer, SerialPort};

/// How long bytes meant for the port's previous user may still arrive after opening.
const SETTLE: Duration = Duration::from_millis(20);

/// Blocking calls: use it from `tokio::task::spawn_blocking`.
pub trait BlockingPort: Read + Write + Send {
    /// Bytes received and not read yet.
    fn queued(&mut self) -> io::Result<usize>;
    /// Longest wait of one read or write. An expired read fails with `TimedOut`.
    fn set_patience(&mut self, patience: Duration) -> io::Result<()>;
}

struct Serial(Box<dyn SerialPort>);

impl Read for Serial {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Write for Serial {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl BlockingPort for Serial {
    fn queued(&mut self) -> io::Result<usize> {
        Ok(self.0.bytes_to_read()? as usize)
    }
    fn set_patience(&mut self, patience: Duration) -> io::Result<()> {
        // Zero would mean "do not wait" or "wait forever", depending on the platform.
        Ok(self.0.set_timeout(patience.max(Duration::from_millis(1)))?)
    }
}

/// Open a serial port at `baud`, 8N1, no flow control, and discard what its
/// previous user left unread. Blocks for a few tens of milliseconds.
pub fn open_blocking_serial(path: &str, baud: u32) -> Result<Box<dyn BlockingPort>> {
    let failed = |e| Error::Transport(format!("cannot open serial port {path}: {e}"));
    let port = tokio_serial::new(path, baud).open().map_err(failed)?;
    std::thread::sleep(SETTLE);
    port.clear(ClearBuffer::Input).map_err(failed)?;
    Ok(Box::new(Serial(port)))
}
