//! Modbus RTU and Modbus TCP, and a façade that lets register-based
//! instruments (mostly bench power supplies and loads) be driven through the
//! same command model as SCPI instruments.
//!
//! A driver for a Modbus instrument writes its templates in a small register
//! dialect instead of SCPI:
//!
//! ```text
//! REG? 10 x100            read holding register 10, divide by 100
//! REG 8 x100 5.5          write 5.5 * 100 to holding register 8
//! REG? 1 u32              read a 32-bit value from registers 1 and 2 (high word first)
//! REG? 17 map=CV:0,CC:1   read register 17 and name its value
//! REG 18 ON               booleans: ON is 1, OFF is 0
//! IREG? 4 i16 x10         read an input register as a signed value
//! ```
//!
//! The façade answers `SYSTem:ERRor?` from its own queue, so a Modbus
//! exception or a rejected value surfaces exactly like an instrument error.

use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BoxStream, Transport};
use tokio::io::AsyncReadExt;

/// The most registers one request may read or write (Modbus application protocol, 6.3 and 6.12).
const MAX_READ: u16 = 125;
const MAX_WRITE: u16 = 123;
const READ_HOLDING: u8 = 0x03;
const READ_INPUT: u8 = 0x04;
const WRITE_SINGLE: u8 = 0x06;
const WRITE_MULTIPLE: u8 = 0x10;
/// Modbus answers within milliseconds; a second of silence means nobody is there.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1);

/// How requests are wrapped on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// Serial lines: unit address, PDU, CRC-16.
    Rtu,
    /// TCP: a seven-byte MBAP header, PDU, no checksum.
    Tcp,
}

/// CRC-16/MODBUS: polynomial 0xA001 (reflected), initial value 0xFFFF.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for byte in data {
        crc ^= u16::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xA001
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// Wrap a PDU (function code and data) for the wire.
pub fn encode_frame(framing: Framing, unit: u8, transaction: u16, pdu: &[u8]) -> Vec<u8> {
    match framing {
        Framing::Rtu => {
            let mut frame = vec![unit];
            frame.extend_from_slice(pdu);
            // The CRC travels low byte first.
            frame.extend_from_slice(&crc16(&frame).to_le_bytes());
            frame
        }
        Framing::Tcp => {
            let mut frame = transaction.to_be_bytes().to_vec();
            frame.extend_from_slice(&[0, 0]);
            frame.extend_from_slice(&(pdu.len() as u16 + 1).to_be_bytes());
            frame.push(unit);
            frame.extend_from_slice(pdu);
            frame
        }
    }
}

/// What a device says when it refuses a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exception(pub u8);

impl Exception {
    pub fn meaning(self) -> &'static str {
        match self.0 {
            1 => "illegal function",
            2 => "illegal data address",
            3 => "illegal data value",
            4 => "device failure",
            6 => "device busy",
            _ => "exception",
        }
    }
}

/// The outcome of one request: the response data, or the device's refusal.
pub type Reply = std::result::Result<Vec<u8>, Exception>;

pub struct ModbusClient {
    stream: BoxStream,
    framing: Framing,
    unit: u8,
    transaction: u16,
    timeout: Duration,
    /// A request failed mid-way; stale bytes may be waiting.
    dirty: bool,
}

