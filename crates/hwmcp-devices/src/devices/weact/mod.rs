//! WeAct Studio Power Monitor Mini V1, on its USB serial port.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{open_serial, DeviceAddress, Transport, DEFAULT_USB_BAUD};
use serde_json::{json, Map, Value};

use crate::{parse, Adapter, Checked, Suggestion, Target};

pub mod facade;
pub mod sim;

pub struct Weact;
pub static ADAPTER: Weact = Weact;

#[async_trait]
impl Adapter for Weact {
    fn name(&self) -> &'static str {
        "WeAct Power Monitor"
    }

    fn scheme(&self) -> &'static str {
        "weact"
    }

    fn address_help(&self) -> &'static str {
        "`weact://COM15` or `weact:///dev/ttyACM0` for a WeAct Studio Power Monitor Mini."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::serial_port(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the WeAct Power Monitor facade dialect".into())
        }
    }

    fn serial_port(&self, vendor: u16, product: u16, port: &str) -> Option<Suggestion> {
        ((vendor, product) == (0x1a86, 0xfe0c)).then(|| Suggestion {
            address: format!("weact://{port}"),
            note: "probably a WeAct Studio Power Monitor Mini: 1a86:fe0c is an id of WCH's \
                   microcontrollers, so another device may answer here"
                .into(),
        })
    }

    async fn open(&self, address: &DeviceAddress, timeout: Duration) -> Result<Box<dyn Transport>> {
        let stream = Box::new(open_serial(&address.rest, DEFAULT_USB_BAUD)?);
        Ok(Box::new(facade::Facade::connect(stream, timeout).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["weact"]
    }

    async fn simulate(&self, _model: &str, timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(facade::Facade::connect(sim::connect(), timeout).await?))
    }

    fn rehearse(&self, _model: &str, _command: &str, args: &mut Map<String, Value>) -> bool {
        // The simulated source offers 5 V and up as its steps.
        if let Some(voltage) = args.get_mut("voltage") {
            *voltage = json!("5V");
        }
        true
    }
}
