//! Transports move messages to and from an instrument. They know nothing
//! about what the bytes mean.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};

pub mod block;
mod blocking;
pub mod ftdi;
pub mod hid;
pub mod hislip;
mod stream;
#[cfg(feature = "usb")]
pub mod usb;
pub mod usbtmc;
pub mod vendor_usb;
pub mod vxi11;

pub use blocking::{open_blocking_serial, BlockingPort};
pub use hislip::HislipTransport;
pub use stream::{
    open_serial, open_tcp, write_all_within, BoxStream, ByteStream, SerialTransport, StreamTransport,
    TcpTransport, WRITE_TIMEOUT,
};
pub use vendor_usb::{VendorUsb, VendorUsbId};
pub use vxi11::Vxi11Transport;

/// Default raw SCPI socket port (vendor-specific; 5025 is the common one).
pub const DEFAULT_SCPI_PORT: u16 = 5025;
/// Default serial line speed when the address does not give one.
pub const DEFAULT_BAUD: u32 = 9600;

/// A message-oriented connection to one instrument.
///
/// Responses come in two shapes: text messages, and IEEE 488.2 definite-length
/// binary blocks (waveforms, screenshots). The caller knows which one a query
/// produces and picks the matching read.
#[async_trait]
pub trait Transport: Send {
    /// Send one message. The transport appends its terminator.
    async fn write_message(&mut self, message: &[u8]) -> Result<()>;
    /// Receive one text message, terminator stripped.
    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>>;
    /// Receive one binary block and return its payload.
    async fn read_block(&mut self, timeout: Duration) -> Result<Vec<u8>>;

    /// Whether a reply that arrives late could be taken for the answer to a
    /// later request. True for bare byte streams, which carry nothing that
    /// ties a reply to its request; false where the framing does (message ids,
    /// tags, transaction ids) or the adapter keeps step itself.
    fn unframed(&self) -> bool {
        false
    }

    /// Whether input is waiting that no request is waiting for: on a bare
    /// stream, a reply to an earlier request or a line the instrument sent
    /// unasked. Either would be taken for the next answer. Does not wait.
    async fn has_unread_input(&mut self) -> bool {
        false
    }

    /// Throw away input nobody asked for, until the line has been quiet for a
    /// moment. Called after a read failed, before anything else is sent. Fails
    /// if the peer keeps sending.
    async fn discard_input(&mut self) -> Result<()> {
        Ok(())
    }

