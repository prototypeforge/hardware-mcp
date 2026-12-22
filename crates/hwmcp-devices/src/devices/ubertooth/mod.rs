//! Ubertooth One, on USB. Receive only: nothing here can make it transmit.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{DeviceAddress, Transport};

use crate::{given, parse, Adapter, Checked, Target, UsbDevice};

pub mod facade;
pub mod sim;

pub struct Ubertooth;
pub static ADAPTER: Ubertooth = Ubertooth;

const fn usb(product: u16, what: &'static str) -> UsbDevice {
    UsbDevice {
        vendor: 0x1d50,
        product,
        what,
        by_serial: true,
    }
}

#[async_trait]
impl Adapter for Ubertooth {
    fn name(&self) -> &'static str {
        "Ubertooth"
    }

    fn scheme(&self) -> &'static str {
        "ubertooth"
    }

    fn address_help(&self) -> &'static str {
        "`ubertooth://` for an Ubertooth One on USB (`ubertooth://<usb-serial>` to pick one of several)."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::usb_serial(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        match facade::Command::parse(message)? {
            Some(_) => Ok(()),
            None => Err("is not in the Ubertooth adapter's dialect".into()),
        }
    }

    fn raw(&self) -> bool {
        true
    }

    fn usb(&self) -> &'static [UsbDevice] {
        const KNOWN: &[UsbDevice] = &[usb(0x6002, "Ubertooth One"), usb(0x6000, "Ubertooth Zero")];
        KNOWN
    }

    async fn open(&self, address: &DeviceAddress, timeout: Duration) -> Result<Box<dyn Transport>> {
        let id = facade::usb_id(given(&address.rest).map(String::from));
        let usb = Box::new(hwmcp_transport::usb::open_vendor(&id, "Ubertooth").await?);
        Ok(Box::new(facade::UbertoothFacade::connect(usb, timeout).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["ubertooth"]
    }

    async fn simulate(&self, _model: &str, timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(
            facade::UbertoothFacade::connect(sim::connect(), timeout).await?,
        ))
    }
}
