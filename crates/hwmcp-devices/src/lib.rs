//! Instruments that need code of their own: one folder each under `src/devices/`.
//!
//! Most instruments need only a descriptor in `drivers/`. One that speaks a
//! protocol of its own also gets a folder here, holding everything the rest of
//! the program must know about it behind the [`Adapter`] trait: how its address
//! is written, how it is opened, which messages it takes, its USB ids and its
//! simulator. The build script finds the folders, so a new device edits no
//! file outside its own. `docs/adr/0001-devices-stay-out-of-the-core.md` says why.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{Address, DeviceAddress, DevicePlace, Transport};
use serde_json::{Map, Value};

/// What reading text gives: the value, or what is wrong with the text.
pub type Checked<T> = std::result::Result<T, String>;

include!(concat!(env!("OUT_DIR"), "/devices.rs"));

/// One kind of device, as the rest of the program sees it.
///
/// The transport it opens is a text façade: the session writes messages such as
/// `VOLT?` and the façade turns them into whatever the device speaks.
#[async_trait]
pub trait Adapter: Send + Sync {
    /// What the device is called in messages to people, e.g. `FNIRSI DPS-150`.
    fn name(&self) -> &'static str;

    /// The scheme of its addresses, e.g. `dps150` for `dps150://COM12`.
    fn scheme(&self) -> &'static str;

    /// The `protocol` its descriptors name.
    fn protocol(&self) -> &'static str {
        self.scheme()
    }

    /// How to write its address, for the description of the `connect` tool.
    /// One or two sentences that begin with the address in backquotes.
    fn address_help(&self) -> &'static str;

    /// Read what follows `scheme://`. An error says what is wrong with it.
    fn parse(&self, rest: &str) -> Checked<Target>;

    /// Whether the façade takes `message`. An error completes the sentence
    /// "the message ...". `driver lint` checks every descriptor with it.
    fn check(&self, message: &str) -> Checked<()>;

    /// Whether `raw` may send messages that no descriptor declares. Say yes only
    /// if a query can never change anything: raw queries count as reads.
    fn raw(&self) -> bool {
        false
    }

    /// What has to happen when a session ends.
    fn on_disconnect(&self) -> OnDisconnect {
        OnDisconnect::Nothing
    }

    /// USB devices that are certainly this one.
    fn usb(&self) -> &'static [UsbDevice] {
        &[]
    }

    /// The address of one of its [`usb`](Self::usb) devices, given a serial number that can pick it.
    fn usb_address(&self, serial: Option<&str>) -> String {
        format!("{}://{}", self.scheme(), serial.unwrap_or(""))
    }

    /// What to suggest for a USB serial port with this vendor and product id.
    fn serial_port(&self, _vendor: u16, _product: u16, _port: &str) -> Option<Suggestion> {
        None
    }

    /// Open the device at an address [`parse`](Self::parse) accepted.
    async fn open(&self, address: &DeviceAddress, timeout: Duration) -> Result<Box<dyn Transport>>;

    /// The models it simulates, as `sim://<model>`. At least one: without it
    /// nobody can work on the device who does not own it.
    fn models(&self) -> &'static [&'static str];

    /// Open the simulator of one of its [`models`](Self::models).
    async fn simulate(&self, model: &str, timeout: Duration) -> Result<Box<dyn Transport>>;

    /// For the test that runs every command of a descriptor on its simulator:
    /// change sample arguments that are valid one by one but not together.
    /// `false` skips a command this model does not have.
    fn rehearse(&self, _model: &str, _command: &str, _args: &mut Map<String, Value>) -> bool {
        true
    }
}

/// What an address of a device leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// What follows `scheme://`, in its one canonical spelling.
    pub rest: String,
    /// What it opens on this computer or the network. The safety rules read it.
    pub place: DevicePlace,
}

/// What has to happen when a session ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDisconnect {
    /// Closing the connection is enough.
    Nothing,
    /// Give [`Transport::shut_down`] a moment, and go on if it fails.
    Try,
    /// [`Transport::shut_down`] makes the device safe. `disconnect` waits for it and
    /// fails if it cannot tell that it worked, ending the message with `warning`.
    MakeSafe { warning: &'static str },
}

