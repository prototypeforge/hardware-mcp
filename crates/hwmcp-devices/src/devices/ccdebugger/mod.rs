//! TI CC Debugger, for the 8051 radio chips, on USB.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{DeviceAddress, Transport};

use crate::{given, parse, Adapter, Checked, OnDisconnect, Target, UsbDevice};

pub mod facade;
pub mod sim;

pub struct CcDebugger;
pub static ADAPTER: CcDebugger = CcDebugger;

#[async_trait]
impl Adapter for CcDebugger {
    fn name(&self) -> &'static str {
        "TI CC Debugger"
    }

    fn scheme(&self) -> &'static str {
        "ccdebugger"
    }

    fn protocol(&self) -> &'static str {
        "cc_debugger"
    }

    fn address_help(&self) -> &'static str {
        "`ccdebugger://` for a TI CC Debugger (`ccdebugger://<usb-serial>` to pick one of several)."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::usb_serial(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the CC Debugger facade dialect".into())
        }
    }

    /// The chip on it is reset and runs again.
    fn on_disconnect(&self) -> OnDisconnect {
        OnDisconnect::Try
    }

    fn usb(&self) -> &'static [UsbDevice] {
        const KNOWN: &[UsbDevice] = &[UsbDevice {
            vendor: 0x0451,
            product: 0x16a2,
            what: "TI CC Debugger",
            by_serial: true,
        }];
        KNOWN
    }

    async fn open(&self, address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let id = facade::usb_id(given(&address.rest).map(String::from));
        let usb = Box::new(hwmcp_transport::usb::open_vendor(&id, "CC Debugger").await?);
        Ok(Box::new(facade::Facade::connect(usb).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["ccdebugger"]
    }

    async fn simulate(&self, _model: &str, _timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(facade::Facade::connect(sim::connect()).await?))
    }
}
