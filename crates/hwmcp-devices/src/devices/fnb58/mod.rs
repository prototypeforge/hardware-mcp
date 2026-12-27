//! FNIRSI FNB58 USB tester, on its HID interface.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{DeviceAddress, Transport};

use crate::{given, parse, Adapter, Checked, Suggestion, Target, UsbDevice};

pub mod facade;
pub mod sim;

pub struct Fnb58;
pub static ADAPTER: Fnb58 = Fnb58;

#[async_trait]
impl Adapter for Fnb58 {
    fn name(&self) -> &'static str {
        "FNIRSI FNB58"
    }

    fn scheme(&self) -> &'static str {
        "fnb58"
    }

    fn address_help(&self) -> &'static str {
        "`fnb58://` for a FNIRSI FNB58 USB tester (`fnb58://<usb-serial>` to pick one of several)."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::usb_serial(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the FNB58 facade dialect".into())
        }
    }

    fn usb(&self) -> &'static [UsbDevice] {
        &[UsbDevice {
            vendor: facade::VENDOR,
            product: facade::PRODUCT,
            what: "FNIRSI FNB58 USB tester",
            by_serial: true,
        }]
    }

    fn serial_port(&self, vendor: u16, product: u16, _port: &str) -> Option<Suggestion> {
        ((vendor, product) == (facade::VENDOR, facade::PRODUCT)).then(|| Suggestion {
            address: "fnb58://".into(),
            note: "the serial port of a FNIRSI FNB58 USB tester; its readings come over its HID \
                   interface, at fnb58:// (or fnb58://<serial> among several)"
                .into(),
        })
    }

    async fn open(&self, address: &DeviceAddress, timeout: Duration) -> Result<Box<dyn Transport>> {
        let serial = given(&address.rest);
        let stream = hwmcp_transport::hid::open(facade::VENDOR, facade::PRODUCT, serial, facade::REPORT)?;
        let serial = serial.map(String::from);
        Ok(Box::new(facade::Facade::connect(stream, serial, timeout).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["fnb58"]
    }

    async fn simulate(&self, _model: &str, timeout: Duration) -> Result<Box<dyn Transport>> {
        let serial = Some(sim::SERIAL.to_string());
        Ok(Box::new(
            facade::Facade::connect(sim::connect(), serial, timeout).await?,
        ))
    }
}