impl ModbusClient {
    pub fn new(stream: BoxStream, framing: Framing, unit: u8) -> Self {
        Self {
            stream,
            framing,
            unit,
            transaction: 0,
            timeout: DEFAULT_TIMEOUT,
            dirty: false,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    async fn exchange(&mut self, pdu: &[u8]) -> Result<Reply> {
        let io = |e: std::io::Error| Error::Transport(format!("Modbus connection failed: {e}"));
        if self.dirty {
            // Throw away whatever a late or broken response left behind.
            // Until the line is quiet, but not forever: a device that never stops
            // sending is not one waiting for a request.
            let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
            let mut scrap = [0u8; 256];
            while let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(20), self.stream.read(&mut scrap)).await
            {
                if n == 0 {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(Error::Protocol(
                        "the Modbus line is not quiet: data keeps arriving that no request asked for".into(),
                    ));
                }
            }
        }
        self.dirty = true;
        self.transaction = self.transaction.wrapping_add(1);
        let (framing, unit, transaction) = (self.framing, self.unit, self.transaction);
        hwmcp_transport::write_all_within(&mut self.stream, &encode_frame(framing, unit, transaction, pdu))
            .await
            .map_err(io)?;

        let function = pdu[0];
        let stream = &mut self.stream;
        let receive = async {
            let closed = |e: std::io::Error| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => {
                    Error::Transport("the device closed the Modbus connection".into())
                }
                _ => io(e),
            };
            let mut frame = Vec::new();
            // Modbus TCP says how long the rest is; what is read must agree with it.
            let mut announced = None;
            if framing == Framing::Tcp {
                let mut header = [0u8; 7];
                stream.read_exact(&mut header).await.map_err(closed)?;
                if header[..2] != transaction.to_be_bytes() {
                    return Err(Error::Protocol(
                        "Modbus response answers a different request".into(),
                    ));
                }
                if header[2..4] != [0, 0] {
                    return Err(Error::Protocol(
                        "the response is not Modbus (its protocol identifier is not 0)".into(),
                    ));
                }
                announced = Some(usize::from(u16::from_be_bytes([header[4], header[5]])));
                frame.push(header[6]);
            } else {
                frame.push(stream.read_u8().await.map_err(closed)?);
            }
            // Function code, then a length that depends on it.
            frame.push(stream.read_u8().await.map_err(closed)?);
            let code = frame[1];
            let rest = if code & 0x80 != 0 {
                1
            } else if code == READ_HOLDING || code == READ_INPUT {
                let count = stream.read_u8().await.map_err(closed)?;
                frame.push(count);
                usize::from(count)
            } else {
                4
            };
            let checksum = if framing == Framing::Rtu { 2 } else { 0 };
            let start = frame.len();
            frame.resize(start + rest + checksum, 0);
            stream.read_exact(&mut frame[start..]).await.map_err(closed)?;
            if framing == Framing::Rtu {
                let (body, crc) = frame.split_at(frame.len() - 2);
                if crc16(body).to_le_bytes() != crc {
                    return Err(Error::Protocol("Modbus response has a bad checksum".into()));
                }
                frame.truncate(frame.len() - 2);
            }
            if announced.is_some_and(|length| length != frame.len()) {
                return Err(Error::Protocol(format!(
                    "Modbus response announces {} bytes but its function code implies {}",
                    announced.unwrap_or_default(),
                    frame.len()
                )));
            }
            Ok(frame)
        };
        let frame = tokio::time::timeout(self.timeout, receive)
            .await
            .map_err(|_| Error::Timeout(self.timeout.as_millis() as u64))??;
        if frame[0] != unit {
            return Err(Error::Protocol(format!(
                "Modbus response came from unit {}, not {unit}",
                frame[0]
            )));
        }
        self.dirty = false;
        if frame[1] == function | 0x80 {
            return Ok(Err(Exception(frame[2])));
        }
        if frame[1] != function {
            return Err(Error::Protocol(format!(
                "Modbus response has function {}, expected {function}",
                frame[1]
            )));
        }
        Ok(Ok(frame[2..].to_vec()))
    }

    /// Read `count` holding registers (or input registers) starting at `address`.
    pub async fn read(
        &mut self,
        input: bool,
        address: u16,
        count: u16,
    ) -> Result<std::result::Result<Vec<u16>, Exception>> {
        if !(1..=MAX_READ).contains(&count) {
            return Err(Error::Unsupported(format!(
                "one Modbus request reads 1 to {MAX_READ} registers, not {count}"
            )));
        }
        let function = if input { READ_INPUT } else { READ_HOLDING };
        let mut pdu = vec![function];
        pdu.extend_from_slice(&address.to_be_bytes());
        pdu.extend_from_slice(&count.to_be_bytes());
        let data = match self.exchange(&pdu).await? {
            Ok(data) => data,
            Err(exception) => return Ok(Err(exception)),
        };
        // The first byte is the byte count: two per register, and as many as follow it.
        let announced = data.first().map(|n| usize::from(*n));
        if announced != Some(data.len().saturating_sub(1)) || data.len() % 2 == 0 {
            return Err(Error::Protocol(format!(
                "Modbus response carries {} data byte(s), which is not a whole number of registers \
                 or not what it announced",
                data.len().saturating_sub(1)
            )));
        }
        let words: Vec<u16> = data[1..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|w| u16::from_be_bytes(*w))
            .collect();
        if words.len() != usize::from(count) {
            return Err(Error::Protocol(format!(
                "asked for {count} Modbus registers, got {}",
                words.len()
            )));
        }
        Ok(Ok(words))
    }

