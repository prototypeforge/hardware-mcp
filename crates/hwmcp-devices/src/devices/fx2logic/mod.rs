//! Inexpensive 8-channel logic analyzers with a Cypress FX2LP, on USB.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{DeviceAddress, Transport};
use serde_json::{json, Map, Value};

use crate::{given, parse, Adapter, Checked, Target, UsbDevice};

pub mod facade;
pub mod sim;

pub struct Fx2Logic;
pub static ADAPTER: Fx2Logic = Fx2Logic;

#[async_trait]
impl Adapter for Fx2Logic {
    fn name(&self) -> &'static str {
        "FX2LP logic analyzer"
    }

    fn scheme(&self) -> &'static str {
        "fx2logic"
    }

    fn protocol(&self) -> &'static str {
        "fx2_logic"
    }

    fn address_help(&self) -> &'static str {
        "`fx2logic://` for an inexpensive 8-channel USB logic analyzer (Cypress FX2LP, USB ID 0925:3881)."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::usb_serial(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the FX2 logic analyzer facade dialect".into())
        }
    }

    fn usb(&self) -> &'static [UsbDevice] {
        const KNOWN: &[UsbDevice] = &[UsbDevice {
            vendor: 0x0925,
            product: 0x3881,
            what: "8-channel USB logic analyzer (Cypress FX2LP)",
            by_serial: true,
        }];
        KNOWN
    }

    async fn open(&self, address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let id = facade::usb_id(given(&address.rest).map(String::from));
        let usb = Box::new(hwmcp_transport::usb::open_vendor(&id, "FX2LP logic analyzer").await?);
        Ok(Box::new(facade::Facade::connect(usb).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["fx2logic"]
    }

    async fn simulate(&self, _model: &str, _timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(facade::Facade::connect(sim::connect()).await?))
    }

    fn rehearse(&self, _model: &str, _command: &str, args: &mut Map<String, Value>) -> bool {
        // Its arguments are valid one by one, but not against each other.
        for (name, value) in [
            ("rate", json!(1_000_000)),
            ("seconds", json!(0.02)),
            ("before", json!(0)),
            ("after", json!(0.01)),
            ("wait", json!(0.1)),
            ("min", json!(0)),
            ("max", json!(0.001)),
            ("clock", json!(4)),
            ("scl", json!(3)),
            ("mosi", json!(5)),
            ("miso", json!(6)),
            ("enable", json!(7)),
            ("baud", json!(115_200)),
        ] {
            if let Some(argument) = args.get_mut(name) {
                *argument = value;
            }
        }
        true
    }
}
