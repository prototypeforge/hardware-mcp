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
    /// The host a network announcement came from. Its other ports (see `note`) belong
    /// to the same instrument.
    #[serde(skip)]
    pub host: Option<String>,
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
            let announced_by = host.clone();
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
                host: announced_by,
                address,
                description,
                note,
            }
        })
        .collect()
}

/// USB ids of devices that are not Test & Measurement Class but have their own adapter:
/// (vendor, product, address scheme, what it is).
const KNOWN_USB: &[(u16, u16, &str, &str)] = &[
    (0x1d50, 0x6002, "ubertooth", "Ubertooth One"),
    (0x1d50, 0x6000, "ubertooth", "Ubertooth Zero"),
    (0x2e3c, 0x5558, "fnb58", "FNIRSI FNB58 USB tester"),
    (0x21a9, 0x1001, "saleae", SALEAE),
    (0x21a9, 0x1003, "saleae", SALEAE),
    (0x21a9, 0x1004, "saleae", SALEAE),
    (0x21a9, 0x1005, "saleae", SALEAE),
    (0x21a9, 0x1006, "saleae", SALEAE),
    (0x21a9, 0x1007, "saleae", SALEAE),
    (
        0x0925,
        0x3881,
        "fx2logic",
        "8-channel USB logic analyzer (Cypress FX2LP)",
    ),
    (0x0451, 0x16a2, "ccdebugger", "TI CC Debugger"),
    (0x0bda, 0x2838, "rtlsdr", "RTL2832U receiver (RTL-SDR)"),
    (0x0bda, 0x2832, "rtlsdr", "RTL2832U receiver (RTL-SDR)"),
];
const SALEAE: &str = "Saleae logic analyzer; needs Saleae's Logic 2 running with its automation server on";

/// The address one USB device is reached at, and a description when its own is missing.
/// `None`: not an instrument this program can talk to.
pub fn usb_address(
    vendor: u16,
    product: u16,
    test_and_measurement: bool,
    serial: Option<&str>,
) -> Option<(String, &'static str)> {
    let serial = serial.filter(|s| !s.is_empty());
    if (vendor, product) == (0x0403, 0x6011) {
        let address = match serial.filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric())) {
            Some(serial) => format!("ft4232h://A?serial={serial}"),
            None => "ft4232h://A".into(),
        };
        return Some((address, "FTDI FT4232H, channel A of A to D"));
    }
    if let Some((_, _, scheme, what)) = KNOWN_USB.iter().find(|k| (k.0, k.1) == (vendor, product)) {
        // Logic 2 names devices itself; whether by the USB serial number is not documented.
        let serial = serial.filter(|_| *scheme != "saleae");
        // Only letters and digits survive in such an address; anything else selects "the only one".
        let serial = serial.filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric()));
        return Some((format!("{scheme}://{}", serial.unwrap_or("")), what));
    }
    test_and_measurement.then(|| {
        let address = format!("usbtmc://{vendor:04x}:{product:04x}");
        let address = match serial {
            Some(serial) => format!("{address}/{serial}"),
            None => address,
        };
        (address, "USB test and measurement device")
    })
}