    /// Called once before the connection is closed on purpose. An adapter that
    /// switched something on for this session switches it off here, and fails if
    /// it cannot tell that it did.
    async fn shut_down(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Where a device lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    /// Raw SCPI over a TCP socket: `tcp://host[:port]`.
    Tcp { host: String, port: u16 },
    /// HiSLIP: `hislip://host[:port][/sub-address]`, port 4880 and `hislip0` by default.
    Hislip {
        host: String,
        port: u16,
        sub_address: String,
    },
    /// VXI-11: `vxi11://host[:portmapper-port][/device]`, port 111 and `inst0` by default.
    Vxi11 { host: String, port: u16, device: String },
    /// USB Test & Measurement Class device: `usbtmc://vid:pid[/serial]`, ids in hex.
    Usbtmc {
        vendor: u16,
        product: u16,
        serial: Option<String>,
    },
    /// Serial port: `serial:///dev/ttyUSB0?baud=115200` or `serial://COM3`. 8 data bits, no parity, 1 stop bit.
    Serial { path: String, baud: u32 },
    /// Modbus RTU over a serial port: `modbus:///dev/ttyUSB0?baud=115200&unit=1`.
    Modbus { path: String, baud: u32, unit: u8 },
    /// Modbus TCP: `modbus-tcp://host[:502]?unit=1`.
    ModbusTcp { host: String, port: u16, unit: u8 },
    /// An instrument with a text shell on a serial port: `shell:///dev/ttyACM0?baud=115200`.
    Shell { path: String, baud: u32 },
    /// Explicit Bus Pirate 5 binary USB endpoint.
    Bpio2 { path: String },
    /// FNIRSI DPS-150 power supply on its USB serial port: `dps150://COM12`.
    Dps150 { path: String },
    /// A Robotell USB-CAN adapter on its USB serial port: `robotell://COM20?baud=115200`.
    Robotell { path: String, baud: u32 },
    /// A WCH CH9143 USB, UART and BLE bridge on its USB serial port:
    /// `ch9143://COM21?baud=115200`.
    Ch9143 { path: String, baud: u32 },
    /// WeAct Studio Power Monitor Mini V1 on its USB serial port: `weact://COM15`.
    Weact { path: String },
    /// A NanoVNA V2 or LiteVNA (binary protocol) on a serial port: `nanovna2:///dev/ttyACM0`.
    NanovnaV2 { path: String, baud: u32 },
    /// A FNIRSI FNB58 USB tester on its HID interface: `fnb58://` for the only one
    /// plugged in, or `fnb58://<usb-serial>` to pick one of several.
    Fnb58 { serial: Option<String> },
    /// An inexpensive 8-channel logic analyzer with a Cypress FX2LP: `fx2logic://` for the
    /// only one plugged in, or `fx2logic://<usb-serial>` for one that has a serial number.
    Fx2Logic { serial: Option<String> },
    /// A TI CC Debugger: `ccdebugger://` for the only one plugged in, or
    /// `ccdebugger://<usb-serial>` to pick one of several.
    CcDebugger { serial: Option<String> },
    /// A DVB-T stick with an RTL2832U as a receiver: `rtlsdr://` for the only one
    /// plugged in, or `rtlsdr://<usb-serial>` to pick one of several.
    Rtlsdr { serial: Option<String> },
    /// One channel, `A` to `D`, of an FTDI FT4232H: `ft4232h://A`, or
    /// `ft4232h://A?serial=FT123` to pick one of several chips.
    Ft4232h { channel: char, serial: Option<String> },
    /// An Ubertooth One on USB: `ubertooth://` for the only one plugged in, or
    /// `ubertooth://<usb-serial>` to pick one of several.
    Ubertooth { serial: Option<String> },
    /// A Saleae logic analyzer, through the automation server of Saleae's Logic 2 software
    /// on this computer: `saleae://` for the only one connected, or `saleae://<device-id>`.
    /// `?port=` when the server does not listen on its usual port.
    Saleae { id: Option<String>, port: u16 },
    /// A bridge program the operator configured: `plugin://name`.
    Plugin { name: String },
    /// Built-in simulated instrument: `sim://dmm`.
    Sim { model: String },
}

/// Where Logic 2 serves its automation API.
pub const SALEAE_PORT: u16 = 10430;
/// Default Modbus TCP port.
pub const DEFAULT_MODBUS_PORT: u16 = 502;
/// Default serial line speed for Modbus RTU and shell instruments, which are mostly USB serial devices.
pub const DEFAULT_USB_BAUD: u32 = 115_200;

impl Address {
    pub fn parse(s: &str) -> Result<Self> {
        let bad = |why: &str| Error::InvalidAddress(format!("{s:?}: {why}"));
        let (scheme, rest) = s
            .trim()
            .split_once("://")
            .ok_or_else(|| bad("expected scheme://, for example tcp://192.168.1.50:5025 or sim://dmm"))?;
        let rest = rest.trim_end_matches('/');
        if matches!(
            scheme,
            "ubertooth" | "fnb58" | "rtlsdr" | "ccdebugger" | "fx2logic"
        ) {
            if !rest.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Err(bad("a USB serial number may only contain letters and digits"));
            }
            let serial = (!rest.is_empty()).then(|| rest.to_string());
            return Ok(match scheme {
                "fnb58" => Self::Fnb58 { serial },
                "rtlsdr" => Self::Rtlsdr { serial },
                "fx2logic" => Self::Fx2Logic { serial },
                "ccdebugger" => Self::CcDebugger { serial },
                _ => Self::Ubertooth { serial },
            });
        }
        if scheme == "saleae" {
            let (id, query) = rest.split_once('?').unwrap_or((rest, ""));
            let id = id.trim_end_matches('/');
            if !id.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Err(bad("a Saleae device id may only contain letters and digits"));
            }
            let port = match query.split_once('=') {
                None if query.is_empty() => SALEAE_PORT,
                Some(("port", port)) => port
                    .parse()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or_else(|| bad("invalid port"))?,
                _ => return Err(bad(&format!("unknown option {query:?}"))),
            };
            return Ok(Self::Saleae {
                id: (!id.is_empty()).then(|| id.to_string()),
                port,
            });
        }
        if scheme == "ft4232h" {
            let (channel, serial) = match rest.split_once("?serial=") {
                Some((channel, serial)) => (channel, Some(serial.to_string())),
                None => (rest, None),
            };
            let channel = match channel.to_ascii_uppercase().as_bytes() {
                [c @ b'A'..=b'D'] => char::from(*c),
                _ => return Err(bad("expected a channel, ft4232h://A to ft4232h://D")),
            };
            if serial
                .as_ref()
                .is_some_and(|s| s.is_empty() || !s.chars().all(|c| c.is_ascii_alphanumeric()))
            {
                return Err(bad("a USB serial number may only contain letters and digits"));
            }
            return Ok(Self::Ft4232h { channel, serial });
        }
        if rest.is_empty() {
            return Err(bad("missing host or model"));
        }
        // Bracketed IPv6 literals keep their colons: tcp://[fe80::1]:5025
        let host_port = |text: &str, default: u16| -> Result<(String, u16)> {
            let (host, port) = match text.rsplit_once(':') {
                Some((h, p)) if !p.contains(']') => (h, p.parse().map_err(|_| bad("invalid port"))?),
                _ => (text, default),
            };
            let host = host.trim_start_matches('[').trim_end_matches(']');
            if host.is_empty() {
                return Err(bad("missing host"));
            }
            Ok((host.to_string(), port))
        };
        // The part after the host names a device inside the instrument.
        let with_name = |default_port: u16, default_name: &str| -> Result<(String, u16, String)> {
            let (authority, name) = rest.split_once('/').unwrap_or((rest, default_name));
            let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == ',');
            if !plain {
                return Err(bad("the device name may only contain letters, digits and commas"));
            }
            let (host, port) = host_port(authority, default_port)?;
            Ok((host, port, name.to_string()))
        };
        // `path?baud=115200&unit=1`: the options serial-style addresses take.
        let with_options = |default_baud: u32, allow_unit: bool| -> Result<(String, u32, u8)> {
            let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
            let (mut baud, mut unit) = (default_baud, 1u8);
            for pair in query.split('&').filter(|p| !p.is_empty()) {
                match pair.split_once('=') {
                    Some(("baud", value)) if default_baud != 0 => {
                        baud = value.parse().map_err(|_| bad("invalid baud rate"))?
                    }
                    Some(("unit", value)) if allow_unit => {
                        unit = value
                            .parse()
                            .ok()
                            .filter(|u| (1..=247).contains(u))
                            .ok_or_else(|| bad("the Modbus unit must be 1 to 247"))?
                    }
                    _ => return Err(bad(&format!("unknown option {pair:?}"))),
                }
            }
            if path.is_empty() {
                return Err(bad("missing port or host"));
            }
            // A baud rate means a serial port: only a device node or a COM port will do.
            let path = if default_baud != 0 {
                device_path(path).map_err(bad)?
            } else {
                path.to_string()
            };
            Ok((path, baud, unit))
        };
        match scheme.to_ascii_lowercase().as_str() {
            "tcp" => {
                let (host, port) = host_port(rest, DEFAULT_SCPI_PORT)?;
                Ok(Self::Tcp { host, port })
            }
            "hislip" => {
                let (host, port, sub_address) = with_name(hislip::DEFAULT_PORT, hislip::DEFAULT_SUB_ADDRESS)?;
                Ok(Self::Hislip {
                    host,
                    port,
                    sub_address,
                })
            }
            "vxi11" => {
                let (host, port, device) = with_name(vxi11::PORTMAP_PORT, vxi11::DEFAULT_DEVICE)?;
                Ok(Self::Vxi11 { host, port, device })
            }
            "usbtmc" => {
                let (ids, serial) = match rest.split_once('/') {
                    Some((ids, serial)) => (ids, Some(serial.to_string())),
                    None => (rest, None),
                };
                let hex = |part: Option<&str>| part.and_then(|p| u16::from_str_radix(p, 16).ok());
                let mut parts = ids.split(':');
                match (hex(parts.next()), hex(parts.next()), parts.next()) {
                    (Some(vendor), Some(product), None) => Ok(Self::Usbtmc {
                        vendor,
                        product,
                        serial,
                    }),
                    _ => Err(bad(
                        "expected usbtmc://vid:pid[/serial] with hexadecimal ids, e.g. usbtmc://1ab1:04ce",
                    )),
                }
            }
            "serial" => {
                let (path, baud, _) = with_options(DEFAULT_BAUD, false)?;
                Ok(Self::Serial { path, baud })
            }
            "shell" => {
                let (path, baud, _) = with_options(DEFAULT_USB_BAUD, false)?;
                Ok(Self::Shell { path, baud })
            }
            "bpio2" => Ok(Self::Bpio2 {
                path: device_path(rest).map_err(|_| {
                    bad("expected an explicit binary endpoint such as COM7 or /dev/ttyACM1")
                })?,
            }),
            "dps150" => Ok(Self::Dps150 {
                path: device_path(rest)
                    .map_err(|_| bad("expected a serial port such as COM12 or /dev/ttyACM0"))?,
            }),
            "robotell" => {
                let (path, baud, _) = with_options(DEFAULT_USB_BAUD, false)?;
                Ok(Self::Robotell { path, baud })
            }
            "ch9143" => {
                let (path, baud, _) = with_options(DEFAULT_USB_BAUD, false)?;
                Ok(Self::Ch9143 { path, baud })
            }
            "weact" => Ok(Self::Weact {
                path: device_path(rest)
                    .map_err(|_| bad("expected a serial port such as COM15 or /dev/ttyACM0"))?,
            }),
            "nanovna2" => {
                let (path, baud, _) = with_options(DEFAULT_USB_BAUD, false)?;
                Ok(Self::NanovnaV2 { path, baud })
            }
            "modbus" => {
                let (path, baud, unit) = with_options(DEFAULT_USB_BAUD, true)?;
                Ok(Self::Modbus { path, baud, unit })
            }
            "modbus-tcp" => {
                let (authority, _, unit) = with_options(0, true)?;
                let (host, port) = host_port(&authority, DEFAULT_MODBUS_PORT)?;
                Ok(Self::ModbusTcp { host, port, unit })
            }
            "plugin" => {
                let plain = rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
                if !plain {
                    return Err(bad("a plugin name may only contain letters, digits, '-' and '_'"));
                }
                Ok(Self::Plugin {
                    name: rest.to_string(),
                })
            }
            "sim" => Ok(Self::Sim {
                model: rest.to_ascii_lowercase(),
            }),
            other => Err(bad(&format!(
                "unsupported scheme {other:?} (supported: tcp, hislip, vxi11, usbtmc, serial, modbus, modbus-tcp, shell, saleae, plugin, sim)"
            ))),
        }
    }
}

