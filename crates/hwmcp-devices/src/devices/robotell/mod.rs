//! Robotell USB-CAN adapter, on its USB serial port.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{open_serial, serial_with_baud, DeviceAddress, Transport, DEFAULT_USB_BAUD};

use crate::{parse, Adapter, Checked, OnDisconnect, Target};

pub mod facade;
pub mod sim;

pub struct Robotell;
pub static ADAPTER: Robotell = Robotell;

#[async_trait]
impl Adapter for Robotell {
    fn name(&self) -> &'static str {
        "Robotell USB-CAN"
    }

    fn scheme(&self) -> &'static str {
        "robotell"
    }

    fn address_help(&self) -> &'static str {
        "`robotell://COM20` or `robotell:///dev/ttyUSB0` for a Robotell USB-CAN adapter."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::serial_port_with_baud(rest, DEFAULT_USB_BAUD)
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the Robotell USB-CAN facade dialect".into())
        }
    }

    /// The task that receives frames lets go of the port.
    fn on_disconnect(&self) -> OnDisconnect {
        OnDisconnect::Try
    }

    async fn open(&self, address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let (path, baud) =
            serial_with_baud(&address.rest, DEFAULT_USB_BAUD).map_err(hwmcp_core::Error::InvalidAddress)?;
        let stream = Box::new(open_serial(&path, baud)?);
        Ok(Box::new(facade::Facade::connect(stream).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["robotell"]
    }

    async fn simulate(&self, _model: &str, _timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(facade::Facade::connect(sim::connect()).await?))
    }
}
