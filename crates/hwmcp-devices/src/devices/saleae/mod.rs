//! Saleae logic analyzers, through the automation server of Saleae's Logic 2
//! software on this computer.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{DeviceAddress, DevicePlace, Transport};
use serde_json::{json, Map, Value};

use crate::{given, no_model, Adapter, Checked, Target, UsbDevice};

pub mod export;
pub mod facade;
pub mod grpc;
pub mod proto;
pub mod sim;

pub struct Saleae;
pub static ADAPTER: Saleae = Saleae;

/// Where Logic 2 serves its automation API.
pub const PORT: u16 = 10430;

/// The device id, if one is given, and the port of the server.
fn read(rest: &str) -> Checked<(Option<&str>, u16)> {
    let (id, query) = rest.split_once('?').unwrap_or((rest, ""));
    let id = id.trim_end_matches('/');
    if !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("a Saleae device id may only contain letters and digits".into());
    }
    let port = match query.split_once('=') {
        None if query.is_empty() => PORT,
        Some(("port", port)) => port.parse().ok().filter(|p| *p != 0).ok_or("invalid port")?,
        _ => return Err(format!("unknown option {query:?}")),
    };
    Ok((given(id), port))
}

const fn usb(product: u16) -> UsbDevice {
    UsbDevice {
        vendor: 0x21a9,
        product,
        what: "Saleae logic analyzer; needs Saleae's Logic 2 running with its automation server on",
        // Logic 2 names devices itself; whether by the USB serial number is not documented.
        by_serial: false,
    }
}

#[async_trait]
impl Adapter for Saleae {
    fn name(&self) -> &'static str {
        "Saleae"
    }

    fn scheme(&self) -> &'static str {
        "saleae"
    }

    fn address_help(&self) -> &'static str {
        "`saleae://` for a Saleae logic analyzer, through its Logic 2 software running on this computer \
         (`saleae://<device-id>` to pick one of several)."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        let (id, port) = read(rest)?;
        let id = id.unwrap_or("");
        Ok(if port == PORT {
            Target {
                rest: id.to_string(),
                place: DevicePlace::Local,
            }
        } else {
            // The usual port is Logic 2's; any other could be anything that runs here.
            Target {
                rest: format!("{id}?port={port}"),
                place: DevicePlace::Host("127.0.0.1".into()),
            }
        })
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the Saleae facade dialect".into())
        }
    }

    fn usb(&self) -> &'static [UsbDevice] {
        const KNOWN: &[UsbDevice] = &[
            usb(0x1001),
            usb(0x1003),
            usb(0x1004),
            usb(0x1005),
            usb(0x1006),
            usb(0x1007),
        ];
        KNOWN
    }

    async fn open(&self, address: &DeviceAddress, timeout: Duration) -> Result<Box<dyn Transport>> {
        let (id, port) = read(&address.rest).map_err(Error::InvalidAddress)?;
        let connecting = tokio::net::TcpStream::connect(("127.0.0.1", port));
        let stream = tokio::time::timeout(timeout, connecting)
            .await
            .map_err(|_| Error::Timeout(timeout.as_millis() as u64))?
            .map_err(|e| {
                Error::Transport(format!(
                    "Saleae's software does not answer on port {port} of this computer ({e}); start \
                     Logic 2 and switch on its automation server in the preferences, or run the \
                     server of logic2-automation"
                ))
            })?;
        Ok(Box::new(
            facade::Facade::connect(Box::new(stream), id, timeout).await?,
        ))
    }

    fn models(&self) -> &'static [&'static str] {
        &["logic8", "logicpro8", "logicpro16", "logicmso"]
    }

    async fn simulate(&self, model: &str, timeout: Duration) -> Result<Box<dyn Transport>> {
        let stream = sim::connect(model).ok_or_else(|| no_model(model))?;
        Ok(Box::new(facade::Facade::connect(stream, None, timeout).await?))
    }

    fn rehearse(&self, model: &str, command: &str, args: &mut Map<String, Value>) -> bool {
        for (name, value) in [
            ("channels", json!("0-3")),
            ("rate", json!(1_000_000)),
            ("seconds", json!(0.01)),
            ("clock", json!(2)),
            ("scl", json!(1)),
            ("mosi", json!(1)),
            ("volts", json!(1.8)),
            ("min", json!(0)),
            ("stop", json!(1)),
        ] {
            if let Some(given) = args.get_mut(name) {
                *given = value;
            }
        }
        // Its inputs have a fixed threshold.
        !(command == "threshold" && model == "logic8")
    }
}