/// A USB device known by its ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbDevice {
    pub vendor: u16,
    pub product: u16,
    /// What it is, for a device that does not say so itself.
    pub what: &'static str,
    /// Whether its USB serial number can be in the address, to pick it among several.
    pub by_serial: bool,
}

/// An address to try, and what to know before trying it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub address: String,
    pub note: String,
}

/// The adapter for a `protocol` named in a descriptor.
pub fn speaking(protocol: &str) -> Option<&'static dyn Adapter> {
    ADAPTERS.iter().copied().find(|a| a.protocol() == protocol)
}

/// The adapter that simulates `model`.
pub fn simulating(model: &str) -> Option<&'static dyn Adapter> {
    ADAPTERS.iter().copied().find(|a| a.models().contains(&model))
}

fn with_scheme(scheme: &str) -> Option<&'static dyn Adapter> {
    ADAPTERS.iter().copied().find(|a| a.scheme() == scheme)
}

/// The adapter an address belongs to: a device's own, or a simulator of it.
pub fn at(address: &Address) -> Option<&'static dyn Adapter> {
    match address {
        Address::Device(device) => with_scheme(device.scheme),
        Address::Sim { model } => simulating(model),
        _ => None,
    }
}

/// Every model `sim://` offers: the general ones, then those of the adapters.
pub fn models() -> Vec<&'static str> {
    let general = hwmcp_sim::MODELS.iter().copied();
    general
        .chain(ADAPTERS.iter().flat_map(|a| a.models()).copied())
        .collect()
}

/// Read an address of any kind. This is the one to use: [`Address::parse_built_in`]
/// does not know the devices.
pub fn parse_address(text: &str) -> Result<Address> {
    let bad = |why: &str| Error::InvalidAddress(format!("{text:?}: {why}"));
    let Some((scheme, rest)) = text.trim().split_once("://") else {
        return Address::parse_built_in(text);
    };
    let scheme = scheme.to_ascii_lowercase();
    if let Some(adapter) = with_scheme(&scheme) {
        let target = adapter
            .parse(rest.trim_end_matches('/'))
            .map_err(|why| bad(&why))?;
        return Ok(Address::Device(DeviceAddress {
            scheme: adapter.scheme(),
            rest: target.rest,
            place: target.place,
        }));
    }
    if !hwmcp_transport::SCHEMES.contains(&scheme.as_str()) {
        let known: Vec<_> = hwmcp_transport::SCHEMES
            .iter()
            .copied()
            .chain(ADAPTERS.iter().map(|a| a.scheme()))
            .collect();
        return Err(bad(&format!(
            "unsupported scheme {scheme:?} (supported: {})",
            known.join(", ")
        )));
    }
    Address::parse_built_in(text)
}

/// Building blocks for [`Adapter::parse`].
pub mod parse {
    use super::{Checked, DevicePlace, Target};

    /// Nothing, or a USB serial number that picks one of several devices.
    pub fn usb_serial(rest: &str) -> Checked<Target> {
        if !rest.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err("a USB serial number may only contain letters and digits".into());
        }
        Ok(Target {
            rest: rest.to_string(),
            place: DevicePlace::Local,
        })
    }

    /// A serial port without options, for a device whose speed never changes.
    pub fn serial_port(rest: &str) -> Checked<Target> {
        let path = hwmcp_transport::device_path(rest)?;
        Ok(Target {
            rest: path.clone(),
            place: DevicePlace::Serial(path),
        })
    }

    /// A serial port with an optional `?baud=`. The canonical spelling always has it;
    /// read it back with [`hwmcp_transport::serial_with_baud`].
    pub fn serial_port_with_baud(rest: &str, default: u32) -> Checked<Target> {
        let (path, baud) = hwmcp_transport::serial_with_baud(rest, default)?;
        Ok(Target {
            rest: format!("{path}?baud={baud}"),
            place: DevicePlace::Serial(path),
        })
    }
}

/// `Some(text)`, or `None` when there is none.
fn given(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}

/// The simulator of a model the adapter does not have.
fn no_model(model: &str) -> Error {
    Error::NotFound(format!("no simulated instrument {model:?}"))
}
