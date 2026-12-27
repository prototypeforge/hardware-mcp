//! FNIRSI DPS-150 bench power supply: its binary USB serial protocol, and a
//! façade that lets it be driven with text messages like every other instrument.
//!
//! Frames are `F1 START CMD LEN DATA CHK` from the host and `F0 START CMD LEN
//! DATA CHK` from the supply, where CHK is `CMD + LEN + DATA` modulo 256. START
//! is `A1` for a query or an answer, `B1` for a write and `C1` for opening or
//! closing a session. Numbers are little-endian `f32`. Once a session is open
//! the supply also sends its readings by itself, about every 0.6 s; they are
//! read past. Writes are not answered, so every write is followed by reading
//! the full status until it shows the new value: a value the supply did not
//! take is reported as an error instead of passing silently.
//!
//! Written from two independent descriptions of the protocol (cho45's
//! `fnirsi-dps-150` and philipp-iot's `fnirsi_protocol`), where they agree, and
//! checked against one DPS-150 (versions V1.0 and V1.2) where they do not.
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `FW?`, `HW?` | model name and the two version strings |
//! | `STATUS?` | everything the supply reports, as JSON |
//! | `MEAS:VOLT?`, `MEAS:CURR?`, `MEAS:POW?` | output voltage, current and power |
//! | `MEAS:VIN?`, `MEAS:TEMP?` | input voltage and internal temperature |
//! | `MEAS:CHAR?`, `MEAS:ENER?` | charge (Ah) and energy (Wh) delivered |
//! | `VOLT?`, `CURR?`, `VOLT <v>`, `CURR <a>` | voltage and current setpoints |
//! | `OUTP?`, `OUTP ON\|OFF` | output state |
//! | `MODE?` | `CV` or `CC` |
//! | `PROT?` | the protection that tripped, or `NONE` |
//! | `OVP?`, `OCP?`, `OPP?`, `OTP?`, `LVP?` | protection thresholds |
//! | `OVP <v>`, `OCP <a>`, `OPP <w>`, `LVP <v>` | set a threshold |
//! | `VMAX?` | the highest output voltage the input allows |
use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BoxStream, Transport};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{timeout, Instant};

const FROM_HOST: u8 = 0xF1;
const FROM_SUPPLY: u8 = 0xF0;
const QUERY: u8 = 0xA1;
const WRITE: u8 = 0xB1;
const SESSION: u8 = 0xC1;

const MODEL: u8 = 0xDE;
/// cho45 calls 0xDF the hardware version and 0xE0 the firmware; philipp-iot the other
/// way round. One supply answered `V1.0` and `V1.2`.
const VERSION_DF: u8 = 0xDF;
const VERSION_E0: u8 = 0xE0;
const ALL: u8 = 0xFF;
const SET_VOLTAGE: u8 = 0xC1;
const SET_CURRENT: u8 = 0xC2;
const SET_OVP: u8 = 0xD1;
const SET_OCP: u8 = 0xD2;
const SET_OPP: u8 = 0xD3;
const SET_LVP: u8 = 0xD5;
const OUTPUT: u8 = 0xDB;

/// Length of the full status.
pub const STATUS_BYTES: usize = 139;
/// What may be asked for. The supply's own limits (its input voltage, and 5.1 A)
/// still apply; a value it does not take is reported.
pub const VOLTS: RangeInclusive<f64> = 0.0..=30.0;
pub const AMPS: RangeInclusive<f64> = 0.0..=5.1;
pub const OVP_VOLTS: RangeInclusive<f64> = 0.0..=31.0;
pub const OCP_AMPS: RangeInclusive<f64> = 0.0..=5.2;
pub const OPP_WATTS: RangeInclusive<f64> = 0.0..=155.0;
pub const LVP_VOLTS: RangeInclusive<f64> = 0.0..=30.0;
/// How often the status is read back after a write, about 50 ms apart, and after
/// how many of those reads a write not yet seen is sent once more.
const CHECKS: usize = 20;
const RESEND_AFTER: usize = 10;
const TOLERANCE: f64 = 0.0005;

