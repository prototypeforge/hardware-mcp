//! InfiRay P2 Pro thermal camera: the temperatures in its USB video.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{DeviceAddress, Transport};
use serde_json::{json, Map, Value};

use crate::{parse, Adapter, Checked, OnDisconnect, Target, UsbDevice};

pub mod facade;
pub mod hardware;
pub mod picture;
pub mod sim;
pub mod thermal;
#[cfg(windows)]
mod windows;

pub const VENDOR: u16 = 0x0BDA;
pub const PRODUCT: u16 = 0x5830;

pub struct InfirayP2Pro;
pub static ADAPTER: InfirayP2Pro = InfirayP2Pro;

#[async_trait]
impl Adapter for InfirayP2Pro {
    fn name(&self) -> &'static str {
        "InfiRay P2 Pro"
    }

    fn scheme(&self) -> &'static str {
        "infiray-p2pro"
    }

    fn address_help(&self) -> &'static str {
        "`infiray-p2pro://` for an InfiRay P2 Pro thermal camera (`infiray-p2pro://<usb-serial>` to pick one of several); connecting leaves its video off."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::usb_serial(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        facade::Command::parse(message)
            .map(|_| ())
            .map_err(|_| "is not in the InfiRay P2 Pro facade dialect".into())
    }

    /// The video goes off, so that other programs can use the camera.
    fn on_disconnect(&self) -> OnDisconnect {
        OnDisconnect::Try
    }

    fn usb(&self) -> &'static [UsbDevice] {
        &[UsbDevice {
            vendor: VENDOR,
            product: PRODUCT,
            what: "InfiRay P2 Pro thermal camera, or one that shares its USB ids",
            by_serial: true,
        }]
    }

    #[cfg(windows)]
    async fn open(&self, address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let serial = crate::given(&address.rest).map(String::from);
        let open = move || {
            let camera = windows::WindowsCamera::open(serial.as_deref())?;
            Ok(Box::new(camera) as Box<dyn hardware::Hardware>)
        };
        Ok(Box::new(facade::Facade::connect(open, facade::REAL).await?))
    }

    #[cfg(not(windows))]
    async fn open(&self, _address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        Err(hwmcp_core::Error::Unsupported(
            "the InfiRay P2 Pro is supported on Windows only so far; sim://infiray-p2pro works everywhere"
                .into(),
        ))
    }

    fn models(&self) -> &'static [&'static str] {
        &["infiray-p2pro"]
    }

    async fn simulate(&self, _model: &str, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let open = || Ok(Box::new(sim::Simulated::default()) as Box<dyn hardware::Hardware>);
        Ok(Box::new(facade::Facade::connect(open, facade::SIMULATED).await?))
    }

    fn rehearse(&self, _model: &str, _command: &str, args: &mut Map<String, Value>) -> bool {
        // The upper end of the colours has to be above the lower one.
        if let Some(high) = args.get_mut("high") {
            *high = json!(100);
        }
        true
    }
}
