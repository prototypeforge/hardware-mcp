//! VXI-11: instrument control over ONC RPC, the older LXI protocol that many
//! instruments still offer. The portmapper on port 111 tells us where the
//! instrument's core channel listens; messages then go through `device_write`
//! and `device_read` calls on a link to one logical device (usually `inst0`).
//!
//! Implemented: link creation, write, read. Not implemented: the abort and
//! interrupt channels, locking, triggers, status byte, remote/local.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use crate::{block, Transport};

pub const PORTMAP_PORT: u16 = 111;
pub const DEFAULT_DEVICE: &str = "inst0";

pub const PORTMAP_PROGRAM: u32 = 100_000;
pub const PORTMAP_VERSION: u32 = 2;
pub const PORTMAP_GETPORT: u32 = 3;
pub const CORE_PROGRAM: u32 = 0x0607AF;
pub const CORE_VERSION: u32 = 1;
pub const CREATE_LINK: u32 = 10;
pub const DEVICE_WRITE: u32 = 11;
pub const DEVICE_READ: u32 = 12;
pub const DESTROY_LINK: u32 = 23;

/// `device_write` flag: this chunk ends the message.
pub const FLAG_END: u32 = 0x08;
/// `device_read` reasons: why the instrument stopped sending.
pub const REASON_REQCNT: u32 = 0x01;
pub const REASON_CHR: u32 = 0x02;
pub const REASON_END: u32 = 0x04;
pub const ERROR_IO_TIMEOUT: u32 = 15;

const IPPROTO_TCP: u32 = 6;
const LAST_FRAGMENT: u32 = 0x8000_0000;
const READ_REQUEST: u32 = 1 << 20;
const SETUP_TIMEOUT: Duration = Duration::from_secs(5);
/// How much longer than the instrument's own timeout we wait for its answer.
const GRACE: Duration = Duration::from_secs(2);

/// XDR encoding: everything is a multiple of four bytes, big endian.
#[derive(Debug, Default, Clone)]
pub struct Xdr(pub Vec<u8>);

impl Xdr {
    pub fn u32(mut self, value: u32) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn opaque(mut self, data: &[u8]) -> Self {
        self = self.u32(data.len() as u32);
        self.0.extend_from_slice(data);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
        self
    }
}

/// Reads XDR values from a reply.
pub struct Reader<'a>(pub &'a [u8]);

impl Reader<'_> {
    pub fn u32(&mut self) -> Result<u32> {
        let (head, rest) = self
            .0
            .split_first_chunk::<4>()
            .ok_or_else(|| Error::Protocol("RPC reply is shorter than expected".into()))?;
        self.0 = rest;
        Ok(u32::from_be_bytes(*head))
    }

    pub fn opaque(&mut self) -> Result<Vec<u8>> {
        let length = self.u32()? as usize;
        let padded = length.next_multiple_of(4);
        if self.0.len() < length {
            return Err(Error::Protocol("RPC reply is shorter than expected".into()));
        }
        let data = self.0[..length].to_vec();
        self.0 = &self.0[padded.min(self.0.len())..];
        Ok(data)
    }
}

/// An RPC call message with record marking, ready for the wire.
pub fn encode_call(xid: u32, program: u32, version: u32, procedure: u32, args: &[u8]) -> Vec<u8> {
    let body = Xdr::default()
        .u32(xid)
        .u32(0) // call
        .u32(2) // RPC version
        .u32(program)
        .u32(version)
        .u32(procedure)
        .u32(0) // no credentials
        .u32(0)
        .u32(0) // no verifier
        .u32(0);
    let mut record = (LAST_FRAGMENT | (body.0.len() + args.len()) as u32)
        .to_be_bytes()
        .to_vec();
    record.extend_from_slice(&body.0);
    record.extend_from_slice(args);
    record
}

/// Check an RPC reply's envelope and return the procedure's results.
pub fn decode_reply(record: &[u8], xid: u32) -> Result<&[u8]> {
    let bad = |why: &str| Error::Protocol(format!("RPC reply: {why}"));
    let mut reader = Reader(record);
    if reader.u32()? != xid {
        return Err(bad("answers a different call"));
    }
    if reader.u32()? != 1 {
        return Err(bad("is not a reply"));
    }
    if reader.u32()? != 0 {
        return Err(bad("the call was denied"));
    }
    reader.u32()?; // verifier flavor
    reader.opaque()?;
    match reader.u32()? {
        0 => Ok(reader.0),
        1 => Err(bad("the program is not available")),
        2 => Err(bad("the program version is not supported")),
        3 => Err(bad("the procedure is not available")),
        4 => Err(bad("the arguments could not be decoded")),
        _ => Err(bad("the call failed")),
    }
}

fn device_error(code: u32, what: &str) -> Error {
    let meaning = match code {
        1 => "syntax error",
        3 => "device not accessible",
        4 => "invalid link identifier",
        5 => "parameter error",
        6 => "channel not established",
        8 => "operation not supported",
        9 => "out of resources",
        11 => "device locked by another link",
        12 => "no lock held by this link",
        15 => "I/O timeout",
        17 => "I/O error",
        21 => "invalid address",
        23 => "abort",
        29 => "channel already established",
        _ => "unknown error",
    };
    Error::Transport(format!("VXI-11 {what} failed: {meaning} (error {code})"))
}

