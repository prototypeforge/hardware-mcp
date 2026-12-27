//! DYMO LabelManager tape printers (D1 tape), on USB.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{DeviceAddress, Transport};

use crate::{given, parse, Adapter, Checked, Target, UsbDevice};

pub mod facade;
pub mod sim;

pub struct Dymo;
pub static ADAPTER: Dymo = Dymo;

#[async_trait]
impl Adapter for Dymo {
    fn name(&self) -> &'static str {
        "DYMO LabelManager"
    }

    fn scheme(&self) -> &'static str {
        "dymo"
    }

    fn address_help(&self) -> &'static str {
        "`dymo://` for a DYMO LabelManager 280 or LabelManager PnP label printer on USB."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::usb_serial(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the DYMO LabelManager facade dialect".into())
        }
    }

    fn usb(&self) -> &'static [UsbDevice] {
        const KNOWN: &[UsbDevice] = &[
            UsbDevice {
                vendor: facade::VENDOR,
                product: 0x1006,
                what: "DYMO LabelManager 280 label printer",
                by_serial: false,
            },
            UsbDevice {
                vendor: facade::VENDOR,
                product: 0x1002,
                what: "DYMO LabelManager PnP label printer",
                by_serial: false,
            },
        ];
        KNOWN
    }

    async fn open(&self, address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let serial = given(&address.rest).map(String::from);
        for (product, model) in facade::MODELS {
            let id = facade::usb_id(product, serial.clone());
            match hwmcp_transport::usb::open_vendor(&id, "DYMO LabelManager").await {
                Ok(usb) => return Ok(Box::new(facade::Facade::connect(Box::new(usb), model).await?)),
                Err(Error::NotFound(_)) => {}
                Err(other) => return Err(other),
            }
        }
        Err(Error::NotFound(
            "DYMO LabelManager 280 or PnP on USB. Is it plugged in and switched on? Some of them \
             first show up as a USB drive (0922:1005 or 0922:1001): on Linux, `usb_modeswitch` \
             turns that into the printer"
                .into(),
        ))
    }

    fn models(&self) -> &'static [&'static str] {
        &["lm280"]
    }

    async fn simulate(&self, _model: &str, _timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(
            facade::Facade::connect(sim::connect(), facade::MODELS[0].1).await?,
        ))
    }
}
