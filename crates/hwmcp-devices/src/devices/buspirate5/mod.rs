//! Bus Pirate 5, on its binary (BPIO2) serial port.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Result;
use hwmcp_transport::{DeviceAddress, Transport, DEFAULT_USB_BAUD};
use serde_json::{json, Map, Value};

use crate::{parse, Adapter, Checked, OnDisconnect, Target};

pub mod facade;
pub mod sim;

pub struct BusPirate5;
pub static ADAPTER: BusPirate5 = BusPirate5;

/// It answers in 2 to 4 ms. Blocking reads keep that on Windows, where the
/// asynchronous port adds about 30 ms to every reply.
#[cfg(windows)]
async fn open_link(path: &str) -> Result<facade::Link> {
    let path = path.to_string();
    let port =
        tokio::task::spawn_blocking(move || hwmcp_transport::open_blocking_serial(&path, DEFAULT_USB_BAUD))
            .await
            .map_err(|e| hwmcp_core::Error::Transport(format!("serial port task failed: {e}")))??;
    Ok(port.into())
}

#[cfg(not(windows))]
async fn open_link(path: &str) -> Result<facade::Link> {
    let stream: hwmcp_transport::BoxStream = Box::new(hwmcp_transport::open_serial(path, DEFAULT_USB_BAUD)?);
    Ok(stream.into())
}

#[async_trait]
impl Adapter for BusPirate5 {
    fn name(&self) -> &'static str {
        "Bus Pirate 5"
    }

    fn scheme(&self) -> &'static str {
        "bpio2"
    }

    fn address_help(&self) -> &'static str {
        "`bpio2://COM7` or `bpio2:///dev/ttyACM1` for a Bus Pirate 5, on its binary port."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        parse::serial_port(rest)
            .map_err(|_| "expected an explicit binary endpoint such as COM7 or /dev/ttyACM1".into())
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the Bus Pirate 5 facade dialect".into())
        }
    }

    /// It may be powering something.
    fn on_disconnect(&self) -> OnDisconnect {
        OnDisconnect::MakeSafe {
            warning: "its supply may still be on. Reconnect and run system.safe_state, or unplug the board",
        }
    }

    async fn open(&self, address: &DeviceAddress, timeout: Duration) -> Result<Box<dyn Transport>> {
        let link = open_link(&address.rest).await?;
        Ok(Box::new(facade::Facade::connect(link, timeout).await?))
    }

    fn models(&self) -> &'static [&'static str] {
        &["bp5"]
    }

    async fn simulate(&self, _model: &str, timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(facade::Facade::connect(sim::connect(), timeout).await?))
    }

    fn rehearse(&self, _model: &str, _command: &str, args: &mut Map<String, Value>) -> bool {
        // The simulated bus has one device; the lowest address is empty.
        if let Some(address) = args.get_mut("address") {
            *address = json!(sim::SENSOR);
        }
        true
    }
}