fn bracket(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp { host, port } if host.contains(':') => write!(f, "tcp://[{host}]:{port}"),
            Self::Tcp { host, port } => write!(f, "tcp://{host}:{port}"),
            Self::Hislip {
                host,
                port,
                sub_address,
            } => write!(f, "hislip://{}:{port}/{sub_address}", bracket(host)),
            Self::Vxi11 { host, port, device } => write!(f, "vxi11://{}:{port}/{device}", bracket(host)),
            Self::Usbtmc {
                vendor,
                product,
                serial: None,
            } => write!(f, "usbtmc://{vendor:04x}:{product:04x}"),
            Self::Usbtmc {
                vendor,
                product,
                serial: Some(serial),
            } => {
                write!(f, "usbtmc://{vendor:04x}:{product:04x}/{serial}")
            }
            Self::Serial { path, baud } => write!(f, "serial://{path}?baud={baud}"),
            Self::Shell { path, baud } => write!(f, "shell://{path}?baud={baud}"),
            Self::Bpio2 { path } => write!(f, "bpio2://{path}"),
            Self::Dps150 { path } => write!(f, "dps150://{path}"),
            Self::Weact { path } => write!(f, "weact://{path}"),
            Self::Robotell { path, baud } => write!(f, "robotell://{path}?baud={baud}"),
            Self::Ch9143 { path, baud } => write!(f, "ch9143://{path}?baud={baud}"),
            Self::NanovnaV2 { path, baud } => write!(f, "nanovna2://{path}?baud={baud}"),
            Self::Modbus { path, baud, unit } => write!(f, "modbus://{path}?baud={baud}&unit={unit}"),
            Self::ModbusTcp { host, port, unit } => {
                write!(f, "modbus-tcp://{}:{port}?unit={unit}", bracket(host))
            }
            Self::Ubertooth { serial } => write!(f, "ubertooth://{}", serial.as_deref().unwrap_or("")),
            Self::Ft4232h { channel, serial } => {
                write!(f, "ft4232h://{channel}")?;
                serial.iter().try_for_each(|s| write!(f, "?serial={s}"))
            }
            Self::Fx2Logic { serial } => write!(f, "fx2logic://{}", serial.as_deref().unwrap_or("")),
            Self::CcDebugger { serial } => write!(f, "ccdebugger://{}", serial.as_deref().unwrap_or("")),
            Self::Rtlsdr { serial } => write!(f, "rtlsdr://{}", serial.as_deref().unwrap_or("")),
            Self::Fnb58 { serial } => write!(f, "fnb58://{}", serial.as_deref().unwrap_or("")),
            Self::Saleae { id, port } => {
                write!(f, "saleae://{}", id.as_deref().unwrap_or(""))?;
                match *port {
                    SALEAE_PORT => Ok(()),
                    port => write!(f, "?port={port}"),
                }
            }
            Self::Plugin { name } => write!(f, "plugin://{name}"),
            Self::Sim { model } => write!(f, "sim://{model}"),
        }
    }
}