struct Rpc {
    stream: TcpStream,
    xid: u32,
    /// Set when a reply was abandoned mid-way; the stream is then out of step.
    broken: bool,
}

impl Rpc {
    async fn open(host: &str, port: u16) -> Result<Self> {
        let stream = tokio::time::timeout(SETUP_TIMEOUT, TcpStream::connect((host, port)))
            .await
            .map_err(|_| Error::Timeout(SETUP_TIMEOUT.as_millis() as u64))?
            .map_err(|e| Error::Transport(format!("cannot connect to {host}:{port}: {e}")))?;
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream,
            xid: 0x6877_0000,
            broken: false,
        })
    }

    async fn call(
        &mut self,
        program: u32,
        version: u32,
        procedure: u32,
        args: Xdr,
        wait: Duration,
    ) -> Result<Vec<u8>> {
        if self.broken {
            return Err(Error::Transport(
                "the VXI-11 connection lost its place after a timeout; disconnect and connect again".into(),
            ));
        }
        self.xid = self.xid.wrapping_add(1);
        let xid = self.xid;
        let io = |e: std::io::Error| Error::Transport(format!("VXI-11 connection failed: {e}"));
        crate::write_all_within(
            &mut self.stream,
            &encode_call(xid, program, version, procedure, &args.0),
        )
        .await
        .map_err(io)?;
        let stream = &mut self.stream;
        let receive = async {
            let mut record = Vec::new();
            loop {
                let mark = stream.read_u32().await.map_err(io)?;
                let length = (mark & !LAST_FRAGMENT) as usize;
                if record.len() + length > block::MAX_BLOCK + 1024 {
                    return Err(Error::Protocol("RPC reply exceeds the size limit".into()));
                }
                let start = record.len();
                record.resize(start + length, 0);
                stream.read_exact(&mut record[start..]).await.map_err(io)?;
                if mark & LAST_FRAGMENT != 0 {
                    return Ok(record);
                }
            }
        };
        let record = match tokio::time::timeout(wait, receive).await {
            Ok(record) => record?,
            Err(_) => {
                self.broken = true;
                return Err(Error::Timeout(wait.as_millis() as u64));
            }
        };
        decode_reply(&record, xid).map(<[u8]>::to_vec)
    }
}

pub struct Vxi11Transport {
    rpc: Rpc,
    link: u32,
    /// The largest chunk the instrument accepts in one write.
    max_write: usize,
}

impl Vxi11Transport {
    /// Connect to logical device `device` on `host`, asking the portmapper on
    /// `portmap_port` (normally [`PORTMAP_PORT`]) for the core channel.
    pub async fn connect(host: &str, portmap_port: u16, device: &str) -> Result<Self> {
        let mut portmap = Rpc::open(host, portmap_port).await?;
        let args = Xdr::default()
            .u32(CORE_PROGRAM)
            .u32(CORE_VERSION)
            .u32(IPPROTO_TCP)
            .u32(0);
        let reply = portmap
            .call(
                PORTMAP_PROGRAM,
                PORTMAP_VERSION,
                PORTMAP_GETPORT,
                args,
                SETUP_TIMEOUT,
            )
            .await?;
        let port = Reader(&reply).u32()?;
        let port = u16::try_from(port).ok().filter(|p| *p != 0).ok_or_else(|| {
            Error::Unsupported(format!(
                "{host} does not offer VXI-11 (no core channel registered)"
            ))
        })?;

        let mut rpc = Rpc::open(host, port).await?;
        let args = Xdr::default()
            .u32(std::process::id()) // client id, informational
            .u32(0) // do not lock the device
            .u32(0)
            .opaque(device.as_bytes());
        let reply = rpc
            .call(CORE_PROGRAM, CORE_VERSION, CREATE_LINK, args, SETUP_TIMEOUT)
            .await?;
        let mut reader = Reader(&reply);
        let error = reader.u32()?;
        if error != 0 {
            return Err(device_error(error, &format!("link to {device:?}")));
        }
        let link = reader.u32()?;
        reader.u32()?; // abort channel port, unused
        let max_write = reader.u32()?;
        Ok(Self {
            rpc,
            link,
            max_write: (max_write as usize).clamp(64, 1 << 20),
        })
    }

    async fn read_raw(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        // The caller hears about its own timeout, not about what was left of it.
        self.read_until_deadline(timeout).await.map_err(|e| match e {
            Error::Timeout(_) => Error::Timeout(timeout.as_millis() as u64),
            other => other,
        })
    }