/// USB devices with a Test & Measurement Class interface, and the few others with an adapter.
#[cfg(feature = "usb")]
async fn usb_devices() -> Result<Vec<Found>, String> {
    let devices = nusb::list_devices()
        .await
        .map_err(|e| format!("USB search failed: {e}"))?;
    Ok(devices
        .filter_map(|d| {
            let tmc = d.interfaces().any(|i| i.class() == 0xFE && i.subclass() == 0x03);
            let (address, what) = usb_address(d.vendor_id(), d.product_id(), tmc, d.serial_number())?;
            let name = [d.manufacturer_string(), d.product_string()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            Some(Found {
                source: Source::Usb,
                host: None,
                address: Some(address),
                description: if name.is_empty() { what.into() } else { name },
                note: String::new(),
            })
        })
        .collect())
}

#[cfg(not(feature = "usb"))]
async fn usb_devices() -> Result<Vec<Found>, String> {
    Err("this build has no USB support".into())
}

/// What to suggest for a serial port. A FNIRSI DPS-150 has an id of its microcontroller
/// that other devices share, so it is only a suggestion.
pub fn serial_address(port: &str, description: &str) -> (String, String) {
    if description.contains("04b4:0008") {
        return (
            format!("nanovna2://{port}"),
            "probably a NanoVNA V2 or LiteVNA: 04b4:0008 is Cypress's generic USB serial id, \
             so another device may answer here"
                .into(),
        );
    }
    if description.contains("1a86:55d6") {
        return (
            format!("ch9143://{port}"),
            "a WCH CH9143 USB, UART and BLE bridge; what is behind its UART can also be reached \
             directly, with serial:// or shell:// and this port"
                .into(),
        );
    }
    if description.contains("1a86:fe0c") {
        return (
            format!("weact://{port}"),
            "probably a WeAct Studio Power Monitor Mini: 1a86:fe0c is an id of WCH's \
             microcontrollers, so another device may answer here"
                .into(),
        );
    }
    if description.contains("2e3c:5558") {
        return (
            "fnb58://".into(),
            "the serial port of a FNIRSI FNB58 USB tester; its readings come over its HID \
             interface, at fnb58:// (or fnb58://<serial> among several)"
                .into(),
        );
    }
    if description.contains("2e3c:5740") {
        return (
            format!("dps150://{port}"),
            "probably a FNIRSI DPS-150 power supply: 2e3c:5740 is a generic id of its \
             microcontroller, so another device may answer here"
                .into(),
        );
    }
    (
        format!("serial://{port}?baud=9600"),
        "the baud rate is a guess; use the one set on the instrument".into(),
    )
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
            let (address, note) = serial_address(&port.port_name, &description);
            Some(Found {
                source: Source::Serial,
                host: None,
                address: Some(address),
                description,
                note,
            })
        })
        .collect())
}

/// Like [`discover`], with the mDNS query sent to `target`. For tests.
#[doc(hidden)]
pub async fn discover_network(target: SocketAddr, wait: Duration) -> std::io::Result<Vec<Found>> {
    Ok(from_services(&mdns::browse(target, wait).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dps150_is_suggested_with_a_caution() {
        let (address, note) = serial_address("COM12", "USB serial adapter 2e3c:5740 Microsoft");
        assert_eq!(address, "dps150://COM12");
        assert!(note.contains("another device"), "{note}");
        let (address, note) = serial_address("COM14", "USB serial adapter 04b4:0008");
        assert_eq!(address, "nanovna2://COM14");
        assert!(note.contains("LiteVNA"), "{note}");
        let (address, note) = serial_address("COM21", "USB serial adapter 1a86:55d6");
        assert_eq!(address, "ch9143://COM21");
        assert!(note.contains("BLE"), "{note}");
        let (address, note) = serial_address("COM15", "USB serial adapter 1a86:fe0c");
        assert_eq!(address, "weact://COM15");
        assert!(note.contains("WeAct"), "{note}");
        let (address, note) = serial_address("COM13", "USB serial adapter 2e3c:5558");
        assert_eq!(address, "fnb58://");
        assert!(note.contains("HID"), "{note}");
        let (address, _) = usb_address(0x0bda, 0x2838, false, Some("00000001")).unwrap();
        assert_eq!(address, "rtlsdr://00000001");
        let (address, _) = usb_address(0x0403, 0x6011, false, None).unwrap();
        assert_eq!(address, "ft4232h://A");
        let (address, _) = usb_address(0x0403, 0x6011, false, Some("FT4ABC12")).unwrap();
        assert_eq!(address, "ft4232h://A?serial=FT4ABC12");
        let (address, what) = usb_address(0x2e3c, 0x5558, false, Some("0C9D66AD3C64")).unwrap();
        assert_eq!(
            (address.as_str(), what),
            ("fnb58://0C9D66AD3C64", "FNIRSI FNB58 USB tester")
        );
        let (address, what) = usb_address(0x21a9, 0x1006, false, Some("123")).unwrap();
        assert!(
            address == "saleae://" && what.contains("Logic 2"),
            "{address} {what}"
        );
        let (address, _) = serial_address("COM8", "USB serial adapter 1209:7331");
        assert_eq!(address, "serial://COM8?baud=9600");
    }
}
