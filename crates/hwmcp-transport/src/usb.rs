//! Real USB access for USBTMC, via `nusb` (pure Rust, no libusb).
//!
//! Status: used with one instrument so far, a Rigol DHO914, on Linux. The framing
//! above it ([`crate::usbtmc`]) is covered by tests against a simulated device.
//!
//! On Linux the user needs permission to open the device node; without a udev
//! rule for the instrument that usually means "permission denied".

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use nusb::descriptors::TransferType;
use nusb::transfer::{Buffer, Bulk, ControlIn, ControlOut, ControlType, Direction, In, Out, Recipient};
use nusb::{Endpoint, Interface};

use crate::usbtmc::{BulkPipe, UsbtmcTransport, INTERFACE_CLASS, INTERFACE_SUBCLASS};

/// Size of one IN read. A multiple of every bulk packet size (64, 512, 1024).
const READ_SIZE: usize = 64 * 1024;

/// How long one step of clearing a USBTMC device may take, and how many times it is asked
/// whether it is done.
const CLEAR_STEP: Duration = Duration::from_millis(500);
const CLEAR_CHECKS: usize = 20;

pub struct NusbPipe {
    out: Endpoint<Bulk, Out>,
    input: Endpoint<Bulk, In>,
    // Also keeps the interface claimed for as long as the endpoints are in use.
    interface: Interface,
}

impl NusbPipe {
    /// A USBTMC request to the interface; the first byte of the answer is its status.
    async fn class_request(&self, request: u8, length: u16) -> Result<Vec<u8>> {
        let setup = ControlIn {
            control_type: ControlType::Class,
            recipient: Recipient::Interface,
            request,
            value: 0,
            index: u16::from(self.interface.interface_number()),
            length,
        };
        self.interface
            .control_in(setup, CLEAR_STEP)
            .await
            .map_err(control_error)
    }
}

fn usb_error(what: &str, e: impl std::fmt::Display) -> Error {
    Error::Transport(format!("USB {what} failed: {e}"))
}

/// Open the USBTMC interface of the device with the given ids.
pub async fn open(vendor: u16, product: u16, serial: Option<&str>) -> Result<UsbtmcTransport<NusbPipe>> {
    let name = format!("{vendor:04x}:{product:04x}");
    let info = nusb::list_devices()
        .await
        .map_err(|e| usb_error("enumeration", e))?
        .find(|d| {
            d.vendor_id() == vendor
                && d.product_id() == product
                && serial.is_none_or(|s| d.serial_number() == Some(s))
        })
        .ok_or_else(|| Error::NotFound(format!("USB device {name} (is it plugged in and powered on?)")))?;

    let device = info.open().await.map_err(|e| {
        Error::Transport(format!(
            "cannot open USB device {name}: {e}. On Linux this usually needs a udev rule granting access"
        ))
    })?;
    let config = device
        .active_configuration()
        .map_err(|e| usb_error("configuration", e))?;
    let (number, out, input) = config
        .interface_alt_settings()
        .filter(|i| i.class() == INTERFACE_CLASS && i.subclass() == INTERFACE_SUBCLASS)
        .find_map(|i| {
            let bulk = |direction| {
                i.endpoints()
                    .find(|e| e.transfer_type() == TransferType::Bulk && e.direction() == direction)
                    .map(|e| e.address())
            };
            Some((i.interface_number(), bulk(Direction::Out)?, bulk(Direction::In)?))
        })
        .ok_or_else(|| Error::Unsupported(format!("USB device {name} has no USBTMC interface")))?;

    // The Linux usbtmc kernel driver may hold the interface; take it over.
    let interface = device
        .detach_and_claim_interface(number)
        .await
        .map_err(|e| usb_error("interface claim", e))?;
    let pipe = NusbPipe {
        out: interface
            .endpoint::<Bulk, Out>(out)
            .map_err(|e| usb_error("endpoint", e))?,
        input: interface
            .endpoint::<Bulk, In>(input)
            .map_err(|e| usb_error("endpoint", e))?,
        interface,
    };
    Ok(UsbtmcTransport::new(pipe))
}

