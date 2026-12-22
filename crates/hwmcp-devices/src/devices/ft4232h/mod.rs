//! One channel of an FTDI FT4232H, through FTDI's Windows driver.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{DeviceAddress, DevicePlace, Transport};
use serde_json::{json, Map, Value};

use crate::{Adapter, Checked, Target, UsbDevice};

pub mod facade;
pub mod sim;

pub struct Ft4232h;
pub static ADAPTER: Ft4232h = Ft4232h;

/// `A`, or `A?serial=FT123`.
fn channel_and_serial(rest: &str) -> Checked<(char, Option<String>)> {
    let (channel, serial) = match rest.split_once("?serial=") {
        Some((channel, serial)) => (channel, Some(serial)),
        None => (rest, None),
    };
    let channel = match channel.to_ascii_uppercase().as_bytes() {
        [c @ b'A'..=b'D'] => char::from(*c),
        _ => return Err("expected a channel, ft4232h://A to ft4232h://D".into()),
    };
    if serial.is_some_and(|s| s.is_empty() || !s.chars().all(|c| c.is_ascii_alphanumeric())) {
        return Err("a USB serial number may only contain letters and digits".into());
    }
    Ok((channel, serial.map(String::from)))
}

#[async_trait]
impl Adapter for Ft4232h {
    fn name(&self) -> &'static str {
        "FTDI FT4232H"
    }

    fn scheme(&self) -> &'static str {
        "ft4232h"
    }

    fn address_help(&self) -> &'static str {
        "`ft4232h://A` to `ft4232h://D` for one channel of an FTDI FT4232H on Windows (`ft4232h://A?serial=FT123` to pick one of several)."
    }

    fn parse(&self, rest: &str) -> Checked<Target> {
        let (channel, serial) = channel_and_serial(rest)?;
        Ok(Target {
            rest: serial.map_or(channel.to_string(), |s| format!("{channel}?serial={s}")),
            place: DevicePlace::Local,
        })
    }

    fn check(&self, message: &str) -> Checked<()> {
        if facade::allowed(message) {
            Ok(())
        } else {
            Err("is not in the FT4232H facade dialect".into())
        }
    }

    fn usb(&self) -> &'static [UsbDevice] {
        const KNOWN: &[UsbDevice] = &[UsbDevice {
            vendor: 0x0403,
            product: 0x6011,
            what: "FTDI FT4232H, channel A of A to D",
            by_serial: true,
        }];
        KNOWN
    }

    fn usb_address(&self, serial: Option<&str>) -> String {
        match serial {
            Some(serial) => format!("ft4232h://A?serial={serial}"),
            None => "ft4232h://A".into(),
        }
    }

    async fn open(&self, address: &DeviceAddress, timeout: Duration) -> Result<Box<dyn Transport>> {
        let (channel, serial) = channel_and_serial(&address.rest).map_err(Error::InvalidAddress)?;
        let open = move || hwmcp_transport::ftdi::open(channel, serial.as_deref());
        let port = tokio::task::spawn_blocking(open)
            .await
            .map_err(|e| Error::Transport(format!("FT4232H task failed: {e}")))??;
        Ok(Box::new(facade::Facade::new(port, channel, timeout)))
    }

    fn models(&self) -> &'static [&'static str] {
        &["ft4232h"]
    }

    async fn simulate(&self, _model: &str, timeout: Duration) -> Result<Box<dyn Transport>> {
        Ok(Box::new(facade::Facade::new(sim::connect('A'), 'A', timeout)))
    }

    fn rehearse(&self, _model: &str, _command: &str, args: &mut Map<String, Value>) -> bool {
        if let Some(address) = args.get_mut("address") {
            *address = json!(sim::MEMORY);
        }
        true
    }
}
