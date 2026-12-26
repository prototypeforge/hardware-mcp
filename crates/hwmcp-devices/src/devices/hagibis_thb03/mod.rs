//! HAGiBiS THB03 HDMI capture stick, on the video interface of its MacroSilicon MS2131.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{DeviceAddress, Transport};

use crate::{parse, Adapter, Checked, OnDisconnect, Target, UsbDevice};

pub mod facade;
pub mod hardware;
pub mod sim;
#[cfg(windows)]
mod windows;

pub const VENDOR: u16 = 0x345F;
pub const PRODUCT: u16 = 0x2131;

pub struct HagibisThb03;
pub static ADAPTER: HagibisThb03 = HagibisThb03;

#[async_trait]
impl Adapter for HagibisThb03 {
    fn name(&self) -> &'static str {
        "HAGiBiS THB03"
    }

    fn scheme(&self) -> &'static str {
        "hagibis-thb03"
    }

    fn address_help(&self) -> &'static str {
        "`hagibis-thb03://` for a HAGiBiS THB03 HDMI capture stick (`hagibis-thb03://<usb-serial>` to pick one of several); connecting leaves its video off."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::usb_serial(rest)
    }

    fn check(&self, message: &str) -> Checked<()> {
        facade::Command::parse(message)
            .map(|_| ())
            .map_err(|_| "is not in the HAGiBiS THB03 facade dialect".into())
    }

    /// The video goes off, so that other programs can use the stick.
    fn on_disconnect(&self) -> OnDisconnect {
        OnDisconnect::Try
    }

    fn usb(&self) -> &'static [UsbDevice] {
        &[UsbDevice {
            vendor: VENDOR,
            product: PRODUCT,
            what: "HDMI capture stick with a MacroSilicon MS2131, such as the HAGiBiS THB03",
            by_serial: true,
        }]
    }

    #[cfg(windows)]
    async fn open(&self, address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let serial = crate::given(&address.rest).map(String::from);
        let open = move || {
            let stick = windows::WindowsStick::open(serial.as_deref())?;
            Ok(Box::new(stick) as Box<dyn hardware::Hardware>)
        };
        Ok(Box::new(facade::Facade::connect(open, facade::REAL).await?))
    }

    #[cfg(not(windows))]
    async fn open(&self, _address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        Err(hwmcp_core::Error::Unsupported(
            "the HAGiBiS THB03 is supported on Windows only so far; sim://hagibis-thb03 works everywhere"
                .into(),
        ))
    }

    fn models(&self) -> &'static [&'static str] {
        &["hagibis-thb03"]
    }

    async fn simulate(&self, _model: &str, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let open = || Ok(Box::new(sim::Simulated::default()) as Box<dyn hardware::Hardware>);
        Ok(Box::new(facade::Facade::connect(open, facade::SIMULATED).await?))
    }
}
