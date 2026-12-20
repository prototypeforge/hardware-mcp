//! Finds instruments without being told their address: LXI devices announced
//! over mDNS, USB Test & Measurement Class devices, and serial ports.
//!
//! Discovery only listens and enumerates. It never opens a device or sends it
//! a command; that happens when a frontend connects to an address found here.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use serde::Serialize;

pub mod mdns;

/// How an instrument was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Mdns,
    Usb,
    Serial,
}

/// Something that looks like an instrument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Found {
    pub source: Source,
    /// An address `connect` accepts, when the server has a transport for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// What the device says about itself.
    pub description: String,
    /// Anything the user should know before connecting.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub found: Vec<Found>,
    /// Sources that could not be searched, and why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

/// Search every source. Takes about as long as `wait`, the time to listen for
/// network announcements.
pub async fn discover(wait: Duration) -> Report {
    let mut report = Report::default();
    match mdns::browse(mdns::MDNS_GROUP, wait).await {
        Ok(services) => report.found.extend(from_services(&services)),
        Err(e) => report.problems.push(format!("network (mDNS) search failed: {e}")),
    }
    match usb_devices().await {
        Ok(found) => report.found.extend(found),
        Err(problem) => report.problems.push(problem),
    }
    match serial_ports() {
        Ok(found) => report.found.extend(found),
        Err(problem) => report.problems.push(problem),
    }
    report
}

fn host_text(address: IpAddr) -> String {
    match address {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

/// Turn announced services into connectable addresses.
pub fn from_services(services: &[mdns::Service]) -> Vec<Found> {
    services
        .iter()
        .map(|service| {
            let host = service.addresses.first().map(|a| host_text(*a));
            let kind = service
                .service_type
                .trim_end_matches(".local")
                .trim_end_matches("._tcp");
            let (address, note) = match (kind, host) {
                ("_scpi-raw", Some(host)) => (
                    Some(format!("tcp://{host}:{}", service.port.unwrap_or(5025))),
                    String::new(),
                ),
                ("_hislip", Some(host)) => (
                    Some(format!("hislip://{host}:{}", service.port.unwrap_or(4880))),
                    String::new(),
                ),
                ("_vxi-11", Some(host)) => (Some(format!("vxi11://{host}")), String::new()),
                (_, Some(host)) => (
                    None,
                    format!(
                        "LXI web interface at {host}; if no other entry lists this instrument, \
                         try tcp://{host}:5025, hislip://{host} or vxi11://{host}"
                    ),
                ),
                (_, None) => (None, "announced without an address".to_string()),
            };
            let mut description = service.instance.clone();
            let about: Vec<&str> = ["Manufacturer", "Model", "SerialNumber", "FirmwareVersion"]
                .iter()
                .filter_map(|key| service.txt.get(*key).map(String::as_str))
                .collect();
            if !about.is_empty() {
                description = format!("{description} ({})", about.join(", "));
            }
            Found {
                source: Source::Mdns,
                address,
                description,
                note,
            }
        })
        .collect()
}

/// USB devices with a Test & Measurement Class interface.
#[cfg(feature = "usb")]
async fn usb_devices() -> Result<Vec<Found>, String> {
    let devices = nusb::list_devices()
        .await
        .map_err(|e| format!("USB search failed: {e}"))?;
    Ok(devices
        .filter(|d| d.interfaces().any(|i| i.class() == 0xFE && i.subclass() == 0x03))
        .map(|d| {
            let mut address = format!("usbtmc://{:04x}:{:04x}", d.vendor_id(), d.product_id());
            if let Some(serial) = d.serial_number().filter(|s| !s.is_empty()) {
                address = format!("{address}/{serial}");
            }
            let name = [d.manufacturer_string(), d.product_string()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            Found {
                source: Source::Usb,
                address: Some(address),
                description: if name.is_empty() {
                    "USB test and measurement device".into()
                } else {
                    name
                },
                note: String::new(),
            }
        })
        .collect())
}

#[cfg(not(feature = "usb"))]
async fn usb_devices() -> Result<Vec<Found>, String> {
    Err("this build has no USB support".into())
}

/// Serial ports. Whether an instrument is attached, and at what speed, cannot
/// be known without talking to it.
fn serial_ports() -> Result<Vec<Found>, String> {
    use tokio_serial::SerialPortType;
    let ports = tokio_serial::available_ports().map_err(|e| format!("serial port search failed: {e}"))?;
    Ok(ports
        .into_iter()
        .filter_map(|port| {
            let description = match port.port_type {
                SerialPortType::UsbPort(usb) => {
                    let name = [usb.manufacturer, usb.product]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" ");
                    format!("USB serial adapter {:04x}:{:04x} {name}", usb.vid, usb.pid)
                        .trim()
                        .to_string()
                }
                // Built-in ports are listed whether or not they exist on the board.
                SerialPortType::PciPort | SerialPortType::Unknown => return None,
                SerialPortType::BluetoothPort => "Bluetooth serial port".into(),
            };
            Some(Found {
                source: Source::Serial,
                address: Some(format!("serial://{}?baud=9600", port.port_name)),
                description,
                note: "the baud rate is a guess; use the one set on the instrument".into(),
            })
        })
        .collect())
}

/// Like [`discover`], with the mDNS query sent to `target`. For tests.
#[doc(hidden)]
pub async fn discover_network(target: SocketAddr, wait: Duration) -> std::io::Result<Vec<Found>> {
    Ok(from_services(&mdns::browse(target, wait).await?))
}
