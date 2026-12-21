//! HiSLIP (IVI-6.1): the LXI protocol that replaces VXI-11. Messages travel on
//! a synchronous TCP channel with explicit end-of-message framing; a second,
//! asynchronous channel carries out-of-band control.
//!
//! Implemented: session setup, maximum message size negotiation, writes and
//! reads in synchronized mode. Not implemented: locking, service requests,
//! device clear, remote/local control, and the encryption added in HiSLIP 2.0.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::{block, Transport};

pub const DEFAULT_PORT: u16 = 4880;
pub const DEFAULT_SUB_ADDRESS: &str = "hislip0";
pub const HEADER_LEN: usize = 16;
/// The largest message we tell the server it may send us in one piece.
pub const MAX_MESSAGE: u64 = 1 << 20;
/// The client's first message id; it grows by two with every message sent.
pub const FIRST_MESSAGE_ID: u32 = 0xffff_ff00;
const PROTOCOL_VERSION: u32 = 0x0100;
/// Two characters identifying the client implementation.
const VENDOR_ID: u32 = u16::from_be_bytes(*b"hm") as u32;
const SETUP_TIMEOUT: Duration = Duration::from_secs(5);

pub mod message {
    pub const INITIALIZE: u8 = 0;
    pub const INITIALIZE_RESPONSE: u8 = 1;
    pub const FATAL_ERROR: u8 = 2;
    pub const ERROR: u8 = 3;
    pub const DATA: u8 = 6;
    pub const DATA_END: u8 = 7;
    pub const INTERRUPTED: u8 = 13;
    pub const ASYNC_MAXIMUM_MESSAGE_SIZE: u8 = 15;
    pub const ASYNC_MAXIMUM_MESSAGE_SIZE_RESPONSE: u8 = 16;
    pub const ASYNC_INITIALIZE: u8 = 17;
    pub const ASYNC_INITIALIZE_RESPONSE: u8 = 18;
}

/// One HiSLIP message header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: u8,
    pub control: u8,
    pub parameter: u32,
    pub length: u64,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut bytes = [0; HEADER_LEN];
        bytes[..2].copy_from_slice(b"HS");
        bytes[2] = self.kind;
        bytes[3] = self.control;
        bytes[4..8].copy_from_slice(&self.parameter.to_be_bytes());
        bytes[8..].copy_from_slice(&self.length.to_be_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8; HEADER_LEN]) -> Result<Self> {
        if &bytes[..2] != b"HS" {
            return Err(Error::Protocol(
                "not a HiSLIP message (bad prologue); is this a HiSLIP port?".into(),
            ));
        }
        Ok(Self {
            kind: bytes[2],
            control: bytes[3],
            parameter: u32::from_be_bytes(bytes[4..8].try_into().expect("4 bytes")),
            length: u64::from_be_bytes(bytes[8..].try_into().expect("8 bytes")),
        })
    }
}

/// A complete message: header plus payload.
pub fn encode(kind: u8, control: u8, parameter: u32, payload: &[u8]) -> Vec<u8> {
    let header = Header {
        kind,
        control,
        parameter,
        length: payload.len() as u64,
    };
    let mut bytes = header.encode().to_vec();
    bytes.extend_from_slice(payload);
    bytes
}

fn io(what: &str, e: std::io::Error) -> Error {
    Error::Transport(format!("HiSLIP {what} failed: {e}"))
}

/// One TCP connection with a receive buffer, so that a read abandoned on a
/// timeout loses no bytes and the next read continues where it stopped.
struct Channel {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl Channel {
    async fn open(host: &str, port: u16) -> Result<Self> {
        let stream = TcpStream::connect((host, port))
            .await
            .map_err(|e| Error::Transport(format!("cannot connect to {host}:{port}: {e}")))?;
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream,
            buffer: Vec::new(),
        })
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        self.stream.write_all(bytes).await.map_err(|e| io("write", e))
    }

    /// Receive the next message. Cancel safe.
    async fn receive(&mut self) -> Result<(Header, Vec<u8>)> {
        loop {
            if self.buffer.len() >= HEADER_LEN {
                let header = Header::decode(self.buffer[..HEADER_LEN].try_into().expect("16 bytes"))?;
                if header.length > block::MAX_BLOCK as u64 {
                    return Err(Error::Protocol(format!(
                        "HiSLIP message of {} bytes exceeds the {} byte limit",
                        header.length,
                        block::MAX_BLOCK
                    )));
                }
                let total = HEADER_LEN + header.length as usize;
                if self.buffer.len() >= total {
                    let payload = self.buffer[HEADER_LEN..total].to_vec();
                    self.buffer.drain(..total);
                    return Ok((header, payload));
                }
            }
            let read = self
                .stream
                .read_buf(&mut self.buffer)
                .await
                .map_err(|e| io("read", e))?;
            if read == 0 {
                return Err(Error::Transport(
                    "the instrument closed the HiSLIP connection".into(),
                ));
            }
        }
    }

    /// Receive a message that must be of one kind (session setup).
    async fn expect(&mut self, kind: u8, what: &str) -> Result<(Header, Vec<u8>)> {
        let (header, payload) = tokio::time::timeout(SETUP_TIMEOUT, self.receive())
            .await
            .map_err(|_| Error::Timeout(SETUP_TIMEOUT.as_millis() as u64))??;
        match header.kind {
            k if k == kind => Ok((header, payload)),
            message::FATAL_ERROR | message::ERROR => Err(refusal(&header, &payload)),
            other => Err(Error::Protocol(format!(
                "HiSLIP {what}: expected message type {kind}, got {other}"
            ))),
        }
    }
}