#[async_trait]
impl BulkPipe for NusbPipe {
    async fn write(&mut self, data: &[u8], timeout: Duration) -> Result<()> {
        self.out.submit(Buffer::from(data.to_vec()));
        match tokio::time::timeout(timeout, self.out.next_complete()).await {
            Ok(done) => done.status.map_err(|e| usb_error("write", e)),
            Err(_) => {
                self.out.cancel_all();
                let _ = self.out.next_complete().await;
                Err(Error::Timeout(timeout.as_millis() as u64))
            }
        }
    }

    async fn read(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let buffer = self.input.allocate(READ_SIZE);
        self.input.submit(buffer);
        match tokio::time::timeout(timeout, self.input.next_complete()).await {
            Ok(done) => {
                done.status.map_err(|e| usb_error("read", e))?;
                Ok(done.buffer.to_vec())
            }
            Err(_) => {
                self.input.cancel_all();
                let _ = self.input.next_complete().await;
                Err(Error::Timeout(timeout.as_millis() as u64))
            }
        }
    }

    async fn clear(&mut self) -> Result<()> {
        const INITIATE_CLEAR: u8 = 5;
        const CHECK_CLEAR_STATUS: u8 = 6;
        const SUCCESS: u8 = 1;
        const PENDING: u8 = 2;
        let refused = || Error::Protocol("USBTMC: the instrument refused to clear".into());

        if self.class_request(INITIATE_CLEAR, 1).await?.first() != Some(&SUCCESS) {
            return Err(refused());
        }
        for _ in 0..CLEAR_CHECKS {
            let answer = self.class_request(CHECK_CLEAR_STATUS, 2).await?;
            match answer.first() {
                Some(&SUCCESS) => {
                    // The device halts its OUT endpoint while it clears.
                    return self.out.clear_halt().await.map_err(|e| usb_error("clearing", e));
                }
                // Bit 0: data is waiting and has to be read before it can finish.
                Some(&PENDING) if answer.get(1).is_some_and(|flags| flags & 1 != 0) => {
                    let _ = self.read(CLEAR_STEP).await;
                }
                Some(&PENDING) => tokio::time::sleep(Duration::from_millis(50)).await,
                _ => return Err(refused()),
            }
        }
        Err(Error::Timeout(CLEAR_STEP.as_millis() as u64))
    }
}

/// A device driven with vendor control requests and one bulk IN endpoint.
pub struct NusbVendor {
    interface: Interface,
    input: Endpoint<Bulk, In>,
    output: Option<Endpoint<Bulk, Out>>,
    release: u16,
    packet: usize,
}

/// Open a vendor-specific device. See [`crate::vendor_usb`].
pub async fn open_vendor(id: &crate::VendorUsbId, what: &str) -> Result<NusbVendor> {
    let wanted = id.serial.as_deref();
    let info = nusb::list_devices()
        .await
        .map_err(|e| usb_error("enumeration", e))?
        .find(|d| {
            id.ids.contains(&(d.vendor_id(), d.product_id()))
                && wanted.is_none_or(|s| {
                    d.serial_number()
                        .is_some_and(|found| found.eq_ignore_ascii_case(s))
                })
        })
        .ok_or_else(|| {
            Error::NotFound(match wanted {
                Some(serial) => format!("{what} with USB serial number {serial} (is it plugged in?)"),
                None => format!("{what} on USB (is it plugged in?)"),
            })
        })?;
    let release = info.device_version();
    let device = info.open().await.map_err(|e| {
        Error::Transport(format!(
            "cannot open the {what}: {e}. On Linux this usually needs a udev rule granting access; \
             on Windows the device needs the WinUSB driver"
        ))
    })?;
    let interface = device
        .detach_and_claim_interface(id.interface)
        .await
        .map_err(|e| usb_error("interface claim", e))?;
    if id.alternate != 0 {
        interface
            .set_alt_setting(id.alternate)
            .await
            .map_err(|e| usb_error("interface setting", e))?;
    }
    let input = interface
        .endpoint::<Bulk, In>(id.bulk_in)
        .map_err(|e| usb_error("endpoint", e))?;
    let output = match id.bulk_out {
        Some(address) => Some(
            interface
                .endpoint::<Bulk, Out>(address)
                .map_err(|e| usb_error("endpoint", e))?,
        ),
        None => None,
    };
    Ok(NusbVendor {
        interface,
        input,
        output,
        release,
        packet: id.packet,
    })
}

