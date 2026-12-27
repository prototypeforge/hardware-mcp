//! DVB-T sticks with an RTL2832U and an R820T tuner, as receivers, on USB.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{DeviceAddress, Transport};

use crate::{given, parse, Adapter, Checked, OnDisconnect, Target, UsbDevice};

pub mod facade;
pub mod sim;

pub struct Rtlsdr;
pub static ADAPTER: Rtlsdr = Rtlsdr;

#[async_trait]
impl Adapter for Rtlsdr {
    fn name(&self) -> &'static str {
        "RTL-SDR"
    }

    fn scheme(&self) -> &'static str {
        "rtlsdr"
    }

    fn address_help(&self) -> &'static str {
        "`rtlsdr://` for an RTL-SDR receiver on USB (`rtlsdr://<usb-serial>` to pick one of several)."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::usb_serial(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the RTL-SDR facade dialect".into())
        }
    }

    /// The stick is switched off.
    fn on_disconnect(&self) -> OnDisconnect {
        OnDisconnect::Try
    }

    fn usb(&self) -> &'static [UsbDevice] {
        const KNOWN: &[UsbDevice] = &[
            UsbDevice {
                vendor: 0x0bda,
                product: 0x2838,
                what: "RTL2832U receiver (RTL-SDR)",
                by_serial: true,
            },
            UsbDevice {
                vendor: 0x0bda,
                product: 0x2832,
                what: "RTL2832U receiver (RTL-SDR)",
                by_serial: true,
            },
        ];
        KNOWN
    }

    async fn open(&self, address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let id = facade::usb_id(given(&address.rest).map(String::from));
        let usb = Box::new(hwmcp_transport::usb::open_vendor(&id, "RTL-SDR stick").await?);
        Ok(Box::new(facade::Facade::connect(usb).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["rtlsdr"]
    }

    async fn simulate(&self, _model: &str, _timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(facade::Facade::connect(sim::connect()).await?))
    }
}