fn refusal(header: &Header, payload: &[u8]) -> Error {
    let text = String::from_utf8_lossy(payload);
    let fatal = if header.kind == message::FATAL_ERROR {
        "fatal "
    } else {
        ""
    };
    Error::Protocol(format!(
        "the instrument reported a {fatal}HiSLIP error (code {}): {}",
        header.control,
        if text.trim().is_empty() {
            "no details"
        } else {
            text.trim()
        }
    ))
}

pub struct HislipTransport {
    sync: Channel,
    /// Kept open for the session's lifetime; the instrument requires it.
    _control: Channel,
    next_id: u32,
    /// The id of the message that ended our last write; its response carries it.
    awaited_id: u32,
    /// The largest message the instrument accepts.
    max_send: usize,
    /// Whether a response was fully read since the last write.
    response_read: bool,
    /// The part of the awaited response that has arrived. Kept here so that a
    /// wait cut short by the timeout does not turn its tail into a whole message.
    partial: Vec<u8>,
}

impl HislipTransport {
    pub async fn connect(host: &str, port: u16, sub_address: &str) -> Result<Self> {
        let mut sync = Channel::open(host, port).await?;
        sync.send(&encode(
            message::INITIALIZE,
            0,
            (PROTOCOL_VERSION << 16) | VENDOR_ID,
            sub_address.as_bytes(),
        ))
        .await?;
        let (response, _) = sync
            .expect(message::INITIALIZE_RESPONSE, "initialization")
            .await?;
        let session = response.parameter & 0xFFFF;

        let mut control = Channel::open(host, port).await?;
        control
            .send(&encode(message::ASYNC_INITIALIZE, 0, session, &[]))
            .await?;
        control
            .expect(message::ASYNC_INITIALIZE_RESPONSE, "asynchronous initialization")
            .await?;
        control
            .send(&encode(
                message::ASYNC_MAXIMUM_MESSAGE_SIZE,
                0,
                0,
                &MAX_MESSAGE.to_be_bytes(),
            ))
            .await?;
        let (_, size) = control
            .expect(
                message::ASYNC_MAXIMUM_MESSAGE_SIZE_RESPONSE,
                "message size negotiation",
            )
            .await?;
        let server_max = <[u8; 8]>::try_from(size.as_slice())
            .map(u64::from_be_bytes)
            .map_err(|_| Error::Protocol("HiSLIP maximum message size response is malformed".into()))?;

        Ok(Self {
            sync,
            _control: control,
            next_id: FIRST_MESSAGE_ID,
            awaited_id: FIRST_MESSAGE_ID,
            max_send: server_max.clamp(64, MAX_MESSAGE) as usize,
            response_read: false,
            partial: Vec::new(),
        })
    }

    async fn read_raw(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let (sync, data, awaited_id) = (&mut self.sync, &mut self.partial, self.awaited_id);
        let receive = async {
            loop {
                let (header, payload) = sync.receive().await?;
                match header.kind {
                    message::DATA => data.extend_from_slice(&payload),
                    // A response to an earlier query that we stopped waiting for.
                    message::DATA_END if header.parameter != awaited_id => data.clear(),
                    message::DATA_END => {
                        data.extend_from_slice(&payload);
                        return Ok(std::mem::take(data));
                    }
                    message::INTERRUPTED => data.clear(),
                    message::FATAL_ERROR | message::ERROR => return Err(refusal(&header, &payload)),
                    _ => {}
                }
                if data.len() > block::MAX_BLOCK {
                    data.clear();
                    return Err(Error::Protocol("HiSLIP response exceeds the size limit".into()));
                }
            }
        };
        let data = tokio::time::timeout(timeout, receive)
            .await
            .map_err(|_| Error::Timeout(timeout.as_millis() as u64))??;
        self.response_read = true;
        Ok(data)
    }
}

#[async_trait]
impl Transport for HislipTransport {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let control = u8::from(self.response_read);
        self.response_read = false;
        let mut chunks = message.chunks(self.max_send).peekable();
        // An empty message is still one (empty) DataEnd.
        let mut first = message.is_empty().then_some(&[][..]);
        while let Some(chunk) = first.take().or_else(|| chunks.next()) {
            let kind = if chunks.peek().is_some() {
                message::DATA
            } else {
                message::DATA_END
            };
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(2);
            self.awaited_id = id;
            self.sync.send(&encode(kind, control, id, chunk)).await?;
        }
        Ok(())
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let mut data = self.read_raw(timeout).await?;
        while matches!(data.last(), Some(b'\n' | b'\r')) {
            data.pop();
        }
        Ok(data)
    }

    async fn read_block(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        block::parse(&self.read_raw(timeout).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout_matches_the_specification() {
        // "HS", type, control code, 4-byte parameter, 8-byte payload length, all big endian.
        let bytes = encode(message::DATA_END, 1, FIRST_MESSAGE_ID, b"*IDN?");
        assert_eq!(
            bytes[..HEADER_LEN],
            [b'H', b'S', 7, 1, 0xff, 0xff, 0xff, 0x00, 0, 0, 0, 0, 0, 0, 0, 5]
        );
        assert_eq!(&bytes[HEADER_LEN..], b"*IDN?");
        let header = Header::decode(bytes[..HEADER_LEN].try_into().unwrap()).unwrap();
        assert_eq!(
            header,
            Header {
                kind: 7,
                control: 1,
                parameter: FIRST_MESSAGE_ID,
                length: 5
            }
        );
        assert!(Header::decode(b"GET / HTTP/1.1\r\n").is_err());
    }

    #[test]
    fn initialize_carries_version_and_vendor() {
        let parameter = (PROTOCOL_VERSION << 16) | VENDOR_ID;
        assert_eq!(parameter.to_be_bytes(), [1, 0, b'h', b'm']);
    }
}