/// A serial port as an address may name it: a device node under `/dev` or a
/// Windows COM port. Anything else (a regular file, a path that climbs out of
/// `/dev`) is refused before it is opened.
fn device_path(path: &str) -> std::result::Result<String, &'static str> {
    const WHY: &str = "a serial port is a device such as /dev/ttyACM0 or COM7";
    if let Some(below) = path.strip_prefix("/dev/") {
        let plain = below
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
        let printable = path
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '?' | '#' | '\\'));
        return if plain && printable {
            Ok(path.to_owned())
        } else {
            Err(WHY)
        };
    }
    let upper = path.to_ascii_uppercase();
    let number = upper.strip_prefix("COM").and_then(|n| n.parse::<u16>().ok());
    match number {
        Some(n) if n > 0 && format!("COM{n}") == upper => Ok(upper),
        _ => Err(WHY),
    }
}

impl Address {
    /// The host a network address names.
    pub fn host(&self) -> Option<&str> {
        match self {
            Self::Tcp { host, .. }
            | Self::Hislip { host, .. }
            | Self::Vxi11 { host, .. }
            | Self::ModbusTcp { host, .. } => Some(host),
            // The usual port is Logic 2's; any other could be anything that runs here.
            Self::Saleae { port, .. } if *port != SALEAE_PORT => Some("127.0.0.1"),
            _ => None,
        }
    }

