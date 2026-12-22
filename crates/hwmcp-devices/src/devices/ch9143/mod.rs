//! WCH CH9143 bridge between USB, a UART and Bluetooth Low Energy, on its USB serial port.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{open_serial, serial_with_baud, DeviceAddress, Transport, DEFAULT_USB_BAUD};

use crate::{parse, Adapter, Checked, Suggestion, Target};

pub mod facade;
pub mod sim;

pub struct Ch9143;
pub static ADAPTER: Ch9143 = Ch9143;

#[async_trait]
impl Adapter for Ch9143 {
    fn name(&self) -> &'static str {
        "WCH CH9143"
    }

    fn scheme(&self) -> &'static str {
        "ch9143"
    }

    fn address_help(&self) -> &'static str {
        "`ch9143://COM21` or `ch9143:///dev/ttyACM0?baud=9600` for a WCH CH9143 USB, UART and BLE bridge."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::serial_port_with_baud(rest, DEFAULT_USB_BAUD)
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the CH9143 facade dialect".into())
        }
    }

    fn serial_port(&self, vendor: u16, product: u16, port: &str) -> Option<Suggestion> {
        ((vendor, product) == (0x1a86, 0x55d6)).then(|| Suggestion {
            address: format!("ch9143://{port}"),
            note: "a WCH CH9143 USB, UART and BLE bridge; what is behind its UART can also be reached \
                   directly, with serial:// or shell:// and this port"
                .into(),
        })
    }

    async fn open(&self, address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let (path, baud) =
            serial_with_baud(&address.rest, DEFAULT_USB_BAUD).map_err(hwmcp_core::Error::InvalidAddress)?;
        let stream = Box::new(open_serial(&path, baud)?);
        Ok(Box::new(facade::Facade::new(stream)))
    }

    fn models(&self) -> &'static [&'static str] {
        &["ch9143"]
    }

    async fn simulate(&self, _model: &str, _timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(facade::Facade::new(sim::connect(sim::Switch::AsNeeded))))
    }
}
