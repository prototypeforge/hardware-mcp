//! EMEET PIXY webcam, on its video and HID interfaces.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{DeviceAddress, Transport};

use crate::{parse, Adapter, Checked, OnDisconnect, Target, UsbDevice};

pub mod camera;
pub mod facade;
pub mod hardware;
#[cfg(target_os = "linux")]
mod linux;
pub mod sim;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux::LinuxCamera as RealCamera;
#[cfg(windows)]
use windows::WindowsCamera as RealCamera;

pub const VENDOR: u16 = 0x328F;
pub const PRODUCT: u16 = 0x00C0;

pub struct Pixy;
pub static ADAPTER: Pixy = Pixy;

#[async_trait]
impl Adapter for Pixy {
    fn name(&self) -> &'static str {
        "EMEET PIXY"
    }

    fn scheme(&self) -> &'static str {
        "pixy"
    }

    fn address_help(&self) -> &'static str {
        "`pixy://` for an EMEET PIXY webcam (`pixy://<usb-serial>` to pick one of several); connecting leaves its video off."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::usb_serial(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        facade::Command::parse(message)
            .map(|_| ())
            .map_err(|_| "is not in the PIXY facade dialect".into())
    }

    /// The video goes off, and with it the camera's light.
    fn on_disconnect(&self) -> OnDisconnect {
        OnDisconnect::Try
    }

    fn usb(&self) -> &'static [UsbDevice] {
        &[UsbDevice {
            vendor: VENDOR,
            product: PRODUCT,
            what: "EMEET PIXY webcam",
            by_serial: true,
        }]
    }

    #[cfg(any(windows, target_os = "linux"))]
    async fn open(&self, address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let serial = crate::given(&address.rest).map(String::from);
        let open = move || {
            let camera = RealCamera::open(serial.as_deref())?;
            Ok(Box::new(camera) as Box<dyn hardware::Hardware>)
        };
        Ok(Box::new(facade::Facade::connect(open, camera::REAL).await?))
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    async fn open(&self, _address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        Err(hwmcp_core::Error::Unsupported(
            "the EMEET PIXY is supported on Windows and Linux only; sim://pixy works everywhere".into(),
        ))
    }

    fn models(&self) -> &'static [&'static str] {
        &["pixy"]
    }

    async fn simulate(&self, _model: &str, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let open = || Ok(Box::new(sim::Simulated::default()) as Box<dyn hardware::Hardware>);
        Ok(Box::new(facade::Facade::connect(open, camera::SIMULATED).await?))
    }
}
