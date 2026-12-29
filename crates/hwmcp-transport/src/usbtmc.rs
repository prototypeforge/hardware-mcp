//! USB Test & Measurement Class (USBTMC) message framing.
//!
//! This module is the protocol logic only, written against the small
//! [`BulkPipe`] trait so it can be tested without hardware. The glue to real
//! USB devices lives in [`crate::usb`].
//!
//! Every message travels in bulk transfers that start with a 12-byte header.
//! To read, the host first sends a request header on the OUT endpoint, then
//! reads the response from the IN endpoint; a long response is spread over
//! several such request/response rounds until the device flags end-of-message.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};

use crate::{block, Transport};

pub const INTERFACE_CLASS: u8 = 0xFE;
pub const INTERFACE_SUBCLASS: u8 = 0x03;

const HEADER_LEN: usize = 12;
const DEV_DEP_MSG_OUT: u8 = 1;
const REQUEST_DEV_DEP_MSG_IN: u8 = 2;
const DEV_DEP_MSG_IN: u8 = 2;
const EOM: u8 = 0x01;
/// How much we ask the device for per round. Devices send less if they wish.
const REQUEST_SIZE: u32 = 1 << 20;

/// The two bulk endpoints of a USBTMC interface.
#[async_trait]
pub trait BulkPipe: Send {
    /// Send one complete OUT transfer.
    async fn write(&mut self, data: &[u8], timeout: Duration) -> Result<()>;
    /// Receive the data of one IN transfer (possibly only part of a response).
    async fn read(&mut self, timeout: Duration) -> Result<Vec<u8>>;
    /// Make the device forget what it was asked and what it was about to send
    /// (the USBTMC request INITIATE_CLEAR).
    async fn clear(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Header + payload + zero padding to a multiple of four bytes.
pub fn encode_message(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len() + 3);
    out.extend_from_slice(&[DEV_DEP_MSG_OUT, tag, !tag, 0]);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&[EOM, 0, 0, 0]);
    out.extend_from_slice(payload);
    out.resize(out.len().next_multiple_of(4), 0);
    out
}

/// The request that allows the device to send up to `max_len` response bytes.
pub fn encode_request(tag: u8, max_len: u32) -> [u8; HEADER_LEN] {
    let len = max_len.to_le_bytes();
    [
        REQUEST_DEV_DEP_MSG_IN,
        tag,
        !tag,
        0,
        len[0],
        len[1],
        len[2],
        len[3],
        0,
        0,
        0,
        0,
    ]
}

/// A decoded response header.
#[derive(Debug, PartialEq, Eq)]
pub struct ResponseHeader {
    pub size: usize,
    pub end_of_message: bool,
}

pub fn decode_response_header(data: &[u8], expected_tag: u8) -> Result<ResponseHeader> {
    let bad = |why: &str| Error::Protocol(format!("USBTMC: {why}"));
    let header = data
        .get(..HEADER_LEN)
        .ok_or_else(|| bad("response shorter than its header"))?;
    if header[0] != DEV_DEP_MSG_IN {
        return Err(bad(&format!("unexpected message id {}", header[0])));
    }
    if header[1] != expected_tag || header[2] != !expected_tag {
        return Err(bad(&format!(
            "response tag {} does not match request tag {expected_tag}",
            header[1]
        )));
    }
    let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if size > block::MAX_BLOCK + 64 {
        return Err(bad(&format!("transfer of {size} bytes exceeds the limit")));
    }
    Ok(ResponseHeader {
        size,
        end_of_message: header[8] & EOM != 0,
    })
}

pub struct UsbtmcTransport<P> {
    pipe: P,
    tag: u8,
}

impl<P: BulkPipe> UsbtmcTransport<P> {
    pub fn new(pipe: P) -> Self {
        Self { pipe, tag: 0 }
    }

    /// Tags cycle through 1..=255; zero is reserved.
    fn next_tag(&mut self) -> u8 {
        self.tag = if self.tag == 255 { 1 } else { self.tag + 1 };
        self.tag
    }