/// Where a value is in the full status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    InputVolts = 0,
    SetVolts = 4,
    SetAmps = 8,
    OutVolts = 12,
    OutAmps = 16,
    OutWatts = 20,
    Temperature = 24,
    Ovp = 76,
    Ocp = 80,
    Opp = 84,
    Otp = 88,
    Lvp = 92,
    Charge = 99,
    Energy = 103,
    MaxVolts = 111,
    MaxAmps = 115,
}

/// Single bytes in the full status.
const OUTPUT_ON: usize = 107;
const PROTECTION: usize = 108;
const MODE: usize = 109;

/// One full status, as the supply sent it.
#[derive(Debug, Clone, PartialEq)]
pub struct Status(Vec<u8>);

impl Status {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != STATUS_BYTES {
            return Err(Error::Protocol(format!(
                "DPS-150 status of {} bytes, expected {STATUS_BYTES}",
                bytes.len()
            )));
        }
        Ok(Self(bytes.to_vec()))
    }

    pub fn get(&self, field: Field) -> f64 {
        let at = field as usize;
        let value = f32::from_le_bytes(self.0[at..at + 4].try_into().expect("four bytes"));
        f64::from(value)
    }

    pub fn output_on(&self) -> bool {
        self.0[OUTPUT_ON] != 0
    }

    pub fn mode(&self) -> &'static str {
        if self.0[MODE] == 0 {
            "CC"
        } else {
            "CV"
        }
    }

    pub fn protection(&self) -> &'static str {
        match self.0[PROTECTION] {
            0 => "NONE",
            1 => "OVP",
            2 => "OCP",
            3 => "OPP",
            4 => "OTP",
            5 => "LVP",
            6 => "REP",
            _ => "UNKNOWN",
        }
    }

    pub fn to_json(&self) -> Value {
        let v = |f| number(self.get(f));
        json!({
            "input_v": v(Field::InputVolts),
            "set_v": v(Field::SetVolts),
            "set_a": v(Field::SetAmps),
            "output": self.output_on(),
            "out_v": v(Field::OutVolts),
            "out_a": v(Field::OutAmps),
            "out_w": v(Field::OutWatts),
            "mode": self.mode(),
            "protection": self.protection(),
            "temperature_c": v(Field::Temperature),
            "ovp_v": v(Field::Ovp),
            "ocp_a": v(Field::Ocp),
            "opp_w": v(Field::Opp),
            "otp_c": v(Field::Otp),
            "lvp_v": v(Field::Lvp),
            "max_v": v(Field::MaxVolts),
            "max_a": v(Field::MaxAmps),
            "charge_ah": v(Field::Charge),
            "energy_wh": v(Field::Energy),
        })
    }
}

/// A reading rounded to what the supply resolves, as JSON.
fn number(value: f64) -> Value {
    json!((value * 10_000.0).round() / 10_000.0)
}

/// A reading as façade text.
fn text(value: f64) -> String {
    number(value).to_string()
}

/// Everything the façade accepts. Anything else is refused before a byte is sent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    Model,
    Firmware,
    Hardware,
    Status,
    Read(Field),
    Output,
    Mode,
    Protection,
    Set(Field, f64),
    SetOutput(bool),
}

