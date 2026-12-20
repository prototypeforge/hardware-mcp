//! Transports move messages to and from an instrument. They know nothing
//! about what the bytes mean.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};

pub mod block;
mod stream;
#[cfg(feature = "usb")]
pub mod usb;
pub mod usbtmc;

pub use stream::{SerialTransport, StreamTransport, TcpTransport};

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
}

/// Where a device lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    /// Raw SCPI over a TCP socket: `tcp://host[:port]`.
    Tcp { host: String, port: u16 },
    /// USB Test & Measurement Class device: `usbtmc://vid:pid[/serial]`, ids in hex.
    Usbtmc {
        vendor: u16,
        product: u16,
        serial: Option<String>,
    },
    /// Serial port: `serial:///dev/ttyUSB0?baud=115200` or `serial://COM3`. 8 data bits, no parity, 1 stop bit.
    Serial { path: String, baud: u32 },
    /// Built-in simulated instrument: `sim://dmm`.
    Sim { model: String },
}

impl Address {
    pub fn parse(s: &str) -> Result<Self> {
        let bad = |why: &str| Error::InvalidAddress(format!("{s:?}: {why}"));
        let (scheme, rest) = s
            .trim()
            .split_once("://")
            .ok_or_else(|| bad("expected scheme://, for example tcp://192.168.1.50:5025 or sim://dmm"))?;
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            return Err(bad("missing host or model"));
        }
        match scheme.to_ascii_lowercase().as_str() {
            "tcp" => {
                // Bracketed IPv6 literals keep their colons: tcp://[fe80::1]:5025
                let (host, port) = match rest.rsplit_once(':') {
                    Some((h, p)) if !p.contains(']') => (h, p.parse().map_err(|_| bad("invalid port"))?),
                    _ => (rest, DEFAULT_SCPI_PORT),
                };
                let host = host.trim_start_matches('[').trim_end_matches(']');
                if host.is_empty() {
                    return Err(bad("missing host"));
                }
                Ok(Self::Tcp {
                    host: host.to_string(),
                    port,
                })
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
                let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
                let mut baud = DEFAULT_BAUD;
                for pair in query.split('&').filter(|p| !p.is_empty()) {
                    match pair.split_once('=') {
                        Some(("baud", value)) => {
                            baud = value.parse().map_err(|_| bad("invalid baud rate"))?
                        }
                        _ => return Err(bad(&format!("unknown serial option {pair:?} (supported: baud)"))),
                    }
                }
                if path.is_empty() {
                    return Err(bad("missing serial port"));
                }
                Ok(Self::Serial {
                    path: path.to_string(),
                    baud,
                })
            }
            "sim" => Ok(Self::Sim {
                model: rest.to_ascii_lowercase(),
            }),
            other => Err(bad(&format!(
                "unsupported scheme {other:?} (supported: tcp, usbtmc, serial, sim)"
            ))),
        }
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp { host, port } if host.contains(':') => write!(f, "tcp://[{host}]:{port}"),
            Self::Tcp { host, port } => write!(f, "tcp://{host}:{port}"),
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
            Self::Sim { model } => write!(f, "sim://{model}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn rejects_bad_addresses() {
        for bad in [
            "192.168.1.50",
            "tcp://",
            "tcp://host:port",
            "usb://1ab1:04ce",
            "usbtmc://1ab1",
            "usbtmc://xyz:04ce",
            "usbtmc://1ab1:04ce:01",
            "serial://?baud=9600",
            "serial:///dev/ttyUSB0?baud=fast",
            "serial:///dev/ttyUSB0?parity=even",
        ] {
            assert!(Address::parse(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn display_round_trips() {
        for s in [
            "tcp://10.0.0.2:5025",
            "tcp://[fe80::1]:5025",
            "sim://dmm",
            "usbtmc://1ab1:04ce",
            "usbtmc://1ab1:04ce/DS1ZA170000000",
            "serial:///dev/ttyUSB0?baud=115200",
            "serial://COM3?baud=9600",
        ] {
            assert_eq!(Address::parse(s).unwrap().to_string(), s);
        }
    }
}