    /// Read one whole response message, across as many transfers as it takes.
    async fn read_raw(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        // The caller hears about its own timeout, not about what was left of it.
        let error = match self.read_until_deadline(timeout).await {
            Ok(message) => return Ok(message),
            Err(Error::Timeout(_)) => Error::Timeout(timeout.as_millis() as u64),
            Err(other) => other,
        };
        // The device still holds the unanswered request, and some answer nothing
        // else until it is taken back. Not every device can clear; the failed read
        // is what the caller has to know.
        let _ = self.pipe.clear().await;
        Err(error)
    }

    async fn read_until_deadline(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        // One deadline for the whole response, however many transfers it takes.
        let (deadline, whole) = (tokio::time::Instant::now() + timeout, timeout);
        let mut message = Vec::new();
        loop {
            let timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
            if timeout.is_zero() {
                return Err(Error::Timeout(whole.as_millis() as u64));
            }
            let tag = self.next_tag();
            self.pipe
                .write(&encode_request(tag, REQUEST_SIZE), timeout)
                .await?;

            let mut data = self.pipe.read(timeout).await?;
            let header = decode_response_header(&data, tag)?;
            data.drain(..HEADER_LEN);
            // A transfer larger than one read arrives in further headerless reads.
            while data.len() < header.size {
                let more = self.pipe.read(timeout).await?;
                if more.is_empty() {
                    return Err(Error::Protocol(
                        "USBTMC: transfer ended before all its data arrived".into(),
                    ));
                }
                data.extend_from_slice(&more);
            }
            data.truncate(header.size); // drop alignment padding
            if data.is_empty() && !header.end_of_message {
                // Neither data nor an end: asking again would get the same, forever.
                return Err(Error::Protocol(
                    "USBTMC: the instrument sent an empty transfer that does not end the message".into(),
                ));
            }
            message.extend_from_slice(&data);

            if header.end_of_message {
                return Ok(message);
            }
            if message.len() > block::MAX_BLOCK + 64 {
                return Err(Error::Protocol("USBTMC: response exceeds the size limit".into()));
            }
        }
    }
}

#[async_trait]
impl<P: BulkPipe> Transport for UsbtmcTransport<P> {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let mut payload = Vec::with_capacity(message.len() + 1);
        payload.extend_from_slice(message);
        payload.push(b'\n');
        let tag = self.next_tag();
        self.pipe
            .write(&encode_message(tag, &payload), Duration::from_secs(5))
            .await
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let mut message = self.read_raw(timeout).await?;
        while matches!(message.last(), Some(b'\n' | b'\r')) {
            message.pop();
        }
        Ok(message)
    }

    async fn read_block(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        block::parse(&self.read_raw(timeout).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_framing() {
        let frame = encode_message(1, b"*IDN?\n");
        assert_eq!(&frame[..12], &[1, 1, 0xFE, 0, 6, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(&frame[12..18], b"*IDN?\n");
        assert_eq!(frame.len(), 20, "padded to a multiple of four");
        assert_eq!(&frame[18..], &[0, 0]);
        assert_eq!(encode_message(7, b"ABCD").len(), 16, "no padding needed");
    }

    #[test]
    fn request_framing() {
        assert_eq!(
            encode_request(2, 0x0001_0000),
            [2, 2, 0xFD, 0, 0, 0, 1, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn response_header() {
        let ok = [2, 5, !5, 0, 3, 0, 0, 0, 1, 0, 0, 0, b'a', b'b', b'c', 0];
        assert_eq!(
            decode_response_header(&ok, 5).unwrap(),
            ResponseHeader {
                size: 3,
                end_of_message: true
            }
        );
        assert!(decode_response_header(&ok, 6).is_err(), "wrong tag");
        assert!(decode_response_header(&ok[..8], 5).is_err(), "short");
        let mut wrong_id = ok;
        wrong_id[0] = 1;
        assert!(decode_response_header(&wrong_id, 5).is_err());
        let mut bad_inverse = ok;
        bad_inverse[2] = 0;
        assert!(decode_response_header(&bad_inverse, 5).is_err());
    }
}
