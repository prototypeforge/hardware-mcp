//! USB devices that are driven with vendor control requests and one bulk IN
//! endpoint, instead of a standard class such as USBTMC. The trait is all an
//! adapter needs, so the same adapter runs against real hardware and against
//! a simulated device.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};

/// Vendor-specific access to one USB device.
///
/// A request the device refuses (a stalled control transfer) is reported as
/// [`hwmcp_core::Error::Protocol`]; a dead bus as `Transport`; silence as `Timeout`.
#[async_trait]
pub trait VendorUsb: Send {
    /// A vendor request to the device that returns data (`bmRequestType` 0xC0).
    async fn control_in(
        &mut self,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
        timeout: Duration,
    ) -> Result<Vec<u8>>;
    /// A vendor request to the device without data (`bmRequestType` 0x40).
    async fn control_out(&mut self, request: u8, value: u16, index: u16, timeout: Duration) -> Result<()>;
    /// A vendor request to the device that sends data (`bmRequestType` 0x40).
    async fn control_write(
        &mut self,
        _request: u8,
        _value: u16,
        _index: u16,
        _data: &[u8],
        _timeout: Duration,
    ) -> Result<()> {
        Err(Error::Unsupported(
            "this device takes no data with a request".into(),
        ))
    }
    /// Send bytes to the device's bulk OUT endpoint, if it was opened with one.
    async fn bulk_out(&mut self, _data: &[u8], _timeout: Duration) -> Result<()> {
        Err(Error::Unsupported("this device has no bulk OUT endpoint".into()))
    }
    /// One transfer from the device's bulk IN endpoint. May be shorter than a full packet.
    async fn bulk_in(&mut self, timeout: Duration) -> Result<Vec<u8>>;
    /// Start reading the bulk IN endpoint without a pause: `transfers` transfers of `size`
    /// bytes wait for data at any time. For devices that cannot hold their data back.
    async fn stream_start(&mut self, _transfers: usize, _size: usize) -> Result<()> {
        Err(Error::Unsupported("this device has no stream of data".into()))
    }
    /// The next full transfer of the stream. A timeout loses nothing: the transfers go on waiting.
    async fn stream_next(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        Err(Error::Unsupported("this device has no stream of data".into()))
    }
    /// End the stream and drop what is still on its way.
    async fn stream_stop(&mut self) -> Result<()> {
        Ok(())
    }
    /// Largest packet of the bulk IN endpoint: 512 bytes at high speed, 64 at full speed.
    fn packet_size(&self) -> usize {
        64
    }
    /// The device release number from the USB device descriptor (`bcdDevice`).
    fn release(&self) -> u16;
}

/// Which device to open, and where its data comes out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorUsbId {
    /// Accepted (vendor id, product id) pairs.
    pub ids: Vec<(u16, u16)>,
    /// The USB serial number string, compared without regard to case. `None`: the first device found.
    pub serial: Option<String>,
    pub interface: u8,
    /// Which alternate setting of the interface has the endpoints; mostly 0.
    pub alternate: u8,
    pub bulk_in: u8,
    /// Where data goes in, for a device that takes any this way.
    pub bulk_out: Option<u8>,
    /// Size of one bulk read.
    pub packet: usize,
}