fn control_error(e: nusb::transfer::TransferError) -> Error {
    match e {
        nusb::transfer::TransferError::Stall => Error::Protocol("the device refused the request".into()),
        nusb::transfer::TransferError::Cancelled => Error::Timeout(0),
        other => usb_error("control request", other),
    }
}

#[async_trait]
impl crate::VendorUsb for NusbVendor {
    async fn control_in(
        &mut self,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let setup = ControlIn {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request,
            value,
            index,
            length,
        };
        self.interface
            .control_in(setup, timeout)
            .await
            .map_err(|e| match control_error(e) {
                Error::Timeout(_) => Error::Timeout(timeout.as_millis() as u64),
                other => other,
            })
    }

    async fn control_out(&mut self, request: u8, value: u16, index: u16, timeout: Duration) -> Result<()> {
        self.control_write(request, value, index, &[], timeout).await
    }

    async fn control_write(
        &mut self,
        request: u8,
        value: u16,
        index: u16,
        data: &[u8],
        timeout: Duration,
    ) -> Result<()> {
        let setup = ControlOut {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request,
            value,
            index,
            data,
        };
        self.interface
            .control_out(setup, timeout)
            .await
            .map_err(|e| match control_error(e) {
                Error::Timeout(_) => Error::Timeout(timeout.as_millis() as u64),
                other => other,
            })
    }

    async fn bulk_out(&mut self, data: &[u8], timeout: Duration) -> Result<()> {
        let output = self
            .output
            .as_mut()
            .ok_or_else(|| Error::Unsupported("this device has no bulk OUT endpoint".into()))?;
        output.submit(data.to_vec().into());
        match tokio::time::timeout(timeout, output.next_complete()).await {
            Ok(done) => done.status.map_err(|e| usb_error("write", e)),
            Err(_) => {
                output.cancel_all();
                let _ = output.next_complete().await;
                Err(Error::Timeout(timeout.as_millis() as u64))
            }
        }
    }

    async fn bulk_in(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let buffer = self.input.allocate(self.packet);
        self.input.submit(buffer);
        match tokio::time::timeout(timeout, self.input.next_complete()).await {
            Ok(done) => {
                done.status.map_err(|e| usb_error("read", e))?;
                Ok(done.buffer.to_vec())
            }
            Err(_) => {
                self.input.cancel_all();
                let _ = self.input.next_complete().await;
                Err(Error::Timeout(timeout.as_millis() as u64))
            }
        }
    }

    async fn stream_start(&mut self, transfers: usize, size: usize) -> Result<()> {
        for _ in 0..transfers {
            let buffer = self.input.allocate(size);
            self.input.submit(buffer);
        }
        Ok(())
    }

    async fn stream_next(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let done = tokio::time::timeout(timeout, self.input.next_complete())
            .await
            .map_err(|_| Error::Timeout(timeout.as_millis() as u64))?;
        done.status.map_err(|e| usb_error("read", e))?;
        let data = done.buffer.to_vec();
        let mut buffer = done.buffer;
        buffer.clear();
        self.input.submit(buffer);
        Ok(data)
    }

    async fn stream_stop(&mut self) -> Result<()> {
        self.input.cancel_all();
        while self.input.pending() > 0 {
            let _ = self.input.next_complete().await;
        }
        Ok(())
    }

    fn packet_size(&self) -> usize {
        self.input.max_packet_size()
    }

    fn release(&self) -> u16 {
        self.release
    }
}