impl Command {
    /// Parse one façade message; `Err` explains why it is not one.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let words: Vec<&str> = text.split_whitespace().collect();
        let value = |s: &str, range: RangeInclusive<f64>, what: &str| {
            let n: f64 = s
                .parse()
                .ok()
                .filter(|_| s.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
                .ok_or_else(|| format!("{what} {s:?} is not a decimal number"))?;
            if range.contains(&n) {
                Ok(n)
            } else {
                Err(format!(
                    "{what} {n} is outside {} to {}",
                    range.start(),
                    range.end()
                ))
            }
        };
        Ok(match words.as_slice() {
            ["MODEL?"] => Self::Model,
            ["FW?"] => Self::Firmware,
            ["HW?"] => Self::Hardware,
            ["STATUS?"] => Self::Status,
            ["MEAS:VOLT?"] => Self::Read(Field::OutVolts),
            ["MEAS:CURR?"] => Self::Read(Field::OutAmps),
            ["MEAS:POW?"] => Self::Read(Field::OutWatts),
            ["MEAS:VIN?"] => Self::Read(Field::InputVolts),
            ["MEAS:TEMP?"] => Self::Read(Field::Temperature),
            ["MEAS:CHAR?"] => Self::Read(Field::Charge),
            ["MEAS:ENER?"] => Self::Read(Field::Energy),
            ["VOLT?"] => Self::Read(Field::SetVolts),
            ["CURR?"] => Self::Read(Field::SetAmps),
            ["OVP?"] => Self::Read(Field::Ovp),
            ["OCP?"] => Self::Read(Field::Ocp),
            ["OPP?"] => Self::Read(Field::Opp),
            ["OTP?"] => Self::Read(Field::Otp),
            ["LVP?"] => Self::Read(Field::Lvp),
            ["VMAX?"] => Self::Read(Field::MaxVolts),
            ["OUTP?"] => Self::Output,
            ["MODE?"] => Self::Mode,
            ["PROT?"] => Self::Protection,
            ["OUTP", state @ ("ON" | "OFF")] => Self::SetOutput(*state == "ON"),
            ["VOLT", v] => Self::Set(Field::SetVolts, value(v, VOLTS, "voltage")?),
            ["CURR", a] => Self::Set(Field::SetAmps, value(a, AMPS, "current")?),
            ["OVP", v] => Self::Set(Field::Ovp, value(v, OVP_VOLTS, "over-voltage limit")?),
            ["OCP", a] => Self::Set(Field::Ocp, value(a, OCP_AMPS, "over-current limit")?),
            ["OPP", w] => Self::Set(Field::Opp, value(w, OPP_WATTS, "over-power limit")?),
            ["LVP", v] => Self::Set(Field::Lvp, value(v, LVP_VOLTS, "low input voltage limit")?),
            _ => return Err(format!("{text:?} is not a DPS-150 facade command")),
        })
    }
}

/// True for a message the façade accepts.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

/// One frame from the host.
pub fn frame(start: u8, command: u8, data: &[u8]) -> Vec<u8> {
    let length = u8::try_from(data.len()).expect("short frame");
    let mut bytes = vec![FROM_HOST, start, command, length];
    bytes.extend_from_slice(data);
    bytes.push(checksum(command, data));
    bytes
}

pub fn checksum(command: u8, data: &[u8]) -> u8 {
    data.iter()
        .fold(command.wrapping_add(data.len() as u8), |sum, b| {
            sum.wrapping_add(*b)
        })
}

/// A frame from the supply: its START, command and data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub start: u8,
    pub command: u8,
    pub data: Vec<u8>,
}

/// Take the first complete frame out of `buffer`. Bytes before a frame start are
/// dropped. `Ok(None)`: more bytes are needed.
pub fn take_reply(buffer: &mut Vec<u8>) -> Result<Option<Reply>> {
    match buffer.iter().position(|&b| b == FROM_SUPPLY) {
        Some(at) => {
            buffer.drain(..at);
        }
        None => {
            buffer.clear();
            return Ok(None);
        }
    }
    if buffer.len() < 4 {
        return Ok(None);
    }
    let length = usize::from(buffer[3]);
    if buffer.len() < length + 5 {
        return Ok(None);
    }
    let bytes: Vec<u8> = buffer.drain(..length + 5).collect();
    let data = bytes[4..4 + length].to_vec();
    if checksum(bytes[2], &data) != bytes[length + 4] {
        return Err(Error::Protocol(format!(
            "DPS-150 frame {:02X} with a wrong checksum",
            bytes[2]
        )));
    }
    Ok(Some(Reply {
        start: bytes[1],
        command: bytes[2],
        data,
    }))
}

pub struct Facade {
    stream: Option<BoxStream>,
    patience: Duration,
    buffer: Vec<u8>,
    model: String,
    versions: (String, String),
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
}

impl Facade {
    /// Open a session and read the supply's name and versions. Nothing is changed.
    pub async fn connect(stream: BoxStream, patience: Duration) -> Result<Self> {
        let mut f = Self {
            stream: Some(stream),
            patience,
            buffer: Vec::new(),
            model: String::new(),
            versions: Default::default(),
            responses: VecDeque::new(),
            errors: VecDeque::new(),
        };
        f.send(&frame(SESSION, 0x00, &[0x01])).await?;
        f.model = f.text(MODEL).await?;
        f.versions = (f.text(VERSION_DF).await?, f.text(VERSION_E0).await?);
        Ok(f)
    }