    /// Write holding registers starting at `address`.
    pub async fn write(
        &mut self,
        address: u16,
        values: &[u16],
    ) -> Result<std::result::Result<(), Exception>> {
        if values.is_empty() || values.len() > usize::from(MAX_WRITE) {
            return Err(Error::Unsupported(format!(
                "one Modbus request writes 1 to {MAX_WRITE} registers, not {}",
                values.len()
            )));
        }
        let mut pdu = Vec::new();
        if let [single] = values {
            pdu.push(WRITE_SINGLE);
            pdu.extend_from_slice(&address.to_be_bytes());
            pdu.extend_from_slice(&single.to_be_bytes());
        } else {
            pdu.push(WRITE_MULTIPLE);
            pdu.extend_from_slice(&address.to_be_bytes());
            pdu.extend_from_slice(&(values.len() as u16).to_be_bytes());
            pdu.push(values.len() as u8 * 2);
            for value in values {
                pdu.extend_from_slice(&value.to_be_bytes());
            }
        }
        let echo = match self.exchange(&pdu).await? {
            Ok(echo) => echo,
            Err(exception) => return Ok(Err(exception)),
        };
        // The device repeats the address and the value (or the count). Anything else
        // means it wrote something other than what was asked, or is not Modbus.
        if echo != pdu[1..5] {
            return Err(Error::Protocol(format!(
                "the Modbus device confirmed a different write than the one sent \
                 (register {address}: sent {:02x?}, confirmed {echo:02x?})",
                &pdu[1..5]
            )));
        }
        Ok(Ok(()))
    }
}

/// How a register's bits are to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Width {
    U16,
    I16,
    U32,
    I32,
}

impl Width {
    fn words(self) -> u16 {
        match self {
            Self::U16 | Self::I16 => 1,
            Self::U32 | Self::I32 => 2,
        }
    }

    fn range(self) -> (f64, f64) {
        match self {
            Self::U16 => (0.0, f64::from(u16::MAX)),
            Self::I16 => (f64::from(i16::MIN), f64::from(i16::MAX)),
            Self::U32 => (0.0, f64::from(u32::MAX)),
            Self::I32 => (f64::from(i32::MIN), f64::from(i32::MAX)),
        }
    }
}

/// One parsed message of the register dialect.
#[derive(Debug, Clone, PartialEq)]
pub struct RegisterAccess {
    input: bool,
    query: bool,
    address: u16,
    width: Width,
    scale: f64,
    names: Vec<(String, i64)>,
    value: Option<String>,
}

impl RegisterAccess {
    /// Parse a message. `Ok(None)` means it is not in the register dialect.
    pub fn parse(message: &str) -> std::result::Result<Option<Self>, String> {
        let mut tokens = message.split_whitespace();
        let header = tokens.next().unwrap_or_default().to_ascii_uppercase();
        let (input, query) = match header.as_str() {
            "REG" => (false, false),
            "REG?" => (false, true),
            "IREG?" => (true, true),
            _ => return Ok(None),
        };
        let address = tokens
            .next()
            .and_then(|a| a.parse().ok())
            .ok_or("a register address from 0 to 65535 is required")?;
        let mut access = Self {
            input,
            query,
            address,
            width: Width::U16,
            scale: 1.0,
            names: Vec::new(),
            value: None,
        };
        for token in tokens {
            if access.value.is_some() {
                return Err(format!("unexpected {token:?} after the value"));
            }
            match token.to_ascii_lowercase().as_str() {
                "u16" => access.width = Width::U16,
                "i16" => access.width = Width::I16,
                "u32" => access.width = Width::U32,
                "i32" => access.width = Width::I32,
                lower if lower.starts_with("map=") => {
                    for pair in token[4..].split(',') {
                        let (name, number) = pair
                            .split_once(':')
                            .and_then(|(name, n)| Some((name, n.parse().ok()?)))
                            .ok_or_else(|| format!("bad map entry {pair:?}; expected NAME:number"))?;
                        access.names.push((name.to_string(), number));
                    }
                }
                lower if lower.starts_with('x') && lower[1..].parse::<f64>().is_ok() => {
                    access.scale = lower[1..].parse().unwrap_or(1.0);
                    if !(access.scale.is_finite() && access.scale > 0.0) {
                        return Err("the scale must be positive".into());
                    }
                }
                _ if !query => access.value = Some(token.to_string()),
                _ => return Err(format!("unknown option {token:?}")),
            }
        }
        if !query && access.value.is_none() {
            return Err("a value to write is required".into());
        }
        Ok(Some(access))
    }