    async fn read_until_deadline(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        // One deadline for the whole response, however many rounds it takes.
        let (deadline, whole) = (tokio::time::Instant::now() + timeout, timeout);
        let mut data = Vec::new();
        loop {
            let timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
            if timeout.is_zero() {
                return Err(Error::Timeout(whole.as_millis() as u64));
            }
            let millis = timeout.as_millis().clamp(1, u128::from(u32::MAX)) as u32;
            let args = Xdr::default()
                .u32(self.link)
                .u32(READ_REQUEST)
                .u32(millis)
                .u32(millis)
                .u32(0) // no flags
                .u32(0); // no termination character
            let reply = self
                .rpc
                .call(CORE_PROGRAM, CORE_VERSION, DEVICE_READ, args, timeout + GRACE)
                .await?;
            let mut reader = Reader(&reply);
            match reader.u32()? {
                0 => {}
                ERROR_IO_TIMEOUT => return Err(Error::Timeout(u64::from(millis))),
                error => return Err(device_error(error, "read")),
            }
            let reason = reader.u32()?;
            let part = reader.opaque()?;
            if part.is_empty() && reason & (REASON_END | REASON_CHR) == 0 {
                // Neither data nor an end: asking again would get the same, forever.
                return Err(Error::Protocol(
                    "VXI-11: the instrument returned no data and did not end the response".into(),
                ));
            }
            data.extend_from_slice(&part);
            if data.len() > block::MAX_BLOCK {
                return Err(Error::Protocol("VXI-11 response exceeds the size limit".into()));
            }
            if reason & (REASON_END | REASON_CHR) != 0 {
                return Ok(data);
            }
        }
    }
}

#[async_trait]
impl Transport for Vxi11Transport {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let timeout = SETUP_TIMEOUT.as_millis() as u32;
        let mut chunks = message.chunks(self.max_write).peekable();
        let mut first = message.is_empty().then_some(&[][..]);
        while let Some(chunk) = first.take().or_else(|| chunks.next()) {
            let flags = if chunks.peek().is_some() { 0 } else { FLAG_END };
            let args = Xdr::default()
                .u32(self.link)
                .u32(timeout)
                .u32(timeout)
                .u32(flags)
                .opaque(chunk);
            let reply = self
                .rpc
                .call(
                    CORE_PROGRAM,
                    CORE_VERSION,
                    DEVICE_WRITE,
                    args,
                    SETUP_TIMEOUT + GRACE,
                )
                .await?;
            let error = Reader(&reply).u32()?;
            if error != 0 {
                return Err(device_error(error, "write"));
            }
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

impl Drop for Vxi11Transport {
    fn drop(&mut self) {
        // Best effort: tell the instrument the link is gone so it frees it at once.
        if !self.rpc.broken {
            let args = Xdr::default().u32(self.link);
            let call = encode_call(
                self.rpc.xid.wrapping_add(1),
                CORE_PROGRAM,
                CORE_VERSION,
                DESTROY_LINK,
                &args.0,
            );
            let _ = self.rpc.stream.try_write(&call);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_layout_matches_onc_rpc() {
        let args = Xdr::default().u32(CORE_PROGRAM).u32(1).u32(6).u32(0);
        let call = encode_call(7, PORTMAP_PROGRAM, PORTMAP_VERSION, PORTMAP_GETPORT, &args.0);
        let words: Vec<u32> = call
            .chunks(4)
            .map(|w| u32::from_be_bytes(w.try_into().unwrap()))
            .collect();
        assert_eq!(
            words,
            [
                0x8000_0000 | 56, // last fragment, 14 words follow
                7,                // xid
                0,                // call
                2,                // RPC version
                100_000,
                2,
                3,
                0,
                0,
                0,
                0,
                0x0607AF,
                1,
                6,
                0
            ]
        );
    }

    #[test]
    fn opaque_data_is_padded_to_four_bytes() {
        assert_eq!(Xdr::default().opaque(b"inst0").0, b"\0\0\0\x05inst0\0\0\0");
        assert_eq!(Xdr::default().opaque(b"abcd").0, b"\0\0\0\x04abcd");
        assert_eq!(Xdr::default().opaque(b"").0, b"\0\0\0\0");
        let mut reader = Reader(b"\0\0\0\x05inst0\0\0\0\0\0\0\x2a");
        assert_eq!(reader.opaque().unwrap(), b"inst0");
        assert_eq!(reader.u32().unwrap(), 42);
        assert!(reader.u32().is_err());
        assert!(Reader(b"\0\0\0\x09short").opaque().is_err());
    }

    #[test]
    fn replies_are_checked_before_their_results_are_used() {
        let accepted = Xdr::default().u32(7).u32(1).u32(0).u32(0).u32(0).u32(0).u32(99);
        assert_eq!(decode_reply(&accepted.0, 7).unwrap(), 99u32.to_be_bytes());
        assert!(decode_reply(&accepted.0, 8).is_err(), "wrong xid");
        let denied = Xdr::default().u32(7).u32(1).u32(1).u32(0);
        assert!(decode_reply(&denied.0, 7).is_err());
        let unavailable = Xdr::default().u32(7).u32(1).u32(0).u32(0).u32(0).u32(1);
        assert!(decode_reply(&unavailable.0, 7).is_err());
        assert!(decode_reply(&[0, 0], 7).is_err());
    }
}
