//! Fichero D11s label printer, on the serial port its Bluetooth pairing gives.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{open_serial, DeviceAddress, Transport, DEFAULT_USB_BAUD};

use crate::{parse, Adapter, Checked, Target};

pub mod facade;
pub mod sim;

pub struct Fichero;
pub static ADAPTER: Fichero = Fichero;

#[async_trait]
impl Adapter for Fichero {
    fn name(&self) -> &'static str {
        "Fichero D11s"
    }

    fn scheme(&self) -> &'static str {
        "fichero"
    }

    fn address_help(&self) -> &'static str {
        "`fichero://COM7` or `fichero:///dev/rfcomm0` for a Fichero D11s label printer, on the serial port that pairing it over Bluetooth gives."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::serial_port(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the Fichero facade dialect".into())
        }
    }

    async fn open(&self, address: &DeviceAddress, timeout: Duration) -> Result<Box<dyn Transport>> {
        // A Bluetooth serial port has no baud rate; the number is ignored.
        let stream = Box::new(open_serial(&address.rest, DEFAULT_USB_BAUD)?);
        Ok(Box::new(facade::Facade::connect(stream, timeout).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["d11s"]
    }

    async fn simulate(&self, _model: &str, timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(facade::Facade::connect(sim::connect(), timeout).await?))
    }
}