    /// The register words to write for the message's value.
    fn encode(&self) -> std::result::Result<Vec<u16>, String> {
        let text = self.value.as_deref().unwrap_or_default();
        let named = self
            .names
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(text))
            .map(|(_, number)| *number as f64);
        let number = match (named, text.to_ascii_uppercase().as_str()) {
            (Some(number), _) => number,
            (None, "ON") => 1.0,
            (None, "OFF") => 0.0,
            (None, _) => text
                .parse::<f64>()
                .map_err(|_| format!("{text:?} is not a number"))?,
        };
        let raw = if named.is_some() {
            number
        } else {
            (number * self.scale).round()
        };
        let (min, max) = self.width.range();
        if !(min..=max).contains(&raw) {
            return Err(format!("{text} does not fit the register"));
        }
        Ok(match self.width {
            Width::U16 => vec![raw as u16],
            Width::I16 => vec![raw as i16 as u16],
            Width::U32 => {
                let wide = raw as u32;
                vec![(wide >> 16) as u16, wide as u16]
            }
            Width::I32 => {
                let wide = raw as i32 as u32;
                vec![(wide >> 16) as u16, wide as u16]
            }
        })
    }

    /// The text reply for the register words read.
    fn decode(&self, words: &[u16]) -> String {
        let raw: i64 = match (self.width, words) {
            (Width::U16, [w]) => i64::from(*w),
            (Width::I16, [w]) => i64::from(*w as i16),
            (Width::U32, [high, low]) => i64::from((u32::from(*high) << 16) | u32::from(*low)),
            (Width::I32, [high, low]) => i64::from(((u32::from(*high) << 16) | u32::from(*low)) as i32),
            _ => 0,
        };
        if let Some((name, _)) = self.names.iter().find(|(_, number)| *number == raw) {
            return name.clone();
        }
        if self.scale == 1.0 {
            raw.to_string()
        } else {
            // Round away binary noise: 3300 / 1000 must print as 3.3.
            let value = raw as f64 / self.scale;
            format!("{}", (value * 1e9).round() / 1e9)
        }
    }
}

/// Presents a Modbus device as a message transport speaking the register dialect.
pub struct ModbusFacade {
    client: ModbusClient,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
}

impl ModbusFacade {
    pub fn new(client: ModbusClient) -> Self {
        Self {
            client,
            responses: VecDeque::new(),
            errors: VecDeque::new(),
        }
    }
}

