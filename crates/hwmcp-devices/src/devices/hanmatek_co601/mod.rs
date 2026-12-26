//! HANMATEK CO601 clamp meter and oscilloscope, over Bluetooth Low Energy.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{DeviceAddress, DevicePlace, Transport};
use serde_json::{json, Map, Value};

use crate::{Adapter, Checked, OnDisconnect, Target};

pub mod facade;
pub mod link;
#[cfg(target_os = "linux")]
mod linux;
pub mod meter;
pub mod sim;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux::LinuxLink as SystemLink;
#[cfg(windows)]
use windows::WindowsLink as SystemLink;

pub struct HanmatekCo601;
pub static ADAPTER: HanmatekCo601 = HanmatekCo601;

/// Nothing, or a Bluetooth address, in capitals.
fn bluetooth_address(rest: &str) -> Checked<String> {
    let pairs: Vec<&str> = rest.split([':', '-']).collect();
    let good = |p: &&str| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit());
    if rest.is_empty() {
        Ok(String::new())
    } else if pairs.len() == 6 && pairs.iter().all(good) {
        Ok(pairs.join(":").to_ascii_uppercase())
    } else {
        Err("expected a Bluetooth address such as A1:B2:C3:D4:E5:F6, or nothing".into())
    }
}

#[async_trait]
impl Adapter for HanmatekCo601 {
    fn name(&self) -> &'static str {
        "HANMATEK CO601"
    }

    fn scheme(&self) -> &'static str {
        "hanmatek-co601"
    }

    fn address_help(&self) -> &'static str {
        "`hanmatek-co601://` for a HANMATEK CO601 clamp meter with its Bluetooth on (`hanmatek-co601://A1:B2:C3:D4:E5:F6` to pick one of several); `discover` does not list it."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        Ok(Target {
            rest: bluetooth_address(rest)?,
            place: DevicePlace::Local,
        })
    }

    fn check(&self, message: &str) -> Checked<()> {
        facade::Command::parse(message)
            .map(|_| ())
            .map_err(|_| "is not in the HANMATEK CO601 facade dialect".into())
    }

    /// Let go of the meter, so that a phone or another program can connect.
    fn on_disconnect(&self) -> OnDisconnect {
        OnDisconnect::Try
    }

    #[cfg(any(windows, target_os = "linux"))]
    async fn open(&self, address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let wanted = crate::given(&address.rest).map(String::from);
        let open = move || {
            let link = SystemLink::open(wanted.as_deref())?;
            Ok(Box::new(link) as Box<dyn link::Link>)
        };
        Ok(Box::new(facade::Facade::connect(open).await?))
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    async fn open(&self, _address: &DeviceAddress, _timeout: Duration) -> Result<Box<dyn Transport>> {
        Err(hwmcp_core::Error::Unsupported(
            "the HANMATEK CO601 is supported on Windows and Linux only so far; sim://hanmatek-co601 works everywhere"
                .into(),
        ))
    }

    fn models(&self) -> &'static [&'static str] {
        &["hanmatek-co601"]
    }

    async fn simulate(&self, _model: &str, _timeout: Duration) -> Result<Box<dyn Transport>> {
        let open = || Ok(Box::new(sim::Simulated::default()) as Box<dyn link::Link>);
        Ok(Box::new(facade::Facade::connect(open).await?))
    }

    fn rehearse(&self, _model: &str, command: &str, args: &mut Map<String, Value>) -> bool {
        // A frozen display refuses what comes after.
        if command == "hold.enabled" {
            if let Some(state) = args.get_mut("state") {
                *state = json!(false);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_addresses() {
        assert_eq!(bluetooth_address(""), Ok(String::new()));
        assert_eq!(
            bluetooth_address("a1-b2-c3-d4-e5-f6"),
            Ok("A1:B2:C3:D4:E5:F6".into())
        );
        for bad in ["A1:B2", "A1:B2:C3:D4:E5:G6", "A1B2C3D4E5F6", "A1:B2:C3:D4:E5:F6:"] {
            assert!(bluetooth_address(bad).is_err(), "{bad}");
        }
    }
}
