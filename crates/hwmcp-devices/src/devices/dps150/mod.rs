//! FNIRSI DPS-150 power supply, on its USB serial port.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{open_serial, DeviceAddress, Transport, DEFAULT_USB_BAUD};

use crate::{parse, Adapter, Checked, OnDisconnect, Suggestion, Target};

pub mod facade;
pub mod sim;

pub struct Dps150;
pub static ADAPTER: Dps150 = Dps150;

#[async_trait]
impl Adapter for Dps150 {
    fn name(&self) -> &'static str {
        "FNIRSI DPS-150"
    }

    fn scheme(&self) -> &'static str {
        "dps150"
    }

    fn address_help(&self) -> &'static str {
        "`dps150://COM12` or `dps150:///dev/ttyACM0` for a FNIRSI DPS-150 power supply."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::serial_port(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the DPS-150 facade dialect".into())
        }
    }

    /// Closing its session hands the front panel back; the output stays as it is.
    fn on_disconnect(&self) -> OnDisconnect {
        OnDisconnect::Try
    }

    fn serial_port(&self, vendor: u16, product: u16, port: &str) -> Option<Suggestion> {
        ((vendor, product) == (0x2e3c, 0x5740)).then(|| Suggestion {
            address: format!("dps150://{port}"),
            note: "probably a FNIRSI DPS-150 power supply: 2e3c:5740 is a generic id of its \
                   microcontroller, so another device may answer here"
                .into(),
        })
    }

    async fn open(&self, address: &DeviceAddress, timeout: Duration) -> Result<Box<dyn Transport>> {
        let stream = Box::new(open_serial(&address.rest, DEFAULT_USB_BAUD)?);
        Ok(Box::new(facade::Facade::connect(stream, timeout).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["dps150"]
    }

    async fn simulate(&self, _model: &str, timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(facade::Facade::connect(sim::connect(), timeout).await?))
    }
}
