//! Transports move messages to and from an instrument. They know nothing
//! about what the bytes mean.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

/// Default raw SCPI socket port (vendor-specific; 5025 is the common one).
pub const DEFAULT_SCPI_PORT: u16 = 5025;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound for one text response, to survive a device that never sends a terminator.
const MAX_MESSAGE: usize = 1 << 20;

/// A message-oriented connection to one instrument.
///
/// M0 covers newline-terminated text messages. Binary block transfers
/// (waveforms, screenshots) will extend this trait in M1.
#[async_trait]
pub trait Transport: Send {
    /// Send one message. The transport appends its terminator.
    async fn write_message(&mut self, message: &[u8]) -> Result<()>;
    /// Receive one message, terminator stripped.
    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>>;
}

/// Where a device lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    /// Raw SCPI over a TCP socket: `tcp://host[:port]`.
    Tcp { host: String, port: u16 },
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
            "sim" => Ok(Self::Sim {
                model: rest.to_ascii_lowercase(),
            }),
            other => Err(bad(&format!(
                "unsupported scheme {other:?} (supported: tcp, sim)"
            ))),
        }
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp { host, port } if host.contains(':') => write!(f, "tcp://[{host}]:{port}"),
            Self::Tcp { host, port } => write!(f, "tcp://{host}:{port}"),
            Self::Sim { model } => write!(f, "sim://{model}"),
        }
    }
}

/// Newline-terminated messages over a TCP socket.
pub struct TcpTransport {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl TcpTransport {
    pub async fn connect(host: &str, port: u16) -> Result<Self> {
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
            .await
            .map_err(|_| Error::Timeout(CONNECT_TIMEOUT.as_millis() as u64))?
            .map_err(|e| Error::Transport(format!("cannot connect to {host}:{port}: {e}")))?;
        // Instrument traffic is small request/response messages; do not batch them.
        stream.set_nodelay(true).ok();
        let (r, w) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(r),
            writer: w,
        })
    }
}

#[async_trait]
impl Transport for TcpTransport {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let mut buf = Vec::with_capacity(message.len() + 1);
        buf.extend_from_slice(message);
        buf.push(b'\n');
        self.writer
            .write_all(&buf)
            .await
            .map_err(|e| Error::Transport(format!("write failed: {e}")))
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        let read = async {
            loop {
                let chunk = self.reader.fill_buf().await?;
                if chunk.is_empty() {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
                    Some(i) => (i + 1, true),
                    None => (chunk.len(), false),
                };
                buf.extend_from_slice(&chunk[..take]);
                self.reader.consume(take);
                if done || buf.len() > MAX_MESSAGE {
                    return Ok::<_, std::io::Error>(());
                }
            }
        };
        match tokio::time::timeout(timeout, read).await {
            Err(_) => Err(Error::Timeout(timeout.as_millis() as u64)),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                Err(Error::Transport("connection closed by the instrument".into()))
            }
            Ok(Err(e)) => Err(Error::Transport(format!("read failed: {e}"))),
            Ok(Ok(())) => {
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                Ok(buf)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_addresses() {
        assert_eq!(
            Address::parse("tcp://192.168.1.50:5555").unwrap(),
            Address::Tcp {
                host: "192.168.1.50".into(),
                port: 5555
            }
        );
        assert_eq!(
            Address::parse("tcp://scope.local").unwrap(),
            Address::Tcp {
                host: "scope.local".into(),
                port: DEFAULT_SCPI_PORT
            }
        );
        assert_eq!(
            Address::parse("tcp://[fe80::1]:5025").unwrap(),
            Address::Tcp {
                host: "fe80::1".into(),
                port: 5025
            }
        );
        assert_eq!(
            Address::parse("sim://DMM").unwrap(),
            Address::Sim { model: "dmm".into() }
        );
    }

    #[test]
    fn rejects_bad_addresses() {
        for bad in ["192.168.1.50", "tcp://", "tcp://host:port", "usb://1ab1:04ce"] {
            assert!(Address::parse(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn display_round_trips() {
        for s in ["tcp://10.0.0.2:5025", "tcp://[fe80::1]:5025", "sim://dmm"] {
            assert_eq!(Address::parse(s).unwrap().to_string(), s);
        }
    }
}