#[async_trait]
impl Transport for ModbusFacade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(message);
        let text = text.trim();
        let header = text.split_whitespace().next().unwrap_or_default();
        if crate::scpi::header_matches("SYSTem:ERRor?", header) {
            self.responses.push_back(match self.errors.pop_front() {
                Some((code, message)) => format!("{code},\"{message}\""),
                None => "0,\"No error\"".into(),
            });
            return Ok(());
        }
        let access = match RegisterAccess::parse(text) {
            Ok(Some(access)) => access,
            Ok(None) => {
                self.errors
                    .push_back((-113, format!("Undefined header: {header}")));
                return Ok(());
            }
            Err(why) => {
                self.errors.push_back((-102, format!("Syntax error: {why}")));
                return Ok(());
            }
        };
        let refused = |e: Exception| {
            (
                i32::from(e.0),
                format!("Modbus exception {}: {}", e.0, e.meaning()),
            )
        };
        if access.query {
            match self
                .client
                .read(access.input, access.address, access.width.words())
                .await?
            {
                Ok(words) => self.responses.push_back(access.decode(&words)),
                Err(exception) => self.errors.push_back(refused(exception)),
            }
        } else {
            match access.encode() {
                Err(why) => self.errors.push_back((-222, format!("Data out of range: {why}"))),
                Ok(words) => {
                    if let Err(exception) = self.client.write(access.address, &words).await? {
                        self.errors.push_back(refused(exception));
                    }
                }
            }
        }
        Ok(())
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        // A refused query leaves no response, like a SCPI instrument that stays silent.
        self.responses
            .pop_front()
            .map(String::into_bytes)
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    async fn read_block(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        Err(Error::Unsupported(
            "Modbus instruments have no binary block data".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_matches_the_standard_test_vectors() {
        // The classic example: read holding registers 0..1 from unit 1.
        assert_eq!(crc16(&[0x01, 0x03, 0x00, 0x00, 0x00, 0x02]), 0x0BC4);
        assert_eq!(crc16(b"123456789"), 0x4B37);
        let frame = encode_frame(Framing::Rtu, 1, 0, &[0x03, 0x00, 0x00, 0x00, 0x02]);
        assert_eq!(frame, [0x01, 0x03, 0x00, 0x00, 0x00, 0x02, 0xC4, 0x0B]);
    }

    #[test]
    fn tcp_frames_carry_a_header_instead_of_a_checksum() {
        let frame = encode_frame(Framing::Tcp, 9, 0x0102, &[0x06, 0x00, 0x08, 0x01, 0xF4]);
        assert_eq!(frame, [0x01, 0x02, 0, 0, 0, 6, 9, 0x06, 0x00, 0x08, 0x01, 0xF4]);
    }

    fn access(message: &str) -> RegisterAccess {
        RegisterAccess::parse(message).unwrap().unwrap()
    }

    #[test]
    fn values_are_scaled_on_the_way_in_and_out() {
        assert_eq!(access("REG 8 x100 5.5").encode().unwrap(), [550]);
        assert_eq!(access("REG 9 x1000 0.123").encode().unwrap(), [123]);
        assert_eq!(access("REG 18 ON").encode().unwrap(), [1]);
        assert_eq!(access("reg 18 off").encode().unwrap(), [0]);
        assert_eq!(access("REG 30 i16 x10 -1.5").encode().unwrap(), [0xFFF1]);
        assert_eq!(access("REG 40 u32 70000").encode().unwrap(), [1, 4464]);
        assert_eq!(access("REG 19 map=M1:1,M2:2 m2").encode().unwrap(), [2]);

        assert_eq!(access("REG? 10 x100").decode(&[330]), "3.3");
        assert_eq!(access("REG? 10 x1000").decode(&[3300]), "3.3");
        assert_eq!(access("REG? 0").decode(&[60062]), "60062");
        assert_eq!(access("IREG? 4 i16 x10").decode(&[0xFFF1]), "-1.5");
        assert_eq!(access("REG? 1 u32").decode(&[1, 4464]), "70000");
        assert_eq!(access("REG? 17 map=CV:0,CC:1").decode(&[1]), "CC");
        assert_eq!(
            access("REG? 17 map=CV:0,CC:1").decode(&[7]),
            "7",
            "unnamed values stay numbers"
        );
    }

    #[test]
    fn bad_messages_are_explained() {
        assert_eq!(RegisterAccess::parse("*RST").unwrap(), None);
        for bad in [
            "REG",
            "REG? x100",
            "REG 8",
            "REG? 8 x0",
            "REG? 8 5",
            "REG 8 1 2",
            "REG 70000 1",
            "REG? 8 map=CV",
        ] {
            assert!(RegisterAccess::parse(bad).is_err(), "{bad:?} should be rejected");
        }
        for unencodable in ["REG 8 x100 700", "REG 8 -1", "REG 8 high", "REG 30 i16 40000"] {
            assert!(access(unencodable).encode().is_err(), "{unencodable:?}");
        }
    }
}