    fn stream(&mut self) -> Result<&mut BoxStream> {
        self.stream
            .as_mut()
            .ok_or_else(|| Error::Transport("reconnect the DPS-150 after a failed exchange".into()))
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        let patience = self.patience;
        let stream = self.stream()?;
        let written = timeout(patience, stream.write_all(bytes))
            .await
            .map_err(|_| Error::Timeout(patience.as_millis() as u64))
            .and_then(|r| r.map_err(|e| Error::Transport(e.to_string())));
        if written.is_err() {
            self.stream = None;
        }
        written
    }

    /// Ask, and wait for the answer to that question, reading past what the
    /// supply sends by itself. A broken link or a bad frame drops it.
    async fn ask(&mut self, command: u8) -> Result<Vec<u8>> {
        let answer = self.ask_inner(command).await;
        if answer.is_err() {
            self.stream = None;
        }
        answer
    }

    async fn ask_inner(&mut self, command: u8) -> Result<Vec<u8>> {
        self.send(&frame(QUERY, command, &[0x00])).await?;
        let deadline = Instant::now() + self.patience;
        let mut chunk = [0u8; 512];
        loop {
            while let Some(reply) = take_reply(&mut self.buffer)? {
                if reply.start == QUERY && reply.command == command {
                    return Ok(reply.data);
                }
            }
            if self.buffer.len() > 4096 {
                return Err(Error::Protocol("DPS-150 sent too much without a frame".into()));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let stream = self.stream()?;
            let n = timeout(left, stream.read(&mut chunk))
                .await
                .map_err(|_| Error::Timeout(self.patience.as_millis() as u64))?
                .map_err(|e| Error::Transport(e.to_string()))?;
            if n == 0 {
                return Err(Error::Transport("DPS-150 disconnected".into()));
            }
            self.buffer.extend_from_slice(&chunk[..n]);
        }
    }

    async fn text(&mut self, command: u8) -> Result<String> {
        let bytes = self.ask(command).await?;
        Ok(String::from_utf8_lossy(&bytes).trim().to_string())
    }

    async fn status(&mut self) -> Result<Status> {
        Status::parse(&self.ask(ALL).await?)
    }

    fn refuse(&mut self, code: i32, why: String) {
        self.errors.push_back((code, why));
    }

    /// Write, then read the status until it shows the value. The supply does not
    /// answer writes, so this is the only way to know it took one.
    async fn write(
        &mut self,
        command: u8,
        data: &[u8],
        asked: &str,
        took: impl Fn(&Status) -> bool,
        shown: impl Fn(&Status) -> String,
    ) -> Result<()> {
        let request = frame(WRITE, command, data);
        self.send(&request).await?;
        let mut last = None;
        // While the output is changing, the supply can report it off for a moment
        // although it is on: a value counts as taken when two reads in a row show it.
        let mut seen = 0;
        for check in 1..=CHECKS {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let status = self.status().await?;
            seen = if took(&status) { seen + 1 } else { 0 };
            if seen == 2 {
                return Ok(());
            }
            if check == RESEND_AFTER && seen == 0 {
                self.send(&request).await?;
            }
            last = Some(status);
        }
        let seen = last.map(|s| shown(&s)).unwrap_or_default();
        self.refuse(
            -222,
            format!("Data out of range; the DPS-150 did not take {asked}; it shows {seen}"),
        );
        Ok(())
    }

    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        Ok(match command {
            Command::Model => Some(self.model.clone()),
            Command::Firmware => Some(self.versions.1.clone()),
            Command::Hardware => Some(self.versions.0.clone()),
            Command::Status => Some(self.status().await?.to_json().to_string()),
            Command::Read(field) => Some(text(self.status().await?.get(field))),
            Command::Output => Some(
                if self.status().await?.output_on() {
                    "ON"
                } else {
                    "OFF"
                }
                .into(),
            ),
            Command::Mode => Some(self.status().await?.mode().into()),
            Command::Protection => Some(self.status().await?.protection().into()),
            Command::SetOutput(on) => {
                let asked = if on { "output on" } else { "output off" };
                self.write(
                    OUTPUT,
                    &[u8::from(on)],
                    asked,
                    |s| s.output_on() == on,
                    |s| if s.output_on() { "it on" } else { "it off" }.into(),
                )
                .await?;
                None
            }
            Command::Set(field, value) => {
                let code = match field {
                    Field::SetVolts => SET_VOLTAGE,
                    Field::SetAmps => SET_CURRENT,
                    Field::Ovp => SET_OVP,
                    Field::Ocp => SET_OCP,
                    Field::Opp => SET_OPP,
                    Field::Lvp => SET_LVP,
                    other => unreachable!("{other:?} cannot be set"),
                };
                let sent = value as f32;
                let asked = text(f64::from(sent));
                self.write(
                    code,
                    &sent.to_le_bytes(),
                    &asked,
                    |s| (s.get(field) - f64::from(sent)).abs() < TOLERANCE,
                    |s| text(s.get(field)),
                )
                .await?;
                None
            }
        })
    }
}

