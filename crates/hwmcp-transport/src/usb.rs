//! Real USB access for USBTMC, via `nusb` (pure Rust, no libusb).
//!
//! Status: this glue has not been exercised against hardware yet. The framing
//! above it ([`crate::usbtmc`]) is covered by tests against a simulated device.
//!
//! On Linux the user needs permission to open the device node; without a udev
//! rule for the instrument that usually means "permission denied".

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use nusb::descriptors::TransferType;
use nusb::transfer::{Buffer, Bulk, Direction, In, Out};
use nusb::{Endpoint, Interface};

use crate::usbtmc::{BulkPipe, UsbtmcTransport, INTERFACE_CLASS, INTERFACE_SUBCLASS};

/// Size of one IN read. A multiple of every bulk packet size (64, 512, 1024).
const READ_SIZE: usize = 64 * 1024;

pub struct NusbPipe {
    out: Endpoint<Bulk, Out>,
    input: Endpoint<Bulk, In>,
    // Keeps the interface claimed for as long as the endpoints are in use.
    _interface: Interface,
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
        _interface: interface,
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
}