    /// The serial port a serial-style address names.
    pub fn port_path(&self) -> Option<&str> {
        match self {
            Self::Serial { path, .. }
            | Self::Modbus { path, .. }
            | Self::Shell { path, .. }
            | Self::NanovnaV2 { path, .. }
            | Self::Bpio2 { path }
            | Self::Dps150 { path }
            | Self::Weact { path }
            | Self::Ch9143 { path, .. }
            | Self::Robotell { path, .. } => Some(path),
            _ => None,
        }
    }
}

/// Serial ports that are USB adapters or USB instruments plugged into this computer.
pub fn usb_serial_ports() -> Vec<String> {
    tokio_serial::available_ports()
        .unwrap_or_default()
        .into_iter()
        .filter(|port| matches!(port.port_type, tokio_serial::SerialPortType::UsbPort(_)))
        .map(|port| port.port_name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn robotell_and_ch9143_addresses() {
        assert_eq!(
            parse_ok("robotell://COM20").to_string(),
            "robotell://COM20?baud=115200"
        );
        assert_eq!(parse_ok("robotell://COM20").port_path(), Some("COM20"));
        assert_eq!(
            parse_ok("ch9143://COM21").to_string(),
            "ch9143://COM21?baud=115200"
        );
        let slow = parse_ok("ch9143:///dev/ttyACM0?baud=9600");
        assert_eq!(
            (slow.port_path(), slow.to_string().as_str()),
            (Some("/dev/ttyACM0"), "ch9143:///dev/ttyACM0?baud=9600")
        );
    }

    #[test]
    fn vendor_usb_addresses() {
        for url in [
            "rtlsdr://",
            "rtlsdr://00000001",
            "fx2logic://",
            "ccdebugger://",
            "ccdebugger://0100",
        ] {
            assert_eq!(parse_ok(url).to_string(), url);
        }
        assert!(Address::parse("rtlsdr://a/b").is_err());
    }

    #[test]
    fn ft4232h_addresses() {
        for url in ["ft4232h://A", "ft4232h://D?serial=FT4ABC12"] {
            assert_eq!(parse_ok(url).to_string(), url);
        }
        assert_eq!(parse_ok("ft4232h://b").to_string(), "ft4232h://B");
        for bad in ["", "E", "AB", "A?serial=", "A?serial=a&b", "COM16"] {
            assert!(Address::parse(&format!("ft4232h://{bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn weact_addresses() {
        assert_eq!(parse_ok("weact://COM15").to_string(), "weact://COM15");
        assert_eq!(parse_ok("weact:///dev/ttyACM0").port_path(), Some("/dev/ttyACM0"));
        assert!(Address::parse("weact://COM15?baud=9600").is_err());
    }

    fn parse_ok(text: &str) -> Address {
        Address::parse(text).unwrap()
    }

    #[test]
    fn dps150_addresses() {
        for path in ["COM12", "/dev/ttyACM0"] {
            let url = format!("dps150://{path}");
            assert_eq!(Address::parse(&url).unwrap().to_string(), url);
            assert_eq!(Address::parse(&url).unwrap().port_path(), Some(path));
        }
        for bad in ["", "COM0", "COM3?baud=9600", "host:1"] {
            assert!(Address::parse(&format!("dps150://{bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn bpio_addresses() {
        for path in ["COM12", "/dev/ttyACM1", "/dev/cu.usbmodem123"] {
            let url = format!("bpio2://{path}");
            assert_eq!(Address::parse(&url).unwrap().to_string(), url);
        }
        for bad in [
            "",
            "COM0",
            "COM1?baud=0",
            "host:123",
            "/dev/../etc",
            "/dev/",
            "COM2#x",
        ] {
            assert!(Address::parse(&format!("bpio2://{bad}")).is_err());
        }
    }

    #[test]
    fn parses_addresses() {
        let parse = |s| Address::parse(s).unwrap();
        assert_eq!(
            parse("tcp://192.168.1.50:5555"),
            Address::Tcp {
                host: "192.168.1.50".into(),
                port: 5555
            }
        );
        assert_eq!(
            parse("tcp://scope.local"),
            Address::Tcp {
                host: "scope.local".into(),
                port: DEFAULT_SCPI_PORT
            }
        );
        assert_eq!(
            parse("tcp://[fe80::1]:5025"),
            Address::Tcp {
                host: "fe80::1".into(),
                port: 5025
            }
        );
        assert_eq!(parse("sim://DMM"), Address::Sim { model: "dmm".into() });
        assert_eq!(
            parse("hislip://scope.local"),
            Address::Hislip {
                host: "scope.local".into(),
                port: 4880,
                sub_address: "hislip0".into()
            }
        );
        assert_eq!(
            parse("hislip://[fe80::1]:4881/hislip1"),
            Address::Hislip {
                host: "fe80::1".into(),
                port: 4881,
                sub_address: "hislip1".into()
            }
        );
        assert_eq!(
            parse("vxi11://192.168.1.60"),
            Address::Vxi11 {
                host: "192.168.1.60".into(),
                port: 111,
                device: "inst0".into()
            }
        );
        assert_eq!(
            parse("vxi11://192.168.1.60/gpib0,5"),
            Address::Vxi11 {
                host: "192.168.1.60".into(),
                port: 111,
                device: "gpib0,5".into()
            }
        );
        assert_eq!(
            parse("usbtmc://1AB1:04CE/DS1ZA1"),
            Address::Usbtmc {
                vendor: 0x1ab1,
                product: 0x04ce,
                serial: Some("DS1ZA1".into())
            }
        );
        assert_eq!(
            parse("serial:///dev/ttyUSB0"),
            Address::Serial {
                path: "/dev/ttyUSB0".into(),
                baud: DEFAULT_BAUD
            }
        );
        assert_eq!(
            parse("serial://COM3?baud=115200"),
            Address::Serial {
                path: "COM3".into(),
                baud: 115_200
            }
        );
    }

    #[test]
    fn non_scpi_addresses_have_usb_serial_defaults() {
        let parse = |s| Address::parse(s).unwrap();
        assert_eq!(
            parse("modbus:///dev/ttyUSB0"),
            Address::Modbus {
                path: "/dev/ttyUSB0".into(),
                baud: 115_200,
                unit: 1
            }
        );
        assert_eq!(
            parse("modbus-tcp://plc.local?unit=7"),
            Address::ModbusTcp {
                host: "plc.local".into(),
                port: 502,
                unit: 7
            }
        );
        assert_eq!(parse("ubertooth://"), Address::Ubertooth { serial: None });
        assert_eq!(parse("ubertooth://").to_string(), "ubertooth://");
        assert_eq!(
            parse("ubertooth://0A1b"),
            Address::Ubertooth {
                serial: Some("0A1b".into())
            }
        );
        assert_eq!(parse("ubertooth://0A1b").to_string(), "ubertooth://0A1b");
        assert!(Address::parse("ubertooth://a/b").is_err());
        assert_eq!(parse("fnb58://"), Address::Fnb58 { serial: None });
        assert_eq!(parse("fnb58://0C9D66AD3C64").to_string(), "fnb58://0C9D66AD3C64");
        for (text, id, port) in [
            ("saleae://", None, SALEAE_PORT),
            ("saleae://F4241", Some("F4241"), SALEAE_PORT),
            ("saleae://F4241?port=10500", Some("F4241"), 10500),
            ("saleae://?port=10500", None, 10500),
        ] {
            let address = parse(text);
            let id = id.map(String::from);
            assert_eq!(address, Address::Saleae { id, port });
            assert_eq!(address.to_string(), text);
            // Another port than Logic 2's needs the operator's word.
            assert_eq!(address.host().is_some(), port != SALEAE_PORT, "{text}");
        }
        for bad in [
            "saleae://a-b",
            "saleae://x?port=0",
            "saleae://x?host=1.2.3.4",
            "saleae://10.0.0.5",
        ] {
            assert!(Address::parse(bad).is_err(), "{bad}");
        }
        assert!(Address::parse("fnb58://COM13").is_ok() && Address::parse("fnb58://a&b").is_err());
        assert_eq!(
            parse("nanovna2:///dev/ttyACM0"),
            Address::NanovnaV2 {
                path: "/dev/ttyACM0".into(),
                baud: 115_200
            }
        );
        assert_eq!(
            parse("nanovna2:///dev/ttyACM0").to_string(),
            "nanovna2:///dev/ttyACM0?baud=115200"
        );
        assert_eq!(
            parse("shell://COM7"),
            Address::Shell {
                path: "COM7".into(),
                baud: 115_200
            }
        );
        assert_eq!(
            parse("plugin://my_bridge-2"),
            Address::Plugin {
                name: "my_bridge-2".into()
            }
        );
    }

    #[test]
    fn rejects_bad_addresses() {
        for bad in [
            "192.168.1.50",
            "tcp://",
            "tcp://host:port",
            "usb://1ab1:04ce",
            "hislip://",
            "hislip://host:port",
            "hislip://host/sub address",
            "vxi11:///inst0",
            "vxi11://host/inst0/extra",
            "usbtmc://1ab1",
            "usbtmc://xyz:04ce",
            "usbtmc://1ab1:04ce:01",
            "serial://?baud=9600",
            "serial:///etc/passwd",
            "serial://notes.txt",
            "serial:///dev/../etc/passwd",
            "serial:///dev/./ttyUSB0",
            "serial:///dev//ttyUSB0",
            "serial:///dev/",
            "shell:///tmp/pipe",
            "nanovna2://./ttyACM0",
            "modbus:///home/user/file?unit=1",
            "serial://COM0",
            "serial://COM1x",
            "serial:///dev/tty USB0",
            "serial:///dev/ttyUSB0?baud=fast",
            "serial:///dev/ttyUSB0?parity=even",
            "serial:///dev/ttyUSB0?unit=2",
            "modbus:///dev/ttyUSB0?unit=0",
            "modbus:///dev/ttyUSB0?unit=300",
            "modbus-tcp://host?baud=9600",
            "modbus-tcp://?unit=1",
            "plugin://../bin/sh",
            "plugin://my plugin",
        ] {
            assert!(Address::parse(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn display_round_trips() {
        for s in [
            "tcp://10.0.0.2:5025",
            "tcp://[fe80::1]:5025",
            "hislip://10.0.0.2:4880/hislip0",
            "hislip://[fe80::1]:4880/hislip0",
            "vxi11://10.0.0.2:111/inst0",
            "vxi11://10.0.0.2:111/gpib0,5",
            "sim://dmm",
            "usbtmc://1ab1:04ce",
            "usbtmc://1ab1:04ce/DS1ZA170000000",
            "serial:///dev/ttyUSB0?baud=115200",
            "serial://COM3?baud=9600",
            "shell:///dev/ttyACM0?baud=115200",
            "modbus:///dev/ttyUSB0?baud=115200&unit=1",
            "modbus-tcp://10.0.0.9:502?unit=3",
            "plugin://bench-load",
        ] {
            assert_eq!(Address::parse(s).unwrap().to_string(), s);
        }
    }
}