#[async_trait]
impl Transport for Facade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let text = std::str::from_utf8(message).unwrap_or_default().trim();
        // Refusals are queued like an instrument's error queue, for the SCPI client to collect.
        if !text.contains(char::is_whitespace) && hwmcp_protocol::scpi::header_matches("SYSTem:ERRor?", text)
        {
            let reply = match self.errors.pop_front() {
                Some((code, why)) => format!("{code},\"{}\"", why.replace('"', "'")),
                None => "0,\"No error\"".into(),
            };
            self.responses.push_back(reply);
            return Ok(());
        }
        if !self.responses.is_empty() {
            return Err(Error::Unsupported("expected one DPS-150 query at a time".into()));
        }
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        if let Some(answer) = self.run(command).await? {
            self.responses.push_back(answer);
        }
        Ok(())
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        self.responses
            .pop_front()
            .map(String::into_bytes)
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    async fn read_block(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        Err(Error::Unsupported("no DPS-150 block access".into()))
    }

    /// Close the session, which hands the front panel back. The output is left as it is,
    /// like any bench supply's when its cable is pulled.
    async fn shut_down(&mut self) -> Result<()> {
        if self.stream.is_some() {
            let _ = self.send(&frame(SESSION, 0x00, &[0x00])).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, DuplexStream};

    const QUICK: Duration = Duration::from_millis(500);

    fn reply(command: u8, data: &[u8]) -> Vec<u8> {
        let mut bytes = vec![FROM_SUPPLY, QUERY, command, data.len() as u8];
        bytes.extend_from_slice(data);
        bytes.push(checksum(command, data));
        bytes
    }

    fn status(set_v: f32, output: bool) -> Vec<u8> {
        let mut s = vec![0u8; STATUS_BYTES];
        let mut put = |f: Field, v: f32| s[f as usize..f as usize + 4].copy_from_slice(&v.to_le_bytes());
        put(Field::InputVolts, 20.1);
        put(Field::SetVolts, set_v);
        put(Field::SetAmps, 1.0);
        put(Field::OutVolts, if output { set_v } else { 0.0 });
        put(Field::Temperature, 31.5);
        put(Field::MaxVolts, 19.9);
        s[OUTPUT_ON] = u8::from(output);
        s[MODE] = 1;
        s
    }

    async fn request(peer: &mut DuplexStream) -> Vec<u8> {
        let mut head = [0u8; 4];
        peer.read_exact(&mut head).await.unwrap();
        let mut rest = vec![0u8; usize::from(head[3]) + 1];
        peer.read_exact(&mut rest).await.unwrap();
        [head.to_vec(), rest].concat()
    }

    /// The supply's side of connect: session, then the three names.
    async fn greet(peer: &mut DuplexStream) {
        assert_eq!(request(peer).await, [0xF1, 0xC1, 0x00, 0x01, 0x01, 0x02]);
        for (command, name) in [(MODEL, "DPS-150"), (VERSION_DF, "V1.0"), (VERSION_E0, "V1.2")] {
            assert_eq!(request(peer).await, frame(QUERY, command, &[0]));
            peer.write_all(&reply(command, name.as_bytes())).await.unwrap();
        }
    }

    #[test]
    fn frames_match_the_published_examples() {
        assert_eq!(frame(QUERY, ALL, &[0]), [0xF1, 0xA1, 0xFF, 0x01, 0x00, 0x00]);
        assert_eq!(frame(QUERY, MODEL, &[0]), [0xF1, 0xA1, 0xDE, 0x01, 0x00, 0xDF]);
        assert_eq!(
            frame(WRITE, SET_VOLTAGE, &10.0f32.to_le_bytes()),
            [0xF1, 0xB1, 0xC1, 0x04, 0x00, 0x00, 0x20, 0x41, 0x26]
        );
        assert_eq!(
            frame(WRITE, SET_CURRENT, &1.0f32.to_le_bytes()),
            [0xF1, 0xB1, 0xC2, 0x04, 0x00, 0x00, 0x80, 0x3F, 0x85]
        );
        assert_eq!(frame(WRITE, OUTPUT, &[1]), [0xF1, 0xB1, 0xDB, 0x01, 0x01, 0xDD]);
        assert_eq!(frame(SESSION, 0, &[0]), [0xF1, 0xC1, 0x00, 0x01, 0x00, 0x01]);
    }

    #[test]
    fn replies_are_found_among_noise_and_checked() {
        let push = [
            0xF0, 0xA1, 0xC3, 0x0C, 0, 0, 0xA0, 0x40, 0, 0, 0x80, 0x3F, 0, 0, 0xA0, 0x40, 0x4E,
        ];
        let mut buffer = [&[0x13, 0x37][..], &push, &reply(MODEL, b"DPS-150")].concat();
        let first = take_reply(&mut buffer).unwrap().unwrap();
        assert_eq!((first.command, first.data.len()), (0xC3, 12));
        assert_eq!(take_reply(&mut buffer).unwrap().unwrap().data, b"DPS-150");
        assert_eq!(take_reply(&mut buffer).unwrap(), None);
        let mut half = reply(MODEL, b"DPS")[..5].to_vec();
        assert_eq!(take_reply(&mut half).unwrap(), None);
        let mut bad = reply(MODEL, b"DPS-150");
        *bad.last_mut().unwrap() ^= 1;
        assert!(take_reply(&mut bad).is_err());
    }

    #[test]
    fn parses_only_the_facade_dialect() {
        assert_eq!(
            Command::parse("VOLT 12.5"),
            Ok(Command::Set(Field::SetVolts, 12.5))
        );
        assert_eq!(Command::parse("OUTP OFF"), Ok(Command::SetOutput(false)));
        assert_eq!(Command::parse("MEAS:CURR?"), Ok(Command::Read(Field::OutAmps)));
        for bad in [
            "VOLT 30.5",
            "VOLT -1",
            "VOLT 1e1",
            "CURR 5.2",
            "OUTP 1",
            "OTP 70",
            "VOLT",
            "*RST",
            "OPP 156",
            "MAXV?",
        ] {
            assert!(Command::parse(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn reads_past_what_the_supply_sends_by_itself() {
        let (host, mut peer) = duplex(4096);
        let supply = tokio::spawn(async move {
            greet(&mut peer).await;
            assert_eq!(request(&mut peer).await, frame(QUERY, ALL, &[0]));
            peer.write_all(&reply(0xC3, &[0; 12])).await.unwrap();
            peer.write_all(&reply(ALL, &status(12.0, true))).await.unwrap();
            peer
        });
        let mut f = Facade::connect(Box::new(host), QUICK).await.unwrap();
        assert_eq!((f.model.as_str(), f.versions.1.as_str()), ("DPS-150", "V1.2"));
        f.write_message(b"MEAS:VOLT?").await.unwrap();
        assert_eq!(f.read_message(QUICK).await.unwrap(), b"12.0");
        let mut peer = supply.await.unwrap();
        f.shut_down().await.unwrap();
        assert_eq!(request(&mut peer).await, [0xF1, 0xC1, 0x00, 0x01, 0x00, 0x01]);
    }

    #[tokio::test]
    async fn a_write_is_checked_against_the_status() {
        let (host, mut peer) = duplex(4096);
        let supply = tokio::spawn(async move {
            greet(&mut peer).await;
            // Seen at the second and third look.
            let five = frame(WRITE, SET_VOLTAGE, &5.0f32.to_le_bytes());
            assert_eq!(request(&mut peer).await, five);
            for set in [12.0, 5.0, 5.0] {
                assert_eq!(request(&mut peer).await, frame(QUERY, ALL, &[0]));
                peer.write_all(&reply(ALL, &status(set, false))).await.unwrap();
            }
            // Never taken, though sent twice.
            let high = frame(WRITE, SET_VOLTAGE, &25.0f32.to_le_bytes());
            assert_eq!(request(&mut peer).await, high);
            for check in 1..=CHECKS {
                assert_eq!(request(&mut peer).await, frame(QUERY, ALL, &[0]));
                peer.write_all(&reply(ALL, &status(19.9, false))).await.unwrap();
                if check == RESEND_AFTER {
                    assert_eq!(request(&mut peer).await, high);
                }
            }
        });
        let mut f = Facade::connect(Box::new(host), QUICK).await.unwrap();
        f.write_message(b"VOLT 5").await.unwrap();
        f.write_message(b"SYST:ERR?").await.unwrap();
        assert_eq!(f.read_message(QUICK).await.unwrap(), b"0,\"No error\"");
        f.write_message(b"VOLT 25").await.unwrap();
        f.write_message(b"SYST:ERR?").await.unwrap();
        let error = String::from_utf8(f.read_message(QUICK).await.unwrap()).unwrap();
        assert!(
            error.starts_with("-222,") && error.contains("take 25.0; it shows 19.9"),
            "{error}"
        );
        assert!(error.len() < 120, "{error}");
        supply.await.unwrap();
    }

    #[tokio::test]
    async fn an_output_that_only_looks_off_for_a_moment_is_switched_again() {
        // Seen on a real supply: during a large step down it reports the output off for one
        // read, and an off command sent then was lost.
        let (host, mut peer) = duplex(4096);
        let supply = tokio::spawn(async move {
            greet(&mut peer).await;
            let off = frame(WRITE, OUTPUT, &[0]);
            assert_eq!(request(&mut peer).await, off);
            // Off for one read, then on again: not taken, so the command goes out again.
            let on = [false, true, true, true, true, true, true, true, true, true];
            for (check, on) in on.into_iter().enumerate() {
                assert_eq!(request(&mut peer).await, frame(QUERY, ALL, &[0]));
                peer.write_all(&reply(ALL, &status(3.3, on))).await.unwrap();
                if check + 1 == RESEND_AFTER {
                    assert_eq!(request(&mut peer).await, off);
                }
            }
            for _ in 0..2 {
                assert_eq!(request(&mut peer).await, frame(QUERY, ALL, &[0]));
                peer.write_all(&reply(ALL, &status(3.3, false))).await.unwrap();
            }
        });
        let mut f = Facade::connect(Box::new(host), QUICK).await.unwrap();
        f.write_message(b"OUTP OFF").await.unwrap();
        f.write_message(b"SYST:ERR?").await.unwrap();
        assert_eq!(f.read_message(QUICK).await.unwrap(), b"0,\"No error\"");
        supply.await.unwrap();
    }

    #[tokio::test]
    async fn silence_and_bad_frames_drop_the_link() {
        let (host, mut peer) = duplex(4096);
        let supply = tokio::spawn(async move {
            greet(&mut peer).await;
            request(&mut peer).await;
            let mut bad = reply(ALL, &status(1.0, false));
            *bad.last_mut().unwrap() ^= 0xFF;
            peer.write_all(&bad).await.unwrap();
            peer
        });
        let mut f = Facade::connect(Box::new(host), QUICK).await.unwrap();
        assert!(matches!(f.write_message(b"OUTP?").await, Err(Error::Protocol(_))));
        assert!(matches!(
            f.write_message(b"OUTP?").await,
            Err(Error::Transport(_))
        ));
        let _peer = supply.await.unwrap();
        let (host, mut peer) = duplex(4096);
        let quiet = tokio::spawn(async move {
            greet(&mut peer).await;
            request(&mut peer).await;
            peer
        });
        let mut f = Facade::connect(Box::new(host), QUICK).await.unwrap();
        assert!(matches!(f.write_message(b"OUTP?").await, Err(Error::Timeout(_))));
        let _peer = quiet.await.unwrap();
    }
}
