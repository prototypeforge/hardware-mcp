//! The NanoVNA V2 family, LiteVNA included: a binary register protocol on a serial port.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{open_serial, serial_with_baud, DeviceAddress, Transport, DEFAULT_USB_BAUD};

use crate::{parse, Adapter, Checked, Suggestion, Target};

pub mod facade;
pub mod sim;

pub struct NanovnaV2;
pub static ADAPTER: NanovnaV2 = NanovnaV2;

#[async_trait]
impl Adapter for NanovnaV2 {
    fn name(&self) -> &'static str {
        "NanoVNA V2"
    }

    fn scheme(&self) -> &'static str {
        "nanovna2"
    }

    fn protocol(&self) -> &'static str {
        "nanovna_v2"
    }

    fn address_help(&self) -> &'static str {
        "`nanovna2:///dev/ttyACM0` for a NanoVNA V2 or LiteVNA."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::serial_port_with_baud(rest, DEFAULT_USB_BAUD)
    }

    fn check(&self, message: &str) -> Checked<()> {
        match facade::Command::parse(message)? {
            Some(_) => Ok(()),
            None => Err("is not in the NanoVNA V2 dialect (MODEL?, FW?, REG, REG?, SWEEP?)".into()),
        }
    }

    fn raw(&self) -> bool {
        true
    }

    fn serial_port(&self, vendor: u16, product: u16, port: &str) -> Option<Suggestion> {
        ((vendor, product) == (0x04b4, 0x0008)).then(|| Suggestion {
            address: format!("nanovna2://{port}"),
            note: "probably a NanoVNA V2 or LiteVNA: 04b4:0008 is Cypress's generic USB serial id, \
                   so another device may answer here"
                .into(),
        })
    }

    async fn open(&self, address: &DeviceAddress, timeout: Duration) -> Result<Box<dyn Transport>> {
        let (path, baud) =
            serial_with_baud(&address.rest, DEFAULT_USB_BAUD).map_err(hwmcp_core::Error::InvalidAddress)?;
        let stream = Box::new(open_serial(&path, baud)?);
        Ok(Box::new(facade::V2Facade::connect(stream, timeout).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["vna2"]
    }

    async fn simulate(&self, _model: &str, timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(
            facade::V2Facade::connect(sim::connect(), timeout).await?,
        ))
    }
}
